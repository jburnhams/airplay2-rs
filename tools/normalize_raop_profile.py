#!/usr/bin/env python3
"""Normalize an explicit RAOP hardware case report into a semantic fixture.

This tool never probes a device. It accepts only the fuzz driver's summarized
JSON reports (not arbitrary packet dumps), preserves observations including
failure outcomes, and leaves audio replay and full hardware qualification out.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
from pathlib import Path

PROFILE_NAME = "airport-express-gen1-airtunes-105.1"
SCENARIO_NAMES = frozenset({
    "baseline_alac", "baseline_pcm", "pcm_little_endian", "receiver_uri",
    "receiver_uri_with_port", "receiver_uri_stream", "early_session_one",
    "transport_without_interleaved", "no_sync_before_record",
    "sync_and_timing_before_record", "sync_without_extension",
    "zero_start_latency", "quarter_second_start_latency",
    "recovery_full_original", "recovery_suffix_original", "duplicate_frame",
    "reordered_frame", "missing_setup_cseq", "malformed_rsa_key",
    "incorrect_ssrc", "oversized_compressed_payload",
})
STOP_STAGES = frozenset({
    "connection", "negotiation", "device_recovery_timeout", "options",
    "announce", "setup", "media_connect", "safe_volume", "record",
    "record_acknowledged_without_audio_measurement",
    "record_timeout_without_audio", "record_timeout_with_audio_measurement",
    "acknowledged_with_audio_measurement", "measured_stereo_tone",
    "auth_setup", "flush_before_record", "pre_record_timing_gate_failed",
    "preliminary_options_health", "overall_case_deadline",
    "unack_record_diagnostic_not_qualified",
    "acknowledged_without_audio_verification", "pause", "flush", "resume",
})
METRICS = frozenset({
    "left_440", "left_880", "right_440", "right_880", "left_50", "right_50",
    "left_peak", "right_peak", "left_rms", "right_rms",
})
METHODS = frozenset({"options", "auth_setup", "announce", "setup", "safe_volume", "pause", "flush", "record"})

def integer(value, label: str, *, signed: bool = False) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{label} must be an integer")
    if not signed and value < 0:
        raise ValueError(f"{label} must be nonnegative")
    return value


def bounded(value, limit: int, label: str) -> int:
    value = integer(value, label)
    if value > limit:
        raise ValueError(f"{label} exceeds the protocol-safe bound {limit}")
    return value


def finite(value, label: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
        raise ValueError(f"{label} must be a finite number")
    result = round(value) if isinstance(value, int) else float(value)
    if result < 0:
        raise ValueError(f"{label} must be nonnegative")
    return result


def option_number(value, label: str, *, port: bool = False) -> int | None:
    if value is None:
        return None
    result = bounded(value, 65535 if port else 65535, label)
    if port and result == 0:
        raise ValueError(f"{label} cannot be protocol port 0")
    return result


def transport(value):
    if value is None:
        return None
    if not isinstance(value, list) or len(value) != 3:
        raise ValueError("transport must be null or a three-port tuple")
    return [option_number(item, "transport port", port=True) for item in value]


def negotiation(value):
    if not isinstance(value, list):
        raise ValueError("negotiation must be an array")
    result = []
    for entry in value:
        if not isinstance(entry, list) or len(entry) != 2 or entry[0] not in METHODS:
            raise ValueError("unrecognized negotiation method or tuple shape")
        result.append([entry[0], option_number(entry[1], "RTSP status")])
    return result


def error_kind(value) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError("error must be a string or null")
    # Detailed error messages may contain hostnames, SDP, session material, or
    # request bodies. Retain only a declared failure class, never those strings.
    lowered = value.lower()
    if "timeout" in lowered:
        return "reported_timeout"
    if "connection" in lowered or "socket" in lowered:
        return "reported_transport_failure"
    if "rsa" in lowered or "aes" in lowered or "key" in lowered:
        return "reported_key_failure"
    if "rtsp" in lowered or "codec" in lowered or "parse" in lowered:
        return "reported_protocol_failure"
    return "reported_unclassified_failure"


def metric_values(value):
    if value is None:
        return None
    if isinstance(value, dict):
        # recovery_marker is null or a nested correlation record, not a scalar
        # metric; it is left out of the semantic profile.
        value = {key: item for key, item in value.items() if key != "recovery_marker"}
    if not isinstance(value, dict) or set(value) - METRICS:
        raise ValueError("unrecognized or sensitive audio metric fields")
    unknown = set(METRICS) & set(value)
    if not unknown:
        raise ValueError("audio metric record cannot be empty")
    return {key: finite(item, f"audio metric {key}") for key, item in value.items()}


def scenario(record: dict, index: int) -> dict:
    if not isinstance(record, dict):
        raise ValueError(f"scenario {index} is not an object")
    name = record.get("name")
    if name not in SCENARIO_NAMES:
        raise ValueError(f"scenario {index} is missing a declared harness case name")
    if record.get("codec") not in ("alac", "pcm"):
        raise ValueError(f"{name}: unsupported codec profile")
    if record.get("stop_stage") not in STOP_STAGES:
        raise ValueError(f"{name}: unknown protocol stop stage")
    if record.get("physical_tone_pass") not in (True, False, None):
        raise ValueError(f"{name}: tone verdict must be a boolean or null")
    for field in ("timing_requests", "timing_responses", "audio_frames"):
        bounded(record.get(field), 100_000, f"{name}:{field}")
    duplicates = option_number(
        record.get("duplicate_frames_sent"),
        f"{name}: duplicate frames",
    )
    if record.get("reordered_frames_sent") not in (True, False, None):
        raise ValueError(f"{name}: reordered frame flag must be boolean/null")
    recovery = record.get("recovery_requests", [])
    if not isinstance(recovery, list):
        raise ValueError(f"{name}: recovery request list shape is invalid")
    for value in recovery:
        if not isinstance(value, list) or len(value) != 2:
            raise ValueError(f"{name}: recovery request range shape is invalid")
        bounded(value[0], 65535, f"{name}: recovery sequence")
        bounded(value[1], 65535, f"{name}: recovery count")
    result = {
        "case": name,
        "codec": record["codec"],
        "stop_stage": record["stop_stage"],
        "negotiation": negotiation(record.get("negotiation", [])),
        "record_status": option_number(record.get("record_status"), "RECORD status"),
        "record_timeout": record.get("record_timeout"),
        "transport": transport(record.get("transport")),
        "audio_frames": record["audio_frames"],
        "tone_observation": {
            "pass": record["physical_tone_pass"],
            "metrics": metric_values(record.get("measured")),
        },
        "timing_requests": record["timing_requests"],
        "timing_responses": record["timing_responses"],
        "recovery_requests": recovery,
        "recovery_responses_sent": option_number(
            record.get("recovery_responses_sent"),
            f"{name}: recovery responses sent",
        ),
        "duplicate_frames_sent": duplicates,
        "reordered_frames_sent": record.get("reordered_frames_sent"),
        "latency_independent_evidence": {
            "total_elapsed_ms": bounded(record.get("elapsed_ms"), 86_400_000, f"{name}: elapsed"),
            "readiness_wait_ms": option_number(record.get("recovery_wait_ms"), "readiness wait"),
        },
        "error_class": error_kind(record.get("error")),
    }
    if result["record_timeout"] not in (True, False, None):
        raise ValueError(f"{name}: record timeout flag must be boolean/null")
    if result["record_timeout"] and result["record_status"] is not None:
        # Never infer an acknowledgement from continued media attempts.
        raise ValueError(f"{name}: record status and a record timeout cannot both apply")
    return result


def normalize(raw, source_digest: str, report_date: str) -> dict:
    if not isinstance(raw, list) or not raw:
        raise ValueError("a named device case result array is required")
    return {
        "schema": "raop-semantic-profile-v1",
        "profile": PROFILE_NAME,
        "provenance": {
            "kind": "physical-device-observation-summary",
            "model": "AirPort4,107",
            "firmware": "78100.3",
            "server": "AirTunes/105.1",
            "source_report_sha256": source_digest,
            "source_commit": "uncommitted gen1 development worktree",
            "reference_date": report_date,
        },
        "qualification": "partial",
        "declared_limits": {
            "real_audio_bytes": "omitted",
            "network_addresses_and_client_identifiers": "omitted",
            "session_keys_and_authentication_material": "omitted",
            "record_acknowledgement": "timeout and optional status preserved separately; no inferred 200",
            "audio_observation": "measured summary, not an independently replayable audio oracle",
            "protocol_mapping": "case names select the checked-in fuzz-driver factories; no guessed SDP/RTP mutations",
        },
        "requires_hardware_for_media_verification": True,
        "scenarios": [scenario(item, index) for index, item in enumerate(raw)],
        "missing_evidence": [
            "independent physical reference and current passing iPhone RTSP/media comparison",
            "physical retransmission loss/reorder/duplicate behavior and response format",
            "physical pause/flush/resume/reconnect and sustained-clock behavior",
            "complete supported negative-input behavior and deterministic profile replay",
            "full-fidelity audio qualification: clipping and ambient channel measurements are not sufficient",
        ],
    }


def test() -> None:
    raw = [{
        "name": "baseline_pcm", "codec": "pcm",
        "stop_stage": "record_timeout_with_audio_measurement",
        "negotiation": [["options", 200], ["announce", 200], ["setup", 200]],
        "record_status": None, "record_timeout": True, "transport": [6000, 6001, 6002],
        "audio_frames": 4, "capture_file": "private/secret.wav", "measured": {"left_440": 0.2},
        "physical_tone_pass": False, "timing_requests": 0, "timing_responses": 0,
        "recovery_requests": [[51, 2]], "recovery_responses_sent": 0,
        "duplicate_frames_sent": 0, "reordered_frames_sent": False,
        "error": "Time out at host", "elapsed_ms": 42, "recovery_wait_ms": 1,
    }]
    fixture = normalize(raw, "0" * 64, "2026-12-20")
    null_recovery = [
        dict(
            raw[0],
            recovery_requests=[],
            recovery_responses_sent=None,
            duplicate_frames_sent=None,
        )
    ]
    assert normalize(null_recovery, "0" * 64, "2026-12-20")["scenarios"][0][
        "recovery_responses_sent"
    ] is None
    assert fixture["qualification"] == "partial"
    assert fixture["scenarios"][0]["record_status"] is None
    assert fixture["requires_hardware_for_media_verification"] is True
    assert fixture["scenarios"][0]["negotiation"][0][1] == 200
    assert "secret" not in json.dumps(fixture)
    for mutation, expected in (
        ({"record_status": 200}, "record status and a record timeout"),
        ({"transport": [6000, 6001, 0]}, "port 0"),
        ({"codec": "aac"}, "unsupported codec"),
        ({"timing_requests": -1}, "nonnegative"),
        ({"name": "unknown"}, "declared harness"),
        ({"stop_stage": "unknown"}, "stop stage"),
        ({"measured": {"left_440": float("nan")}}, "finite"),
        ({"measured": {"credential": "x"}}, "sensitive"),
    ):
        invalid = [dict(raw[0], **mutation)]
        try:
            normalize(invalid, "0" * 64, "2026-12-20")
        except ValueError as error:
            assert expected in str(error), (expected, error)
        else:
            raise AssertionError(f"unexpectedly accepted invalid {mutation}")
    print("Sanitization, bound, typed-field, and privacy self-tests passed")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, help="explicit raop_fuzz result JSON")
    parser.add_argument("--output", type=Path, help="semantic profile destination")
    parser.add_argument("--date", default="2026-12-20", help="physical observation date (YYYY-MM-DD)")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        test()
        return
    if not args.input or not args.output:
        parser.error("--input and --output are required; no device is probed implicitly")
    raw_bytes = args.input.read_bytes()
    try:
        report = json.loads(raw_bytes)
        profile = normalize(report, hashlib.sha256(raw_bytes).hexdigest(), args.date)
    except (json.JSONDecodeError, ValueError, KeyError, TypeError) as error:
        parser.exit(status=1, message=f"input does not satisfy the RAOP semantic schema: {type(error).__name__}\n")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(profile, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"Wrote {args.output}: {len(profile['scenarios'])} sanitized scenarios; qualification=partial")


if __name__ == "__main__":
    main()
