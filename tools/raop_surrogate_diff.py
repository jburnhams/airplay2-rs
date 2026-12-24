#!/usr/bin/env python3
"""Bounded live RAOP differential: physical receiver versus local draft.

Uses actual senders, UDP clock/control streams, and receiver-side decoded audio,
not a replayed 200 response or a packet dump with inherited session secrets.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import select
import signal
import subprocess
import tempfile
from pathlib import Path

PROJECT = Path(__file__).resolve().parent.parent
FUZZER = PROJECT / "target/debug/examples/raop_fuzz"
RECEIVER = PROJECT / "target/debug/examples/raop_decode_receiver"


def stop_process(process):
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


def fuzzer(target, case, seconds, public_key, capture_target=None):
    command = [str(FUZZER), target, f"--case={case}",
               f"--audio-seconds={seconds}", "--rtsp-timeout-ms=2000", "--max-cases=1"]
    if public_key:
        command.extend(("--rsa-public-key=" + str(public_key), "--local-surrogate"))
    if capture_target:
        command.append("--capture-target=" + capture_target)
    environment = dict(os.environ, RAOP_TRACE_RTSP="0")
    # Physical captures are written outside the repository by the fuzz driver.
    root = (PROJECT/"target/raop-fuzz" if public_key
            else Path(os.environ["RAOP_RECOVERY_PRIVATE_DIR"]))
    root.mkdir(parents=True, exist_ok=True)
    previous = max((p.stat().st_mtime_ns for p in root.iterdir()), default=0)
    result = subprocess.run(command, cwd=PROJECT, capture_output=True, text=True,
                            env=environment, timeout=45)
    if result.returncode:
        raise RuntimeError("fuzzer did not produce a report: " + result.stderr[-2000:])
    reports = sorted(root.iterdir(), key=lambda p: p.stat().st_mtime_ns)
    assert reports and reports[-1].stat().st_mtime_ns > previous, "missing fresh fuzz report"
    rows = json.loads((reports[-1]/"results.json").read_text())
    assert len(rows) == 1 and rows[0]["name"] == case
    row = rows[0]
    row.pop("capture_file", None)
    return row


def surrogate(case, seconds, work):
    public_key = work / "receiver-public.pem"
    receiver = None
    short_fault_cases = {
        "pause_resume_with_clock", "flush_resume_with_clock",
        "recovery_full_original_with_clock", "recovery_suffix_original_with_clock",
        "duplicate_frame_with_clock", "reordered_frame_with_clock",
    }
    try:
        receiver = subprocess.Popen(
            [str(RECEIVER), "0", str(public_key), "--gen1-draft"]
            + (["--fault-scenario"] if case in short_fault_cases else []),
            cwd=PROJECT, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        port = None
        while port is None:
            ready, _, _ = select.select([receiver.stdout], [], [], 10)
            if not ready or receiver.poll() is not None:
                raise RuntimeError("draft receiver did not bind: " + receiver.stderr.read()[-2000:])
            line = receiver.stdout.readline()
            if line.startswith("receiver_port="):
                port = int(line.split("=", 1)[1])
        report = fuzzer(f"127.0.0.1:{port}", case, seconds, public_key)
        # Drain the decoded stream before requesting the receiver's final
        # sample verdict. A negotiated result does not stand in for audio.
        receiver.stdin.close()
        receiver.wait(timeout=15)
        text, errors = receiver.stdout.read(), receiver.stderr.read()
        (work / (case + "-receiver-output.log")).write_text(text)
        (work / (case + "-receiver-errors.log")).write_text(errors)
        summary = next((line for line in text.splitlines() if line.startswith("audio_summary")), None)
        if summary is None:
            raise RuntimeError("draft receiver gave no decoded-audio verdict: " + errors[-2000:])
        fields = dict(re.findall(r"([a-z0-9_]+)=([^ ]+)", summary))
        audio = {
            "stereo_frames": int(fields["stereo_frames"]),
            "concealed_packets": int(fields["concealed_packets"]),
            "left_440_power": float(fields["left_440"]),
            "right_880_power": float(fields["right_880"]),
            "physical_line_in": False,
            "verified_stereo": fields["verified"] == "true",
        }
        assert audio["stereo_frames"] >= 2_000, "local transport produced no meaningful audio"
        assert audio["verified_stereo"], "local receiver did not verify source tones: " + summary
        if receiver.returncode:
            raise RuntimeError("draft receiver failed its live validation")
        return report, audio
    finally:
        stop_process(receiver)


def normalized(report):
    recoveries = report.get("recovery_requests", [])
    return {
        "negotiated_statuses": report.get("negotiation"),
        "record_status": report.get("record_status"),
        "record_timeout": report.get("record_timeout"),
        "stop_stage": report.get("stop_stage"),
        "requested_recovery": recoveries,
        "recovery_responses": report.get("recovery_responses_sent"),
        "duplicate_frames": report.get("duplicate_frames_sent"),
        "reordered_frames": report.get("reordered_frames_sent"),
        "control_responses": report.get("control_responses"),
    }


def control_comparison_matches(physical, draft):
    first = normalized(physical)
    second = normalized(draft)
    first_stage = first.pop("stop_stage")
    second_stage = second.pop("stop_stage")
    if first_stage != second_stage:
        # The physical acoustic measurement and the surrogate's separate decoded
        # verdict are different observation modalities. Their original labels
        # remain in the report; no other state/phase difference is normalized.
        if (first_stage, second_stage) != (
            "measured_stereo_tone", "acknowledged_without_audio_verification"
        ):
            return False
        if physical.get("error") or draft.get("error"):
            return False
    return first == second


REPLAY_CASES = {
    "sync_and_timing_before_record", "sync_and_timing_before_record_pcm",
    "duplicate_frame_with_clock", "reordered_frame_with_clock",
    "recovery_full_original_with_clock", "recovery_suffix_original_with_clock",
    "pause_resume_with_clock", "flush_resume_with_clock",
}


def replay_plan(source: Path):
    """Offline, narrowed semantic scenarios, not a raw wire or key replay."""
    document = json.loads(source.read_text())
    if document.get("schema_version") != 1 or document.get("source_kind") != "live_differential":
        raise ValueError("replay input must be the versioned live differential")
    if document.get("receiver_profile") != "airport_express_gen1_draft":
        raise ValueError("replay input must explicitly select the gen 1 draft profile")
    if document.get("qualification") != "partial" or document.get("qualified_surrogate") is not False:
        raise ValueError("replay preserves partial qualification, never silently promotes it")
    scenarios = document.get("cases")
    if not isinstance(scenarios, list) or not 1 <= len(scenarios) <= 16:
        raise ValueError("replay requires one to sixteen bounded observations")
    plan = []
    for case in scenarios:
        name = case.get("case")
        seconds = case.get("source_duration_seconds")
        if name not in REPLAY_CASES:
            raise ValueError("unrecognized or non-replayable scenario name")
        if type(seconds) is not int or not 1 <= seconds <= 3:
            raise ValueError("replay source duration must be an integer from one to three seconds")
        plan.append({
            "case": name,
            "requested_source_seconds": seconds,
            "expected_record_status": case["physical"]["record_status"],
            "expected_draft_record_status": case["draft"]["record_status"],
            "physical_audio_verified": case.get("physical_audio_verified"),
            "draft_audio_verified": case["draft_decoded_audio"].get("verified_stereo"),
            "expected_control_responses": case["physical"].get("control_responses"),
            "expected_normalized_control_match": case.get("normalized_control_comparison_matches"),
            "physical_error": case.get("physical_error"),
            "draft_error": case.get("draft_error"),
        })
    return {
        "kind": "semantic_replay_plan",
        "profile": document["receiver_profile"],
        "qualification": "partial",
        "qualified_surrogate": False,
        "source_name": source.name,
        "source_sha256": hashlib.sha256(source.read_bytes()).hexdigest(),
        "scenarios": plan,
        "excluded_material": ["session secrets", "private keys", "raw audio", "raw packet captures", "network addresses"],
        "live_execution": "not requested; --replay-plan only",
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--physical-target", required=True,
                        help="Explicit physical IP:RTSP-port to test")
    parser.add_argument("--case", action="append", required=True,
                        choices=["sync_and_timing_before_record", "sync_and_timing_before_record_pcm",
                                 "duplicate_frame_with_clock", "reordered_frame_with_clock",
                                 "recovery_full_original_with_clock", "recovery_suffix_original_with_clock",
                                 "pause_resume_with_clock", "flush_resume_with_clock"])
    parser.add_argument("--capture-target", required=True,
                        help="Line-in source or sink monitor passed to the physical fuzz run")
    parser.add_argument("--audio-seconds", type=int, default=2, choices=[1, 2, 3])
    parser.add_argument("--output", type=Path, required=True,
                        help="Private destination for sanitized normalized results")
    args = parser.parse_args()
    if not (1 <= len(args.case) <= 8):
        raise SystemExit("one to eight explicit cases are permitted")
    # Fail before any live traffic rather than after the run.
    if args.output.exists():
        raise SystemExit("--output already exists")
    private_dir = os.environ.get("RAOP_RECOVERY_PRIVATE_DIR", "")
    if not Path(private_dir).is_absolute() or Path(private_dir).is_relative_to(PROJECT):
        raise SystemExit("set RAOP_RECOVERY_PRIVATE_DIR to an absolute path outside the repository")
    rows = []
    with tempfile.TemporaryDirectory(prefix="raop-differential-") as private:
        for case in args.case:
            physical = fuzzer(args.physical_target, case, args.audio_seconds, None,
                              args.capture_target)
            draft, audio = surrogate(case, args.audio_seconds, Path(private))
            comparison = control_comparison_matches(physical, draft)
            rows.append({
                "case": case,
                "physical": normalized(physical),
                "draft": normalized(draft),
                "physical_audio_verified": physical["physical_tone_pass"] is True,
                "physical_error": physical.get("error"),
                "draft_decoded_audio": audio,
                "draft_error": draft.get("error"),
                "normalized_control_comparison_matches": comparison,
            })
    result = {
        "observation_kind": "live_differential",
        "qualification": "partial",
        "qualified_surrogate": False,
        "device_profile": "airport_express_gen1_draft",
        "public_key_source": "transient matching local receiver; never physical-device override",
        "audio_duration_requested_seconds": args.audio_seconds,
        "cases": rows,
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open("x", encoding="utf-8") as output:
        output.write(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2))


def self_test():
    base = {
        "negotiation": [["options", 200]],
        "record_status": 200,
        "record_timeout": False,
        "stop_stage": "measured_stereo_tone",
        "recovery_requests": [],
        "recovery_responses_sent": 0,
        "duplicate_frames_sent": 0,
        "reordered_frames_sent": False,
        "control_responses": [],
        "error": None,
    }
    other = dict(base, stop_stage="acknowledged_without_audio_verification")
    assert control_comparison_matches(base, other), "allow only documented observation-modality stage"
    assert not control_comparison_matches(base, dict(other, record_status=455))
    assert not control_comparison_matches(base, dict(other, recovery_requests=[[12, 1]]))
    assert not control_comparison_matches(dict(base, reordered_frames_sent=True), other)
    assert not control_comparison_matches(
        dict(base, error="audio mismatch"), other
    )
    pause = dict(base, stop_stage="pause", control_responses=[["pause", 501]])
    assert control_comparison_matches(pause, pause)
    assert not control_comparison_matches(pause, other), "audio success must not replace a control phase"
    planned = replay_plan(PROJECT / "tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json")
    assert planned["kind"] == "semantic_replay_plan"
    assert len(planned["scenarios"]) == 9
    duplicates = [scenario["requested_source_seconds"] for scenario in planned["scenarios"]
                  if scenario["case"] == "duplicate_frame_with_clock"]
    assert duplicates == [1, 3], "both distinct duplicate observations must be replayable"
    invalid = {
        "schema_version": 1,
        "source_kind": "live_differential",
        "receiver_profile": "airport_express_gen1_draft",
        "qualification": "partial",
        "qualified_surrogate": False,
        "cases": [{"case": "sync_and_timing_before_record", "source_duration_seconds": 0}],
    }
    with tempfile.NamedTemporaryFile(mode="w", suffix=".json") as fixture:
        json.dump(invalid, fixture)
        fixture.flush()
        try:
            replay_plan(Path(fixture.name))
        except ValueError:
            pass
        else:
            raise AssertionError("invalid replay durations must be rejected")
    multi_control = dict(base, stop_stage="resume", control_responses=[["flush", 200], ["resume", 455]])
    assert control_comparison_matches(multi_control, multi_control)
    assert not control_comparison_matches(
        multi_control, dict(multi_control, control_responses=[["flush", 200]])
    ), "a later resume failure must not disappear during normalization"
    print("control comparison preserves phases, statuses, recovery and packet differences")
    print("semantic replay preserves durations and rejects invalid inputs")


if __name__ == "__main__":
    import sys
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    elif len(sys.argv) in (3, 5) and sys.argv[1] == "--replay-plan":
        plan = replay_plan(Path(sys.argv[2]))
        text = json.dumps(plan, indent=2) + "\n"
        if len(sys.argv) == 5:
            if sys.argv[3] != "--output":
                raise SystemExit("expected --output <destination>, or omit it for stdout")
            destination = Path(sys.argv[4])
            destination.parent.mkdir(parents=True, exist_ok=True)
            with destination.open("x", encoding="utf-8") as output:
                output.write(text)
        else:
            print(text, end="")
    else:
        main()
