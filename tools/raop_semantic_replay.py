#!/usr/bin/env python3
"""Execute bounded gen 1 semantic scenarios against fresh local receivers.

This is an executable semantic replay, not a packet/session replay. Every case
uses the real RAOP sender, RTSP/RTP/UDP sockets, and decoded receiver audio with
fresh ephemeral keys. No physical target option is provided.

The strict Apple-Response control is a separate OPTIONS connection to the same
local receiver. The stable raop_fuzz driver does not expose expected-MAC
verification, so its subsequent media connection is not misreported as a strict
signature-verification exchange.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import math
import os
import re
import selectors
import signal
import subprocess
import tempfile
from pathlib import Path

from raop_surrogate_diff import REPLAY_CASES, replay_plan

PROJECT = Path(__file__).resolve().parent.parent
DEFAULT_SOURCE = (
    PROJECT
    / "tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json"
)
FUZZER = PROJECT / "target/debug/examples/raop_fuzz"
RECEIVER = PROJECT / "target/debug/examples/raop_decode_receiver"
MAX_SOURCE_BYTES = 256 * 1024
MAX_RESULT_BYTES = 1024 * 1024
LOCAL_MAC = "02:00:00:00:00:01"
FAULT_SCENARIO_CASES = {
    "pause_resume_with_clock",
    "flush_resume_with_clock",
    "recovery_full_original_with_clock",
    "recovery_suffix_original_with_clock",
    "duplicate_frame_with_clock",
    "reordered_frame_with_clock",
}
KNOWN_ERRORS = {
    "PAUSE returned 501",
    "RECORD returned 455",
    (
        "forced packet gap did not produce both a receiver retransmission request "
        "and a matching recovery response"
    ),
}
CONTROL_METHODS = {
    "options",
    "announce",
    "setup",
    "safe_volume",
    "sync",
    "pause",
    "flush",
    "resume",
}
QUALIFICATION_LIMITS = [
    "Loopback decoded samples do not establish physical acoustic fidelity.",
    "Physical line-in comparison remains separately gated and was not performed.",
    "Empty recovery request arrays mean no retransmission was requested in these runs; they do not establish recovery support or acceptance.",
    "Strict Apple-Response verification uses a separate OPTIONS preflight; the stable media driver's own OPTIONS exchange is not claimed as strict verification.",
    "Only the named, bounded gen 1 draft scenarios are exercised; discovery, firmware identity, full timing tolerance, and unobserved behavior remain out of scope.",
]


def integer(value, label: str, minimum: int, maximum: int) -> int:
    if type(value) is not int or not minimum <= value <= maximum:
        raise ValueError(f"{label} must be an integer from {minimum} to {maximum}")
    return value


def status_pairs(value, label: str):
    if not isinstance(value, list) or len(value) > 16:
        raise ValueError(f"{label} must be a bounded status list")
    checked = []
    for row in value:
        if not isinstance(row, list) or len(row) != 2:
            raise ValueError(f"{label} entries must be method/status pairs")
        method, status = row
        if method not in CONTROL_METHODS:
            raise ValueError(f"unrecognized {label} method")
        if status is not None:
            integer(status, f"{label} status", 100, 599)
        checked.append([method, status])
    return checked


def checked_control(value, label: str = "control"):
    if not isinstance(value, dict):
        raise ValueError(f"{label} must be an object")
    result = {
        "negotiated_statuses": status_pairs(
            value.get("negotiated_statuses"), f"{label} negotiated_statuses"
        ),
        "record_status": value.get("record_status"),
        "record_timeout": value.get("record_timeout"),
        "stop_stage": value.get("stop_stage"),
        "requested_recovery": value.get("requested_recovery"),
        "recovery_responses": integer(
            value.get("recovery_responses"), f"{label} recovery_responses", 0, 65_535
        ),
        "duplicate_frames": integer(
            value.get("duplicate_frames"), f"{label} duplicate_frames", 0, 65_535
        ),
        "reordered_frames": value.get("reordered_frames"),
        "control_responses": status_pairs(
            value.get("control_responses"), f"{label} control_responses"
        ),
    }
    if result["record_status"] is not None:
        integer(result["record_status"], f"{label} record_status", 100, 599)
    if not isinstance(result["record_timeout"], bool) or not isinstance(
        result["reordered_frames"], bool
    ):
        raise ValueError(f"{label} timeout and reorder fields must be booleans")
    stage = result["stop_stage"]
    if not isinstance(stage, str) or re.fullmatch(r"[a-z0-9_]{1,64}", stage) is None:
        raise ValueError(f"{label} stop_stage must be a bounded snake-case label")
    recovery = result["requested_recovery"]
    if not isinstance(recovery, list) or len(recovery) > 64:
        raise ValueError(f"{label} recovery requests must be a bounded list")
    checked_recovery = []
    for row in recovery:
        if not isinstance(row, list) or len(row) != 2:
            raise ValueError(f"{label} recovery entry must be a sequence/count pair")
        checked_recovery.append(
            [
                integer(row[0], f"{label} recovery sequence", 0, 65_535),
                integer(row[1], f"{label} recovery count", 1, 65_535),
            ]
        )
    result["requested_recovery"] = checked_recovery
    return result


def checked_audio(value):
    if not isinstance(value, dict):
        raise ValueError("decoded audio summary must be an object")
    result = {
        "stereo_frames": integer(value.get("stereo_frames"), "stereo frames", 0, 10_000_000),
        "concealed_packets": integer(
            value.get("concealed_packets"), "concealed packets", 0, 1_000_000
        ),
        "physical_line_in": value.get("physical_line_in"),
        "verified_stereo": value.get("verified_stereo"),
    }
    if result["physical_line_in"] is not False or not isinstance(
        result["verified_stereo"], bool
    ):
        raise ValueError("decoded audio must explicitly be a local, boolean verdict")
    for key in ("left_440_power", "right_880_power"):
        metric = value.get(key)
        if isinstance(metric, bool) or not isinstance(metric, (int, float)):
            raise ValueError(f"{key} must be numeric")
        metric = float(metric)
        if not math.isfinite(metric) or not 0.0 <= metric <= 1.0e30:
            raise ValueError(f"{key} must be finite and bounded")
        result[key] = round(metric, 3)
    for key in ("sample_rate", "channels", "left_cross_880_power"):
        if key not in value:
            continue
        if key == "left_cross_880_power":
            metric = value[key]
            if isinstance(metric, bool) or not isinstance(metric, (int, float)):
                raise ValueError("cross-tone power must be numeric")
            metric = float(metric)
            if not math.isfinite(metric) or not 0.0 <= metric <= 1.0e30:
                raise ValueError("cross-tone power must be finite and bounded")
            result[key] = round(metric, 3)
        else:
            result[key] = integer(value[key], key, 0, 384_000)
    return result


def sanitized_error(error):
    if error is None or error in KNOWN_ERRORS:
        return error
    return "unclassified sender error; raw diagnostic excluded from the report"


def bounded_read(path: Path, limit: int) -> bytes:
    if path.stat().st_size > limit:
        raise ValueError(f"artifact exceeds the {limit}-byte bound")
    with path.open("rb") as artifact:
        data = artifact.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"artifact exceeds the {limit}-byte bound")
    return data


def load_scenarios(source: Path):
    source_bytes = bounded_read(source, MAX_SOURCE_BYTES)
    document = json.loads(source_bytes)
    # Reuse the reserved planner's version/profile/duration/name validation.
    plan = replay_plan(source)
    cases = document["cases"]
    if len(cases) != len(plan["scenarios"]):
        raise ValueError("replay planning changed the observation count")
    prepared = []
    for index, (case, scenario) in enumerate(zip(cases, plan["scenarios"], strict=True), 1):
        if case.get("case") != scenario["case"]:
            raise ValueError("replay planning changed case order")
        if not isinstance(case.get("normalized_control_comparison_matches"), bool):
            raise ValueError("source control-match field must be boolean")
        if not isinstance(case.get("physical_audio_verified"), bool):
            raise ValueError("source physical-audio field must be boolean")
        if case.get("draft_error") not in KNOWN_ERRORS | {None}:
            raise ValueError("unrecognized expected error cannot enter a public replay report")
        expected_draft = checked_control(case.get("draft"), "expected draft")
        expected_physical = checked_control(case.get("physical"), "expected physical")
        expected_audio = checked_audio(case.get("draft_decoded_audio"))
        prepared.append(
            {
                "source_index": index,
                "case_id": f"{index:02d}-{case['case']}-{scenario['requested_source_seconds']}s",
                "case": case["case"],
                "source_duration_seconds": scenario["requested_source_seconds"],
                "expected": {
                    "draft": expected_draft,
                    "physical": expected_physical,
                    "draft_error": case["draft_error"],
                    "draft_decoded_audio": expected_audio,
                },
                "source_observation": {
                    "physical_audio_verified": case["physical_audio_verified"],
                    "normalized_control_comparison_matches": case[
                        "normalized_control_comparison_matches"
                    ],
                },
                "raw": case,
            }
        )
    return document, source_bytes, prepared


def atomic_write_new(destination: Path, text: str) -> None:
    """Atomically create a new file; never truncate or replace an existing one."""
    destination.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{destination.name}.", dir=destination.parent
    )
    temporary = Path(temporary_name)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as output:
            output.write(text)
            output.flush()
            os.fsync(output.fileno())
        # link(2) atomically fails if the destination already exists. The source
        # and destination share a filesystem because both are in this directory.
        os.link(temporary, destination)
        temporary.unlink()
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise


def stop_process(process) -> None:
    if process is None or process.poll() is not None:
        return
    try:
        os.killpg(process.pid, signal.SIGINT)
        process.wait(timeout=3)
    except (ProcessLookupError, subprocess.TimeoutExpired):
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait(timeout=3)


def start_receiver(case: str, public_key: Path):
    arguments = [str(RECEIVER), "0", str(public_key), "--gen1-draft"]
    if case in FAULT_SCENARIO_CASES:
        arguments.append("--fault-scenario")
    process = subprocess.Popen(
        arguments,
        cwd=PROJECT,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
        start_new_session=True,
        env=dict(os.environ, RAOP_TRACE_RTSP="0"),
    )
    try:
        selector = selectors.DefaultSelector()
        selector.register(process.stdout, selectors.EVENT_READ)
        deadline = 10.0
        for _ in range(16):
            events = selector.select(deadline)
            if not events or process.poll() is not None:
                raise RuntimeError("local receiver did not bind before its deadline")
            line = process.stdout.readline()
            if line.startswith("receiver_port="):
                port = integer(int(line.split("=", 1)[1]), "receiver port", 1, 65_535)
                selector.close()
                return process, port
        selector.close()
        raise RuntimeError("local receiver produced no bounded readiness line")
    except BaseException:
        stop_process(process)
        raise


def run_strict_probe(executable: Path, port: int, public_key: Path) -> None:
    environment = dict(os.environ)
    environment.update(
        {
            "AIRPLAY2_REPLAY_STRICT_TARGET": f"127.0.0.1:{port}",
            "AIRPLAY2_REPLAY_PUBLIC_KEY": str(public_key),
            "AIRPLAY2_REPLAY_EXPECTED_MAC": LOCAL_MAC,
            "RAOP_TRACE_RTSP": "0",
        }
    )
    result = subprocess.run(
        [
            str(executable),
            "strict_options_probe_from_runner",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ],
        cwd=PROJECT,
        env=environment,
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    if result.returncode != 0 or "strict_options_probe=verified" not in result.stdout:
        raise RuntimeError("strict Apple-Response preflight failed; replay refuses fallback")


def run_sender(case: str, seconds: int, port: int, public_key: Path, work: Path):
    command = [
        str(FUZZER),
        f"127.0.0.1:{port}",
        f"--case={case}",
        f"--audio-seconds={seconds}",
        "--rtsp-timeout-ms=2000",
        "--max-cases=1",
        f"--rsa-public-key={public_key}",
        "--local-surrogate",
    ]
    result = subprocess.run(
        command,
        cwd=work,
        env=dict(os.environ, RAOP_TRACE_RTSP="0"),
        capture_output=True,
        text=True,
        timeout=45,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError("real RAOP sender failed before producing a bounded report")
    result_root = work / "target/raop-fuzz"
    reports = list(result_root.glob("*/results.json")) if result_root.is_dir() else []
    if len(reports) != 1:
        raise RuntimeError("real RAOP sender did not create exactly one fresh report")
    rows = json.loads(bounded_read(reports[0], MAX_RESULT_BYTES))
    if not isinstance(rows, list) or len(rows) != 1 or rows[0].get("name") != case:
        raise RuntimeError("real RAOP sender result does not match the requested case")
    return rows[0]


def finish_receiver(process) -> dict:
    raw_stdout = raw_stderr = ""
    try:
        if process.stdin is not None:
            try:
                process.stdin.close()
            except BrokenPipeError:
                pass
            process.stdin = None
        raw_stdout, raw_stderr = process.communicate(timeout=15)
    except subprocess.TimeoutExpired:
        stop_process(process)
        raise RuntimeError("local receiver exceeded its decoded-audio drain deadline")
    if process.returncode != 0:
        raise RuntimeError("local receiver failed its decoded-audio verdict")
    summary = next(
        (line for line in raw_stdout.splitlines() if line.startswith("audio_summary ")),
        None,
    )
    if summary is None:
        raise RuntimeError("local receiver produced no decoded-audio summary")
    fields = dict(re.findall(r"([a-z0-9_]+)=([^ ]+)", summary))
    try:
        audio = checked_audio(
            {
                "sample_rate": int(fields["sample_rate"]),
                "channels": int(fields["channels"]),
                "stereo_frames": int(fields["stereo_frames"]),
                "concealed_packets": int(fields["concealed_packets"]),
                "left_440_power": float(fields["left_440"]),
                "right_880_power": float(fields["right_880"]),
                "left_cross_880_power": float(fields["left_cross_880"]),
                "physical_line_in": False,
                "verified_stereo": fields["verified"] == "true",
            }
        )
    except (KeyError, ValueError) as error:
        raise RuntimeError("local receiver emitted an invalid decoded-audio summary") from error
    if audio["sample_rate"] != 44_100 or audio["channels"] != 2:
        raise RuntimeError("local replay did not decode 44.1 kHz stereo audio")
    if audio["stereo_frames"] < 2_000 or not audio["verified_stereo"]:
        raise RuntimeError("local receiver did not verify meaningful decoded stereo audio")
    return audio


def actual_control(report: dict) -> dict:
    return checked_control(
        {
            "negotiated_statuses": report.get("negotiation"),
            "record_status": report.get("record_status"),
            "record_timeout": report.get("record_timeout"),
            "stop_stage": report.get("stop_stage"),
            "requested_recovery": report.get("recovery_requests", []),
            "recovery_responses": report.get("recovery_responses_sent"),
            "duplicate_frames": report.get("duplicate_frames_sent"),
            "reordered_frames": report.get("reordered_frames_sent"),
            "control_responses": report.get("control_responses"),
        },
        "actual control",
    )


def timing_observations(report: dict) -> dict:
    result = {}
    for key in ("audio_frames", "timing_requests", "timing_responses", "elapsed_ms", "recovery_wait_ms"):
        result[key] = integer(report.get(key), key, 0, 600_000)
    result["clock_before_record_reported"] = "clock_before_record" in report
    raw_clock = report.get("clock_before_record")
    result["clock_before_record"] = (
        None
        if raw_clock is None
        else status_pairs([raw_clock], "observed clock exchange")[0]
    )
    if result["timing_responses"] > result["timing_requests"]:
        raise ValueError("timing responses cannot exceed timing requests")
    return result


def matches_physical(source_case: dict, actual: dict, actual_error) -> bool:
    # Preserve the reserved comparator's only allowed stage transformation.
    first = copy.deepcopy(source_case["physical"])
    second = copy.deepcopy(actual)
    first_stage = first.pop("stop_stage")
    second_stage = second.pop("stop_stage")
    if first_stage != second_stage:
        if (first_stage, second_stage) != (
            "measured_stereo_tone",
            "acknowledged_without_audio_verification",
        ):
            return False
        if source_case.get("physical_error") is not None or actual_error is not None:
            return False
    return first == second


def execute_scenario(prepared: dict, strict_probe: Path | None, work: Path) -> dict:
    case_work = work / f"case-{prepared['source_index']:02d}"
    case_work.mkdir()
    public_key = case_work / "receiver-public.pem"
    receiver = None
    skipped_budget = 5 if prepared["case"] == "recovery_full_original_with_clock" else 0
    try:
        receiver, port = start_receiver(prepared["case"], public_key)
        if strict_probe is not None:
            run_strict_probe(strict_probe, port, public_key)
        raw_report = run_sender(
            prepared["case"],
            prepared["source_duration_seconds"],
            port,
            public_key,
            case_work,
        )
        decoded = finish_receiver(receiver)
        receiver = None
    finally:
        stop_process(receiver)

    raw_error = raw_report.get("error")
    if raw_error is not None and not isinstance(raw_error, str):
        raise ValueError("sender error must be null or a string")
    actual = actual_control(raw_report)
    expected = prepared["expected"]
    comparison = {
        "draft_control_matches": actual == expected["draft"],
        "draft_error_matches": raw_error == expected["draft_error"],
        "draft_audio_verdict_matches": decoded["verified_stereo"]
        == expected["draft_decoded_audio"]["verified_stereo"],
    }
    physical_match = matches_physical(prepared["raw"], actual, raw_error)
    comparison["physical_control_match_observed"] = physical_match
    comparison["physical_control_match_matches_source"] = (
        physical_match == prepared["source_observation"]["normalized_control_comparison_matches"]
    )
    matched = all(
        value for key, value in comparison.items() if key != "physical_control_match_observed"
    )
    return {
        "case_id": prepared["case_id"],
        "source_index": prepared["source_index"],
        "case": prepared["case"],
        "input": {
            "source_duration_seconds": prepared["source_duration_seconds"],
            "local_matching_public_key_supplied": True,
            "max_recoverable_skipped_packets": skipped_budget,
            "strict_options_preflight_selected": strict_probe is not None,
        },
        "source_observation": prepared["source_observation"],
        "expected": expected,
        "actual": {
            "draft": actual,
            # Raw diagnostics may contain arbitrary network/session data. Only
            # observed allow-listed errors are retained verbatim.
            "draft_error": sanitized_error(raw_error),
            "timing_and_media": timing_observations(raw_report),
            "decoded_audio": decoded,
            "strict_options_preflight_verified": strict_probe is not None,
        },
        "comparison": comparison,
        "semantic_transcript_matches": matched,
    }


def require_bounded_fields(value, allowed: set[str], label: str) -> None:
    if not isinstance(value, dict):
        raise ValueError(f"{label} must be an object")
    if not set(value).issubset(allowed):
        raise ValueError(f"{label} contains an unlisted field")


def print_checked_report(path: Path) -> None:
    report = json.loads(bounded_read(path, 2 * 1024 * 1024))
    require_bounded_fields(
        report,
        {
            "schema_version", "kind", "receiver_profile", "execution", "status",
            "qualification", "qualified_surrogate", "qualification_limits",
            "excluded_material", "cases",
        },
        "semantic report",
    )
    require_bounded_fields(
        report.get("execution"),
        {
            "mode", "physical_receivers_contacted", "source_name", "source_sha256",
            "scenario_count", "matching_scenarios",
        },
        "replay execution",
    )
    if (
        not isinstance(report, dict)
        or report.get("kind") != "gen1_semantic_replay_execution"
        or report.get("schema_version") != 1
        or report.get("execution", {}).get("physical_receivers_contacted") is not False
        or report.get("qualified_surrogate") is not False
    ):
        raise ValueError("not a bounded loopback semantic replay report")
    _, _, prepared = load_scenarios(DEFAULT_SOURCE)
    expected_by_index = {row["source_index"]: row["case_id"] for row in prepared}
    cases = report.get("cases")
    if not isinstance(cases, list) or not 0 < len(cases) <= 64:
        raise ValueError("semantic report case list must be bounded and nonempty")
    if report.get("execution", {}).get("scenario_count") != len(cases):
        raise ValueError("semantic report has an inconsistent case list")
    for case in cases:
        if not isinstance(case, dict) or case.get("source_index") not in expected_by_index:
            raise ValueError("semantic report contains an unlisted case")
        if case.get("case_id") != expected_by_index[case["source_index"]]:
            raise ValueError("semantic report does not identify its source observation")
        source_duration = case.get("input", {}).get("source_duration_seconds")
        require_bounded_fields(
            case,
            {
                "case_id", "source_index", "case", "input", "source_observation",
                "expected", "actual", "comparison", "semantic_transcript_matches",
            },
            "case report",
        )
        require_bounded_fields(
            case.get("actual"),
            {"draft", "draft_error", "timing_and_media", "decoded_audio", "strict_options_preflight_verified"},
            "actual case result",
        )
        require_bounded_fields(
            case.get("input"),
            {"source_duration_seconds", "local_matching_public_key_supplied", "max_recoverable_skipped_packets", "strict_options_preflight_selected"},
            "case input",
        )
        require_bounded_fields(
            case.get("source_observation"),
            {"physical_audio_verified", "normalized_control_comparison_matches"},
            "source observation",
        )
        require_bounded_fields(
            case.get("expected"),
            {"draft", "physical", "draft_error", "draft_decoded_audio"},
            "expected case result",
        )
        integer(source_duration, "report source_duration_seconds", 1, 3_600)
        checked_control(case.get("actual", {}).get("draft"), "actual report control")
        checked_audio(case.get("actual", {}).get("decoded_audio"))
        comparison = case.get("comparison")
        if (
            not isinstance(comparison, dict)
            or set(comparison)
            != {
                "draft_control_matches",
                "draft_error_matches",
                "draft_audio_verdict_matches",
                "physical_control_match_observed",
                "physical_control_match_matches_source",
            }
            or not all(type(value) is bool for value in comparison.values())
            or type(case.get("semantic_transcript_matches")) is not bool
        ):
            raise ValueError("semantic report comparison must contain explicit booleans")
    print(json.dumps(report, indent=2), flush=True)


def build_tools() -> Path:
    build = subprocess.run(
        [
            "cargo",
            "build",
            "--example",
            "raop_fuzz",
            "--example",
            "raop_decode_receiver",
        ],
        cwd=PROJECT,
        capture_output=True,
        text=True,
        timeout=900,
        check=False,
    )
    if build.returncode != 0:
        raise RuntimeError("failed to build the fixed local replay executables")
    test_build = subprocess.run(
        [
            "cargo",
            "test",
            "--test",
            "raop_semantic_replay",
            "--no-run",
            "--message-format=json",
        ],
        cwd=PROJECT,
        capture_output=True,
        text=True,
        timeout=900,
        check=False,
    )
    if test_build.returncode != 0:
        raise RuntimeError("failed to build the strict replay control")
    executables = []
    for line in test_build.stdout.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (
            message.get("reason") == "compiler-artifact"
            and message.get("target", {}).get("name") == "raop_semantic_replay"
            and message.get("executable")
        ):
            executables.append(Path(message["executable"]))
    if len(set(executables)) != 1:
        raise RuntimeError("could not identify the strict replay control executable")
    return executables[0]


def self_test() -> None:
    source = DEFAULT_SOURCE
    document, _, prepared = load_scenarios(source)
    assert len(prepared) == 9
    duplicates = [
        (row["source_index"], row["source_duration_seconds"])
        for row in prepared
        if row["case"] == "duplicate_frame_with_clock"
    ]
    assert duplicates == [(3, 1), (9, 3)]
    assert prepared[6]["expected"]["draft"]["control_responses"] == [["pause", 501]]
    assert prepared[7]["expected"]["draft"]["control_responses"] == [
        ["flush", 200],
        ["resume", 455],
    ]
    invalid = copy.deepcopy(document)
    invalid["cases"][0]["source_duration_seconds"] = True
    with tempfile.TemporaryDirectory(prefix="raop-replay-self-test-") as temporary:
        root = Path(temporary)
        bad_source = root / "invalid.json"
        bad_source.write_text(json.dumps(invalid), encoding="utf-8")
        try:
            load_scenarios(bad_source)
        except ValueError:
            pass
        else:
            raise AssertionError("boolean source duration must not pass as an integer")
        destination = root / "created.json"
        atomic_write_new(destination, "first\n")
        try:
            atomic_write_new(destination, "replacement\n")
        except FileExistsError:
            pass
        else:
            raise AssertionError("atomic output creation replaced an existing artifact")
        assert destination.read_text(encoding="utf-8") == "first\n"

    pause = copy.deepcopy(prepared[6]["expected"]["draft"])
    assert not matches_physical(
        prepared[6]["raw"], dict(pause, stop_stage="acknowledged_without_audio_verification"), None
    )
    flush = copy.deepcopy(prepared[7]["expected"]["draft"])
    assert flush["control_responses"][-1] == ["resume", 455]
    assert sanitized_error("private endpoint 192.0.2.1 details") != "private endpoint 192.0.2.1 details"
    timing = timing_observations({
        "audio_frames": 126, "timing_requests": 1, "timing_responses": 1,
        "elapsed_ms": 2000, "recovery_wait_ms": 0,
        "clock_before_record": ["sync", 200],
    })
    assert timing["clock_before_record"] == ["sync", 200]
    assert timing["clock_before_record_reported"] is True
    unreported_clock = timing_observations({
        "audio_frames": 126, "timing_requests": 1, "timing_responses": 1,
        "elapsed_ms": 2000, "recovery_wait_ms": 0,
    })
    assert unreported_clock["clock_before_record"] is None
    assert unreported_clock["clock_before_record_reported"] is False
    try:
        timing_observations({"audio_frames": 0, "timing_requests": 0, "timing_responses": 0, "elapsed_ms": 0, "recovery_wait_ms": 0, "clock_before_record": [["sync", 200]]})
    except ValueError:
        pass
    else:
        raise AssertionError("single clock pair must not be wrapped in an extra list")
    empty_recovery = copy.deepcopy(prepared[4]["expected"]["draft"])
    assert empty_recovery["requested_recovery"] == []
    assert any("do not establish recovery support" in item for item in QUALIFICATION_LIMITS)
    print("semantic replay: nine observations, duplicate identities and exact negative controls preserved")
    print("semantic replay: strict bounds, error redaction and atomic no-replace output verified")


def report_document(source: Path, source_bytes: bytes, cases: list[dict]) -> dict:
    matched = all(case["semantic_transcript_matches"] for case in cases)
    return {
        "schema_version": 1,
        "kind": "gen1_semantic_replay_execution",
        "receiver_profile": "airport_express_gen1_draft",
        "execution": {
            "mode": "fresh_ipv4_loopback",
            "physical_receivers_contacted": False,
            "source_name": source.name,
            "source_sha256": hashlib.sha256(source_bytes).hexdigest(),
            "scenario_count": len(cases),
            "matching_scenarios": sum(
                case["semantic_transcript_matches"] for case in cases
            ),
        },
        "status": "all_semantic_transcripts_matched" if matched else "semantic_mismatch",
        "qualification": "partial",
        "qualified_surrogate": False,
        "qualification_limits": QUALIFICATION_LIMITS,
        "excluded_material": [
            "private keys and session secrets",
            "raw audio and packet captures",
            "network addresses and volatile ports",
            "raw sender/receiver diagnostics",
        ],
        "cases": cases,
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, default=DEFAULT_SOURCE, help="bounded differential JSON")
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("target/raop-semantic-replay/report.json"),
        help="new sanitized JSON destination (never replaced)",
    )
    parser.add_argument(
        "--case",
        action="append",
        choices=sorted(REPLAY_CASES),
        help="allow-listed case to run; repeated names preserve duplicate observations",
    )
    parser.add_argument(
        "--strict-apple-response",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="verify a separate strict OPTIONS preflight before every case (default: enabled)",
    )
    parser.add_argument("--self-test", action="store_true", help="run offline validations only")
    parser.add_argument(
        "--print-report",
        action="store_true",
        help="validate an existing --output report and print it without executing cases",
    )
    arguments = parser.parse_args(argv)
    if arguments.self_test:
        self_test()
        return 0
    if arguments.print_report:
        print_checked_report(arguments.output)
        return 0
    if arguments.output.exists():
        parser.error("output already exists; choose a new destination")
    _, source_bytes, prepared = load_scenarios(arguments.input)
    if arguments.case:
        selected = set(arguments.case)
        prepared = [row for row in prepared if row["case"] in selected]
    if not prepared:
        parser.error("case selection produced no scenarios")
    strict_probe = build_tools() if arguments.strict_apple_response else None
    if strict_probe is None:
        # The sender/receiver are still fixed executables even when the strict
        # preflight is explicitly disabled; never use PATH or artifact commands.
        subprocess.run(
            [
                "cargo",
                "build",
                "--example",
                "raop_fuzz",
                "--example",
                "raop_decode_receiver",
            ],
            cwd=PROJECT,
            capture_output=True,
            text=True,
            timeout=900,
            check=True,
        )
    with tempfile.TemporaryDirectory(prefix="raop-semantic-replay-") as temporary:
        cases = [
            execute_scenario(prepared_case, strict_probe, Path(temporary))
            for prepared_case in prepared
        ]
    report = report_document(arguments.input, source_bytes, cases)
    atomic_write_new(arguments.output, json.dumps(report, indent=2) + "\n")
    print(
        json.dumps(
            {
                "status": report["status"],
                "output": str(arguments.output),
                "scenarios": len(cases),
                "matched": report["execution"]["matching_scenarios"],
                "qualified_surrogate": False,
            }
        )
    )
    return 0 if report["status"] == "all_semantic_transcripts_matched" else 2


if __name__ == "__main__":
    raise SystemExit(main())
