#!/usr/bin/env python3
"""Normalize a redacted RTSP observation without inventing audio evidence."""
import argparse
import hashlib
import json
import re
from pathlib import Path

METHODS = {"OPTIONS", "ANNOUNCE", "SETUP", "RECORD", "FLUSH", "TEARDOWN", "PAUSE"}


def parse_capture(path):
    messages = json.loads(path.read_text())
    assert isinstance(messages, list) and len(messages) < 512
    requests = []
    responses = []
    software = None
    format_parameters = None
    encrypted = False
    ports = {}
    for item in messages:
        raw = item["rtsp"]
        for line in raw.splitlines():
            if re.search(r"a=(?:rsaaeskey|aesiv):", line, re.I):
                assert "<redacted>" in line, "unredacted symmetric key material"
                encrypted = True
        first = raw.splitlines()[0]
        match = re.match(r"^([A-Z]+) ", first)
        if match and match[1] in METHODS:
            sequence = int(re.search(r"(?im)^CSeq:\s*(\d+)", raw)[1])
            requests.append((match[1], sequence, int(item["relative_time_ms"])))
        match = re.match(r"^RTSP/1.0 (\d+)", first)
        if match:
            sequence = int(re.search(r"(?im)^CSeq:\s*(\d+)", raw)[1])
            responses.append((sequence, int(match[1]), int(item["relative_time_ms"])))
            if "Transport:" in raw:
                transport = next(line for line in raw.splitlines() if line.startswith("Transport:"))
                ports = {}
                for name in ("server_port", "control_port", "timing_port"):
                    value = re.search(name + r"=(\d+)", transport)
                    if value:
                        ports[name] = int(value[1])
                        assert 0 < ports[name] < 65536

        agent = re.search(r"(?im)^User-Agent:\s*(owntone/[^\s\r\n]+)", raw)
        if agent:
            software = agent[1]
        fmtp = re.search(r"(?m)^a=fmtp:\d+ ([0-9 ]+)", raw)
        if fmtp:
            format_parameters = [int(x) for x in fmtp[1].split()]
    assert software and requests and responses and encrypted
    assert any(method == "ANNOUNCE" for method, _, _ in requests)
    assert format_parameters and format_parameters[0] == 352
    return software, requests, responses, format_parameters, ports


def summarize(capture, output):
    software, requests, responses, fmtp, ports = parse_capture(capture)
    stages = {}
    for method, sequence, sent_ms in requests:
        for reply_seq, status, received_ms in responses:
            if reply_seq == sequence:
                repeated_sequence = sum(1 for _, request_seq, _ in requests if request_seq == sequence) > 1
                response_ms = received_ms - sent_ms
                stages.setdefault(method, []).append({
                    "cseq": sequence,
                    "status": status,
                    "response_ms": response_ms if 0 <= response_ms and not repeated_sequence else None,
                })
                break
    for method in ("ANNOUNCE", "SETUP", "RECORD"):
        assert method in stages, f"missing observed {method} response"
    record = stages["RECORD"][0]
    profile = {
        "qualification": "partial",
        "kind": "independent-raop-rtsp-observation",
        "sender": software,
        "sender_reference": "https://github.com/owntone/owntone",
        "fidelity": "only_sanitized_status_and_media_shape_not_a_surrogate_profile",
        "codec": "ALAC",
        "encryption": "rsa_aes_session_material_redacted",
        "sdp_alac_fmtp": fmtp,
        "server_ports": [ports[p] for p in ("server_port", "control_port", "timing_port")],
        "captured_rtsp": stages,
        "audio_verified": False,
        "absence_of_audio_claimed": "not inferred from this script; a separate physical measurement is required",
        "current_failure": {
            "record_status": record["status"],
            "record_response_ms": record["response_ms"],
            "teardown_status": stages.get("TEARDOWN", [{}])[0].get("status"),
        },
        "retained_sdp_connection_address": False,
        "latency_pairing_limit": "reused CSeq values lack connection identity; their latencies are omitted",
        "capture_sha256": hashlib.sha256(capture.read_bytes()).hexdigest(),
    }
    assert 0 <= record["response_ms"] <= 180000
    text = json.dumps(profile, indent=2)
    assert not re.search(r"\b(?:\d{1,3}\.){3}\d{1,3}\b", text)
    assert not re.search(r'"(?:rsaaeskey|aesiv|client-instance|dacp-id)"', text, re.I)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(text + "\n")
    print("Normalized partial independent observation:", output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    summarize(args.capture, args.output)


if __name__ == "__main__":
    main()
