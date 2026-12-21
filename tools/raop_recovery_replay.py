#!/usr/bin/env python3
"""Run a separate, bounded gen 1 recovery-calibration semantic comparison.

Physical observations are read only from the sanitized checked-in comparison input.
Replay itself creates fresh loopback RSA/session keys and uses the unmodified fuzzer.
There is intentionally no endpoint, audio capture, or arbitrary subprocess option.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import math
import os
import re
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

import raop_semantic_replay as transport

PROJECT = transport.PROJECT
DEFAULT_INPUT = PROJECT / "tests/captures/airport-express-gen1/airtunes-105.1/recovery-semantic-comparison.json"
ORIGINAL_DRAFT = PROJECT / "tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json"
MAX_INPUT_BYTES = 128 * 1024
CASE_ID = re.compile(r"recovery_gap_(1|4|16)_(observe|full_original|suffix_original)\Z")
FORMATS = {"observe": "observe_only", "full_original": "full_original", "suffix_original": "suffix_preserving"}
OUTCOMES = {
    "requests_observed_without_response", "responses_sent_recovery_marker_not_detected",
    "responses_sent_recovery_marker_observed", "responses_sent_without_audio_measurement",
    "requests_observed_no_buffered_response", "no_request_within_deadline",
    "only_noncanonical_request_lengths_observed", "not_applicable",
}
PARENT_SHA256 = {
    "src/receiver/control_receiver.rs": "bcd3ca562c7fa3d06d4f5dbe1b87e3268782d666a872c26d29b63e2c235cf1ef",
    "src/receiver/receiver_manager.rs": "0998d3c7b318e7dc74f4517c65aa0adde0e435f3c1f6b510750f1681f43d3997",
    "examples/raop_fuzz.rs": "2867f4e657708fff09e975e58948c399eb3b9107dba1a4871e48da07c14ba436",
    "tests/raop_recovery_calibration.rs": "390c7ca4280e66566c96de455de1276f23c31a6a8d0d80348e75d50c2c613b0b",
}
LIMITS = [
    "This is a separate recovery-calibration comparison; the original nine-case differential is unchanged, including its distinct one-second and three-second duplicate observations.",
    "Retained physical observations are inputs, not replayed network sessions. This runner did not contact a physical receiver or change audio routing.",
    "Physical baseline tone and protocol retries are separate from recovery-audio success. No physical case passed the existing >=0.95 bidirectional marker-correlation gate.",
    "Local full-original acceptance, baseline decoded tone, and a sender's response count do not prove physical recovery-audio fidelity.",
    "Local marker/audio-success remains false: the fuzzer has no physical measurement in loopback. No loopback result is promoted to qualified_surrogate.",
    "Physical capture correlation windows are not an assertion of exact raw PCM equivalence.",
    "Empty/missing request observations provide no support or recovery answer. Unexpected responses are not automatically accepted.",
    "Optional 16-byte timestamp parsing is local-only. No valid hardware optional-16 request was observed; the old padded 12-byte form is rejected.",
    "Failed pre-startup physical batches are excluded from this comparison and do not establish recovery support or unsupportedness.",
]
EXCLUDED = ["secrets", "session keys", "private keys", "host addresses", "private capture paths", "raw audio", "capture-file contents"]


def fields(value, allowed, label):
    if not isinstance(value, dict) or not set(value).issubset(allowed):
        raise ValueError(f"{label} has unrecognized fields or is not an object")


def exact(value, required, label):
    fields(value, required, label)
    if set(value) != required:
        raise ValueError(f"{label} is missing required fields")


def string(value, label, expression=None):
    if not isinstance(value, str) or len(value) > 256:
        raise ValueError(f"{label} must be a bounded string")
    if expression is not None and not expression.fullmatch(value):
        raise ValueError(f"{label} is outside the allow-list")
    return value


def correlation(value, label):
    if type(value) not in (int, float) or not math.isfinite(value) or not 0 <= value <= 1:
        raise ValueError(f"{label} must be a finite correlation from zero to one")
    return float(value)


def request_object(raw, physical):
    canonical_keys = {"first_sequence", "count", "datagram_len", "control_length_words", "after_gap_ms", "responses_sent"}
    if physical:
        exact(raw, canonical_keys, "physical request observation")
    else:
        marker = raw.get("physical_request_type_0x55", True)
        if type(marker) is not bool or not marker:
            raise ValueError("normalized request type must be the measured 0x55 control type")
        if not canonical_keys <= set(raw) or set(raw) - canonical_keys - {"optional_ntp_seconds", "optional_ntp_fraction", "physical_request_type_0x55"}:
            raise ValueError("local request observation has wrong required fields or unexpected data")
        timestamp = [raw.get(key) for key in ("optional_ntp_seconds", "optional_ntp_fraction")]
        if not (timestamp == [None, None] or all(transport.integer(value, "optional local NTP field", 0, 0xffffffff) is not None for value in timestamp)):
            raise ValueError("local optional16 timestamp must be wholly present or wholly absent, with bounded fields")
        if timestamp != [None, None] and raw["datagram_len"] != 16:
            raise ValueError("an optional NTP timestamp is not valid on an eight-byte request")
        if timestamp == [None, None] and raw["datagram_len"] == 16:
            raise ValueError("local optional16 must expose its actual timestamp fields")
    result = {"first_sequence": transport.integer(raw["first_sequence"], "request first", 0, 65535)}
    # Count is read explicitly; never infer it from the datagram or derive a
    # missing request when none was received. No interpretation of timestamps
    # is needed to compare these eight-byte physical forms.
    for key, limit in (("count", 65535), ("control_length_words", 65535), ("responses_sent", 65535)):
        result[key] = transport.integer(raw[key], key, 0, limit)
    size = transport.integer(raw["datagram_len"], "request datagram length", 1, 16)
    if physical and size != 8:
        raise ValueError("physical request input must preserve its actual eight-byte length")
    after = raw["after_gap_ms"]
    if after is not None:
        after = transport.integer(after, "request gap offset", 0, 120_000)
    result.update(datagram_len=size, after_gap_ms=after)
    result["physical_request_type_0x55"] = True
    words = result["control_length_words"]
    if not ((size == 8 and words in (0, 1, 2)) or (size == 16 and words == 4)):
        raise ValueError("request has a noncanonical header/length combination")
    return result


def parse_control_request(data, allow_optional_16=False):
    """Independent offline parser used only for shape tests, not fabricated replay outcomes."""
    if not isinstance(data, bytes) or len(data) not in (8, 16):
        return None
    if len(data) == 16 and not allow_optional_16:
        return None
    words = int.from_bytes(data[2:4], "big")
    if data[0] >> 6 != 2 or data[1] & 0x7f != 0x55:
        return None
    if (len(data) == 8 and words not in (0, 1, 2)) or (len(data) == 16 and words != 4):
        return None
    return {
        "first_sequence": int.from_bytes(data[4:6], "big"),
        "count": int.from_bytes(data[6:8], "big"),
        "datagram_len": len(data),
        "control_length_words": words,
        "after_gap_ms": None,
        "responses_sent": 0,
    }


def load_input(path=DEFAULT_INPUT, raw_document=None):
    raw = json.loads(transport.bounded_read(path, MAX_INPUT_BYTES)) if raw_document is None else raw_document
    exact(raw, {"schema_version", "kind", "section", "qualified_surrogate", "source", "qualification", "cases", "local_only_controls", "excluded_material"}, "recovery input")
    if raw["schema_version"] != 1 or raw["kind"] != "gen1_recovery_semantic_comparison" or raw["section"] != "recovery-calibration" or raw["qualified_surrogate"] is not False:
        raise ValueError("unexpected recovery-calibration schema")
    exact(raw["source"], {"description", "source_duration_seconds", "original_draft_fixture_unchanged", "pre_startup_timeout_batches_included"}, "physical source")
    if raw["source"]["source_duration_seconds"] != 3 or raw["source"]["original_draft_fixture_unchanged"] is not True or raw["source"]["pre_startup_timeout_batches_included"] is not False:
        raise ValueError("recovery input must be separate from the original draft and failed startup batches")
    exact(raw["qualification"], {"physical_line_in", "minimum_marker_correlation", "qualified_surrogate", "physical_audio_pending", "no_raw_pcm_exactness_claim", "attempted_retransmission_not_audio_success"}, "physical qualification")
    if raw["qualification"] != {"physical_line_in": True, "minimum_marker_correlation": .95, "qualified_surrogate": False, "physical_audio_pending": True, "no_raw_pcm_exactness_claim": True, "attempted_retransmission_not_audio_success": True}:
        raise ValueError("physical marker and qualification limits must not be weakened")
    cases = raw["cases"]
    if not isinstance(cases, list) or not 1 <= len(cases) <= 9:
        raise ValueError("recovery input must contain at most nine explicitly named cases")
    checked = []
    for case in cases:
        exact(case, {"case_id", "input", "physical"}, "recovery case")
        name = CASE_ID.fullmatch(case["case_id"])
        if name is None:
            raise ValueError("unlisted recovery case")
        gap, action = int(name.group(1)), name.group(2)
        exact(case["input"], {"audio_seconds", "codec", "gap_start", "gap_length", "dropped_audio_frames", "response_format", "recovery_deadline_ms"}, "recovery input case")
        inp = case["input"]
        if inp["audio_seconds"] != 3 or inp["codec"] != "alac" or inp["gap_start"] != 16 or inp["gap_length"] != gap or inp["dropped_audio_frames"] != gap or inp["response_format"] != FORMATS[action]:
            raise ValueError("recovery case does not match its bounded measured input")
        transport.integer(inp["recovery_deadline_ms"], "recovery deadline", 100, 1_500)
        physical = case["physical"]
        exact(physical, {"control", "requests", "recovery_responses_sent", "outcome", "audio", "error"}, "physical observation")
        exact(physical["control"], {"record_status", "timing_requests", "timing_responses", "malformed_recovery_requests"}, "physical control")
        for key, upper in (("record_status", 599), ("timing_requests", 60), ("timing_responses", 60), ("malformed_recovery_requests", 4096)):
            transport.integer(physical["control"][key], key, 0, upper)
        if physical["control"]["record_status"] != 200 or physical["control"]["timing_requests"] < 1 or physical["control"]["timing_requests"] != physical["control"]["timing_responses"]:
            raise ValueError("meaningful physical calibration requires acknowledged RECORD and answered clocks")
        physical["control"]["clock_exchanges_answered"] = True
        physical["control"]["working_clock"] = True
        requests = physical["requests"]
        if not isinstance(requests, list) or len(requests) > 4096:
            raise ValueError("physical request observation must be bounded")
        checked_requests = [request_object(row, True) for row in requests]
        checked_responses = transport.integer(physical["recovery_responses_sent"], "physical response count", 0, 65535)
        if checked_responses != sum(row["responses_sent"] for row in checked_requests):
            raise ValueError("physical response totals do not agree with actual request observations")
        string(physical["outcome"], "physical outcome", re.compile("|".join(map(re.escape, OUTCOMES))))
        exact(physical["audio"], {"baseline_tone_pass", "baseline_audio_frames", "marker_observed", "left_marker_correlation", "right_marker_correlation", "audio_success"}, "physical audio")
        audio = physical["audio"]
        if not all(type(audio[key]) is bool for key in ("baseline_tone_pass", "marker_observed", "audio_success")) or audio["baseline_tone_pass"] is not True:
            raise ValueError("expected measured retained baseline tone and explicit marker verdicts")
        transport.integer(audio["baseline_audio_frames"], "physical baseline audio frames", 1, 4096)
        left = correlation(audio["left_marker_correlation"], "left physical correlation")
        right = correlation(audio["right_marker_correlation"], "right physical correlation")
        if audio["marker_observed"] or audio["audio_success"] or left >= .95 or right >= .95:
            raise ValueError("these retained physical cases must retain their unresolved strict-marker verdicts")
        expected_success = audio["marker_observed"] and left >= .95 and right >= .95
        if audio["audio_success"] != expected_success:
            raise ValueError("physical audio success must remain marker-gated at >=0.95 on both channels")
        if physical["error"] is not None:
            raise ValueError("only the nine retained error-free meaningful physical cases are accepted")
        checked.append({"case_id": name.group(0), "input": inp, "physical": physical, "_checked_requests": checked_requests})
    if len({case["case_id"] for case in checked}) != len(checked):
        raise ValueError("physical case identifiers must be unique")
    controls = raw["local_only_controls"]
    if not isinstance(controls, list) or len(controls) > 16:
        raise ValueError("local-only parser controls must be bounded")
    required = {"request_8_exact_offsets", "request_12_old_padded", "request_16_optional_timestamp", "request_missing", "response_suffix_preserving", "response_unavailable_or_wrong_sequence"}
    if {control.get("case_id") for control in controls if isinstance(control, dict)} != required:
        raise ValueError("all explicit local recovery boundary cases must be present")
    for case in checked:
        case.pop("_checked_requests")
    return raw, checked


def summarize_requests(rows, gap_start, gap_length):
    """Keep each observed request distinct; never fill in a missing request."""
    if not isinstance(rows, list) or len(rows) > 4096:
        raise ValueError("local request observations must be bounded")
    checked = [request_object(row, False) for row in rows]
    counts = Counter((row["first_sequence"], row["count"]) for row in checked)
    order = [[first, count] for first, count in counts]
    gap_occurrences = []
    for sequence in range(gap_start, gap_start + gap_length):
        occurrences = 0
        for row in checked:
            # This is coverage expressed in received request fields, not
            # inferring a count from the wire length or inventing requests.
            if row["first_sequence"] <= sequence < row["first_sequence"] + row["count"]:
                occurrences += 1
        gap_occurrences.append(occurrences)
    return {
        "request_occurrences": len(checked),
        "request_fields": order,
        "request_response_counts": {
            f"{first}:{count}": {"requests": occurrences, "responses_sent": sum(row["responses_sent"] for row in checked if (row["first_sequence"], row["count"]) == (first, count))}
            for (first, count), occurrences in counts.items()
        },
        "wire_order": [[row["first_sequence"], row["count"]] for row in checked],
        "after_gap_ms": [row["after_gap_ms"] for row in checked],
        "datagram_lengths": sorted({row["datagram_len"] for row in checked}),
        "request_present": bool(checked),
        "recovery_support_or_acceptance_inferred": False,
        "gap_sequences_observed": sum(value > 0 for value in gap_occurrences),
        "gap_coverage_complete": checked != [] and all(value > 0 for value in gap_occurrences),
        "request_occurrences_covering_missing_sequences": gap_occurrences,
        "every_missing_sequence_requested_once": checked != [] and all(value == 1 for value in gap_occurrences),
        "retries_covering_missing_sequences_observed": any(value > 1 for value in gap_occurrences),
        "requests": checked,
    }


def local_audio(summary, raw):
    if raw["measured"] is not None or raw["physical_tone_pass"] is not False or raw["capture_file"] is not None:
        raise ValueError("loopback replay cannot claim physical audio measurement")
    if raw["recovery_audio_verified"] is not False or type(raw["recovery_audio_unqualified"]) is not bool:
        raise ValueError("loopback replay must retain an explicitly unverified recovery-audio result")
    return {
        "baseline_stereo": summary,
        "baseline_measured_not_recovery_marker": True,
        "recovery_marker_observed": False,
        "recovery_marker_measured": False,
        "audio_success": raw["recovery_audio_verified"],
        "sender_reported_audio_verified": raw["recovery_audio_verified"],
        "audio_unqualified": True,
        "sender_reported_audio_unqualified": raw["recovery_audio_unqualified"],
        "raw_pcm_exactness_established": False,
    }


def execute_case(source, strict_probe, work):
    name, inp = source["case_id"], source["input"]
    case_work = work / name
    case_work.mkdir()
    public_key = case_work / "receiver-public.pem"
    child = None
    try:
        child, port = transport.start_receiver(name, public_key)
        if strict_probe is not None:
            transport.run_strict_probe(strict_probe, port, public_key)
        raw = transport.run_sender(name, inp["audio_seconds"], port, public_key, case_work)
        decoded = transport.finish_receiver(child)
        child = None
    finally:
        transport.stop_process(child)
    for key, expected in (("codec", "alac"), ("recovery_gap_start", inp["gap_start"]), ("recovery_gap_length", gap := inp["gap_length"]), ("dropped_audio_frames", gap), ("recovery_response_format", inp["response_format"]), ("recovery_deadline_ms", inp["recovery_deadline_ms"])):
        if raw.get(key) != expected:
            raise ValueError(f"fuzzer input identity disagrees for {name}: {key}")
    if not isinstance(raw.get("error"), (str, type(None))) or transport.sanitized_error(raw["error"]) is not None or raw["stop_stage"] not in {"acknowledged_without_audio_verification", "measured_stereo_tone"}:
        raise ValueError(f"unrecognized actual local driver outcome for {name}")
    if raw["record_status"] != 200 or raw["record_timeout"] is not False or raw["timing_requests"] < 1 or raw["timing_responses"] != raw["timing_requests"]:
        raise ValueError("driver finished without its required actual RECORD/clock result")
    observations = raw.get("recovery_request_observations")
    if not isinstance(observations, list) or len(observations) > 4096:
        raise ValueError("local driver must return bounded request observations")
    if raw.get("recovery_responses_sent") != sum(row.get("responses_sent", -1) for row in observations):
        raise ValueError("local response count does not agree with request observations")
    if len(raw.get("recovery_requests", [])) != len(observations) or len(raw.get("recovery_malformed_request_lengths", [])) > 64:
        raise ValueError("local request totals disagree or malformed lengths are unbounded")
    local_requests = summarize_requests(observations, 16, inp["gap_length"])
    physical_requests = summarize_requests(source["physical"]["requests"], 16, inp["gap_length"])
    physical_audio = source["physical"]["audio"]
    audio = local_audio(decoded, raw)
    return {
        "case_id": name,
        "input": {**inp, "environment": "fresh_loopback_rsa_wrapped_aes_alac", "fuzzer_target": "selected_case_only", "local_public_key_matching_receiver": True, "hardware_contacted": False},
        "expected": {"source_measured": source["physical"], "local_protocol_execution_must_have_actual_results": True},
        "physical": {"requests": physical_requests, "audio": physical_audio, "control": source["physical"]["control"], "outcome": source["physical"]["outcome"]},
        "local": {
            "control": {"record_status": raw["record_status"], "record_timeout": raw["record_timeout"], "stop_stage": raw["stop_stage"], "timing_requests": raw["timing_requests"], "timing_responses": raw["timing_responses"], "malformed_recovery_requests": raw["malformed_recovery_requests"]},
            "recovery_outcome": raw["recovery_outcome"], "audio_frames_sent": raw["audio_frames"],
            "requests": local_requests, "audio": audio,
            "strict_options_preflight_verified": strict_probe is not None,
            "local_error": transport.sanitized_error(raw.get("error")),
        },
        "comparison": {
            "request_fields_exactly_same": local_requests["request_fields"] == physical_requests["request_fields"],
            "wire_order_exactly_same": local_requests["wire_order"] == physical_requests["wire_order"],
            "retry_shape_exactly_same": local_requests["request_occurrences_covering_missing_sequences"] == physical_requests["request_occurrences_covering_missing_sequences"],
            "every_missing_sequence_requested_once_same": local_requests["every_missing_sequence_requested_once"] == physical_requests["every_missing_sequence_requested_once"],
            "response_count_same": raw["recovery_responses_sent"] == source["physical"]["recovery_responses_sent"],
            "request_comparison_scope": "actual first/count request fields and their occurrence order, not assumed retransmission acceptance or packet timing equivalence",
            "audio_comparison": "physical_marker_gate_unresolved_local_baseline_measured_separately",
            "physical_audio_equivalence_established": False,
        },
    }


def check_report(path):
    report = json.loads(transport.bounded_read(path, 4 * 1024 * 1024))
    exact(report, {"schema_version", "kind", "section", "status", "qualified_surrogate", "original_draft", "execution", "qualification_limits", "excluded_material", "cases"}, "recovery replay report")
    if report["schema_version"] != 1 or report["kind"] != "gen1_recovery_replay_comparison" or report["section"] != "recovery-calibration" or report["qualified_surrogate"] is not False or report["execution"].get("physical_receivers_contacted") is not False:
        raise ValueError("not a separate bounded loopback recovery comparison")
    if report["status"] not in {"bounded_local_replay_completed", "local_replay_incomplete"}:
        raise ValueError("unrecognized replay status")
    cases = report["cases"]
    if not isinstance(cases, list) or not 1 <= len(cases) <= 9 or report["execution"].get("case_count") != len(cases):
        raise ValueError("bounded report must contain actual named cases")
    for case in report["cases"]:
        if not isinstance(case, dict):
            raise ValueError("each recovery case must be an object")
        for table in ("physical", "local", "input", "comparison"):
            if not isinstance(case.get(table), dict):
                raise ValueError("recovery case must have bounded input/evidence tables")
        parsed = load_case_for_report(case.get("case_id"))
        if parsed is None:
            raise ValueError("report case is not in the bounded physical input allow-list")
        input_keys = ("audio_seconds", "codec", "gap_start", "gap_length", "dropped_audio_frames", "response_format", "recovery_deadline_ms")
        if {key: case["input"].get(key) for key in input_keys} != parsed["input"]:
            raise ValueError("report changed a case's bounded local replay input")
        if case["expected"] != {"source_measured": parsed["physical"], "local_protocol_execution_must_have_actual_results": True}:
            raise ValueError("embedded physical case differs from the separately retained input")
        source = case["physical"]
        if set(source) != {"control", "requests", "outcome", "audio"} or source["control"] != parsed["physical"]["control"] or source["outcome"] != parsed["physical"]["outcome"]:
            raise ValueError("physical control/response outcome is not the retained measurement")
        expected_summary = summarize_requests(parsed["physical"]["requests"], 16, parsed["input"]["gap_length"])
        if source["requests"] != expected_summary:
            raise ValueError("physical request summary or timing was not retained exactly")
        physical_audio = parsed["physical"]["audio"]
        if physical_audio["baseline_tone_pass"] is not True or physical_audio["audio_success"] is not False or physical_audio["marker_observed"] is not False or max(physical_audio["left_marker_correlation"], physical_audio["right_marker_correlation"]) >= .95:
            raise ValueError("physical baseline and marker failure must stay distinct and strict")
        actual = case["local"]
        if not isinstance(actual, dict) or not isinstance(actual.get("requests"), dict) or not isinstance(actual.get("audio"), dict):
            raise ValueError("missing actual local results")
        local_requests = summarize_requests(actual["requests"]["requests"], 16, parsed["input"]["gap_length"])
        if actual["requests"] != local_requests:
            raise ValueError("local request summary changed the actual driver observations")
        audio = actual["audio"]
        if audio["audio_success"] is not False or audio["recovery_marker_measured"] is not False or audio["audio_unqualified"] is not True or audio["raw_pcm_exactness_established"] is not False:
            raise ValueError("local marker result must not be promoted without physical measurement")
        if case["comparison"]["physical_audio_equivalence_established"] is not False:
            raise ValueError("physical audio cannot be qualified by this local replay")
        control = actual["control"]
        if control["record_status"] != 200 or control["record_timeout"] is not False or type(control["timing_requests"]) is not int or control["timing_requests"] < 1 or control["timing_responses"] != control["timing_requests"] or control["malformed_recovery_requests"] != 0:
            raise ValueError("local protocol results must retain actual RECORD and answered clocks")
        if type(actual["strict_options_preflight_verified"]) is not bool or actual["strict_options_preflight_verified"] != report["execution"].get("strict_options_preflight_selected"):
            raise ValueError("strict verification claim does not agree with execution")
    return report


def load_case_for_report(case_id):
    if not isinstance(case_id, str):
        raise ValueError("report case identity must be an allow-listed string")
    _, canonical_cases = load_input(DEFAULT_INPUT)
    return next((row for row in canonical_cases if row["case_id"] == case_id), None)


def parser(args):
    result = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    result.add_argument("--input", type=Path, default=DEFAULT_INPUT, help="sanitized bounded physical comparison (not an arbitrary results file)")
    result.add_argument("--output", type=Path, help="new atomic sanitized report; an existing destination is refused")
    result.add_argument("--case", action="append", choices=sorted(f"recovery_gap_{gap}_{form}" for gap in (1, 4, 16) for form in FORMATS))
    result.add_argument("--private-scratch", type=Path, help="existing absolute parent directory outside the repository; fresh public keys/reports stay there temporarily")
    result.add_argument("--strict-apple-response", action=argparse.BooleanOptionalAction, default=True)
    result.add_argument("--self-test", action="store_true", help="offline shape/schema and negative-path tests only")
    result.add_argument("--check-report", type=Path, help="validate an existing sanitized replay report; does not execute any connection")
    return result.parse_args(args)


def main(argv=None):
    args = parser(argv)
    if args.self_test:
        load_input()
        with tempfile.TemporaryDirectory(prefix="raop-recovery-self-test-") as work:
            run_self_tests(Path(work))
        print("recovery replay: preserve exact physical requests/retries, separate marker-qualified audio, reject missing/12/suffix and bound optional16")
        return 0
    if args.check_report:
        report = check_report(args.check_report)
        print(json.dumps({"status": "valid_recovery_comparison", "cases": len(report["cases"]), "qualified_surrogate": False}, separators=(",", ":")))
        return 0
    if args.output is None:
        parser(["--help"])
        raise ValueError("--output is required for real loopback replay")
    scratch = args.private_scratch.resolve() if args.private_scratch else None
    if scratch is not None and (not scratch.is_absolute() or not scratch.is_dir() or scratch.is_relative_to(PROJECT)):
        raise ValueError("private scratch must be an existing absolute directory outside the repository")
    raw, cases = load_input(args.input)
    for relative, expected in PARENT_SHA256.items():
        if hashlib.sha256(transport.bounded_read(PROJECT / relative, 256 * 1024)).hexdigest() != expected:
            raise ValueError("required parent recovery files are not the exact supplied versions")
    probe = transport.build_tools() if args.strict_apple_response else None
    selected = set(args.case) if args.case else {case["case_id"] for case in cases}
    ordered = [case for case in cases if case["case_id"] in selected]
    if len(ordered) != len(selected):
        raise ValueError("selected cases must exist in the supplied bounded input")
    with tempfile.TemporaryDirectory(prefix="raop-recovery-replay-", dir=scratch) as temporary:
        work = Path(temporary)
        results = []
        for case in ordered:
            print(json.dumps({"case_id": case["case_id"], "seconds": 3, "mode": "fresh_loopback"}, separators=(",", ":")))
            results.append(execute_case(case, probe if args.strict_apple_response else None, work))
    report = {"schema_version": 1, "kind": "gen1_recovery_replay_comparison", "section": "recovery-calibration", "status": "bounded_local_replay_completed" if len(results) == len(cases) else "local_replay_incomplete", "qualified_surrogate": False, "original_draft": {"unchanged": True, "sha256": hashlib.sha256(transport.bounded_read(ORIGINAL_DRAFT, 256 * 1024)).hexdigest(), "duplicate_duration_observations_preserved": True}, "execution": {"mode": "fresh_loopback_actual_rtsp_rtp_udp_rsap_receiver_and_fuzzer", "physical_receivers_contacted": False, "input_sha256": hashlib.sha256(transport.bounded_read(args.input, MAX_INPUT_BYTES)).hexdigest(), "case_count": len(results), "strict_options_preflight_selected": args.strict_apple_response, "bounded_child_lifetimes": True, "fresh_public_keys_not_retained": True}, "qualification_limits": LIMITS, "excluded_material": EXCLUDED, "cases": results}
    # Validate exact nested observation invariants before publishing atomically.
    check_report_structure(report, raw)
    transport.atomic_write_new(args.output, json.dumps(report, indent=2, sort_keys=True) + "\n")
    print(json.dumps({"section": "recovery-calibration", "status": report["status"], "output": str(args.output), "cases": len(results), "request_differences": sum(not row["comparison"]["request_fields_exactly_same"] for row in results), "local_audio_successes": sum(row["local"]["audio"]["audio_success"] for row in results), "physical_audio_successes": sum(row["physical"]["audio"]["audio_success"] for row in results), "qualified_surrogate": False}, separators=(",", ":")))
    return 0


def check_report_structure(report, raw):
    """Sanity check atomic results before report write, without extra socket traffic."""
    if hashlib.sha256(transport.bounded_read(ORIGINAL_DRAFT, 256 * 1024)).hexdigest() != "996532c6fa9cf753ad92ebe0693bb3caea338eed26612c8a79001ef431fdb885":
        raise ValueError("original differential was modified; preserve it as a separate input")
    if len(report["cases"]) < 1 or report["qualified_surrogate"] is not False or raw["qualified_surrogate"] is not False:
        raise ValueError("bounded recovery report is empty or improperly qualified")


def run_self_tests(work):
    # Exact first/count offsets with no inference from datagram size.
    canonical = parse_control_request(bytes.fromhex("80d5000100100004"))
    assert canonical["first_sequence"] == 16 and canonical["count"] == 4 and canonical["datagram_len"] == 8
    assert parse_control_request(bytes.fromhex("80d5000100100000"))["count"] == 0
    old = parse_control_request(bytes.fromhex("80d500020000000000330001"))
    assert old is None and len(old or b"") == 0
    optional = parse_control_request(bytes.fromhex("80d50004123300070000000000000001"), True)
    assert optional["first_sequence"] == 0x1233 and optional["count"] == 7 and optional["datagram_len"] == 16
    assert parse_control_request(bytes.fromhex("80d50001123300070000000000000001")) is None
    assert parse_control_request(bytes.fromhex("80d50001123300070000000000000001"), True) is None
    # No request: no response, support, or positive retry coverage can be invented.
    empty = summarize_requests([], 16, 4)
    assert empty["request_occurrences"] == 0 and not empty["gap_coverage_complete"] and not empty["recovery_support_or_acceptance_inferred"]
    one = parse_control_request(bytes.fromhex("80d5000100100004"))
    obscured = summarize_requests([one], 16, 4)
    assert obscured["request_occurrences"] == 1 and obscured["gap_coverage_complete"]
    assert obscured["request_occurrences_covering_missing_sequences"][:4] == [1, 1, 1, 1]
    assert not obscured["retries_covering_missing_sequences_observed"]
    rejected = summarize_requests([one], 32, 4)
    assert not rejected["gap_coverage_complete"] and rejected["gap_sequences_observed"] == 0
    # Negative suffix, unavailable and wrong-sequence responses are distinct from protocol requests.
    original = bytes.fromhex("80e000330000013400000001") + b"\x42" * 64
    full = bytes.fromhex("80d60033") + original
    suffix = full[:4] + full[8:]
    assert len(full) == len(original) + 4 and full[:4] == bytes.fromhex("80d60033")
    assert suffix != full and not full.startswith(suffix)
    # Offline structural checks complement the real UDP response tests. None
    # of these synthetic packets is sent or promoted into a replay result.
    def response_status(data, sequence):
        if not isinstance(data, bytes) or len(data) < 16:
            return "missing_or_short_response"
        if data[0] >> 6 != 2 or data[1] != 0xd6 or data[2:4] != sequence.to_bytes(2, "big"):
            return "invalid_header_or_sequence"
        original = data[4:]
        if original[0] >> 6 != 2 or original[1] & 0x7f != 0x60 or original[2:4] != data[2:4]:
            return "missing_original_prefix_or_offset_repeat"
        return "structural_full_original_only"

    assert response_status(full, 51) == "structural_full_original_only"
    assert response_status(suffix, 51) == "missing_original_prefix_or_offset_repeat"
    assert response_status(None, 51) == "missing_or_short_response"
    assert response_status(bytes.fromhex("80d60034") + original, 51) == "invalid_header_or_sequence"
    # Physical audio uses the retained strict gate, not local decode power.
    retained, case_rows = load_input()
    assert len(case_rows) == 9
    for row in case_rows:
        assert row["input"]["audio_seconds"] == 3
        physical = row["physical"]
        left = physical["audio"]["left_marker_correlation"]
        right = physical["audio"]["right_marker_correlation"]
        assert not physical["audio"]["audio_success"] and not physical["audio"]["marker_observed"] and max(left, right) < .95
        requests = physical["requests"]
        if row["case_id"].endswith("full_original"):
            assert requests and all(item["responses_sent"] == item["count"] for item in requests)
            assert not summarize_requests(requests, 16, row["input"]["gap_length"])["retries_covering_missing_sequences_observed"]
        if row["case_id"] == "recovery_gap_4_observe":
            assert len(requests) == 20 and {item["count"] for item in requests} == {1}
        if row["case_id"] == "recovery_gap_16_observe":
            # Actual timed report: missing final retry for sequence 31 is preserved.
            assert len(requests) == 79 and requests[-1]["first_sequence"] == 30
            assert summarize_requests(requests, 16, 16)["request_occurrences_covering_missing_sequences"][-1] == 4
        if row["case_id"] == "recovery_gap_16_full_original":
            assert [row["wire_order"] for row in [summarize_requests(requests, 16, 16)]][0][12:15] == [[30, 1], [28, 1], [29, 1]]
        if row["case_id"] == "recovery_gap_16_suffix_original":
            # Stronger suffix correlations than observe-only still fail the >=0.95 gate.
            assert len(requests) == 16 and not summarize_requests(requests, 16, 16)["retries_covering_missing_sequences_observed"]
    local_controls = next(item for item in retained["local_only_controls"] if item["case_id"] == "request_16_optional_timestamp")
    assert local_controls["datagram_length"] == 16 and local_controls["physical_observed"] is False
    assert local_controls["first_offset"] == 4 and local_controls["count_offset"] == 6 and local_controls["accepted"] is True
    tampered = json.loads(transport.bounded_read(DEFAULT_INPUT, MAX_INPUT_BYTES))
    tampered["cases"][0]["physical"]["recovery_responses_sent"] = 1
    try:
        load_input(raw_document=tampered)
    except ValueError:
        pass
    else:
        raise AssertionError("response count must agree with every retained request observation")
    tampered = json.loads(transport.bounded_read(DEFAULT_INPUT, MAX_INPUT_BYTES))
    tampered["cases"].append(dict(tampered["cases"][0]))
    try:
        load_input(raw_document=tampered)
    except ValueError:
        pass
    else:
        raise AssertionError("missing case or duplicate identities must be rejected")
    tampered = json.loads(transport.bounded_read(DEFAULT_INPUT, MAX_INPUT_BYTES))
    audio = tampered["cases"][0]["physical"]["audio"]
    audio.update(marker_observed=True, audio_success=True, left_marker_correlation=.95, right_marker_correlation=.95)
    try:
        load_input(raw_document=tampered)
    except ValueError:
        pass
    else:
        raise AssertionError("physical marker gate or retained mismatch must not be normalized")
    # Safe output creation: private material never enters a checked-in report.
    private = work / "private"
    os.environ["RAOP_REPLAY_PRIVATE_ROOT"] = str(private)
    output = work / "nested" / "report.json"
    transport.atomic_write_new(output, '{"section":"recovery-calibration","qualified_surrogate":false}\n')
    assert output.exists() and not (private / "receiver-public.pem").exists()
    try:
        transport.atomic_write_new(output, "{}")
    except FileExistsError:
        pass
    else:
        raise AssertionError("atomic replay output overwrote an existing report")
    for relative, digest in PARENT_SHA256.items():
        assert hashlib.sha256(transport.bounded_read(PROJECT / relative, 256 * 1024)).hexdigest() == digest
    assert not (output.parent / "receiver-public.pem").exists()


if __name__ == "__main__":
    import subprocess

    try:
        sys.exit(main())
    except (ValueError, RuntimeError, OSError, subprocess.SubprocessError) as error:
        type_name = type(error).__name__
        message = str(error)
        # Reject ordinary validation errors early; never include arbitrary process output,
        # credentials, private scratch names, or record bodies in a repo-visible report.
        print(f"Error ({type_name}): {message}", file=sys.stderr)
        raise SystemExit(2) from None
