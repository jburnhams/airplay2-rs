#!/usr/bin/env python3
"""Validate channel tone observations, duration, and continuity in raw PCM.

This is an audio observation check, not a firmware or surrogate qualification.
No network connections, amplification changes, or device configuration occurs.
Input files must be existing caller-authorized raw 44.1 kHz signed-16 stereo
captures. Nothing records or transmits audio on its own.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import struct
from pathlib import Path

RATE = 44_100


def tones(frames: int):
    for index in range(frames):
        left = int(3000 * math.sin(index * 440 * math.tau / RATE))
        right = int(3000 * math.sin(index * 880 * math.tau / RATE))
        yield left, right


def pcm_bytes(frames):
    return b"".join(struct.pack("<hh", left, right) for left, right in frames)


def frequency_power(samples, frequency):
    coefficient = 2 * math.cos(math.tau * frequency / RATE)
    previous = previous_previous = 0.0
    count = 0
    for sample in samples:
        count += 1
        value = float(sample) + coefficient * previous - previous_previous
        previous_previous = previous
        previous = value
    if count == 0:
        return 0.0
    return max(0.0, previous**2 + previous_previous**2
               - coefficient * previous * previous_previous) / count**2


def measure(raw: bytes, window_ms=200, expected_frames=None):
    assert len(raw) >= 4 and len(raw) % 4 == 0, "missing or non-stereo PCM input"
    if expected_frames is not None:
        assert len(raw) == expected_frames * 4, (
            f"incomplete capture: {len(raw)} bytes, expected {expected_frames * 4}")
    assert window_ms > 0 and window_ms <= 1000
    frame_count = len(raw) // 4
    window_frames = RATE * window_ms // 1000
    frames = [struct.unpack_from("<hh", raw, offset * 4) for offset in range(frame_count)]
    positive = longest = current = 0
    windows = 0
    for offset in range(0, frame_count, window_frames):
        segment = frames[offset:offset + window_frames]
        if len(segment) != window_frames:
            raise ValueError("capture ends with a partial measurement window")
        windows += 1
        powers = [
            [frequency_power((frame[channel] for frame in segment), frequency)
             for frequency in (440, 880, 50)]
            for channel in (0, 1)
        ]
        accepted = (
            powers[0][0] > 5 * powers[0][1]
            and powers[0][0] > 20 * powers[0][2]
            and powers[1][1] > 5 * powers[1][0]
            and powers[1][1] > 20 * powers[1][2]
        )
        positive += accepted
        current = current + 1 if accepted else 0
        longest = max(longest, current)
    return {
        "captured_bytes": len(raw),
        "captured_frames": frame_count,
        "captured_seconds": frame_count / RATE,
        "window_ms": window_ms,
        "positive_windows": positive,
        "longest_contiguous_windows": longest,
        "total_windows": windows,
        "captured_sha256": hashlib.sha256(raw).hexdigest(),
    }


def cli():
    parser = argparse.ArgumentParser()
    parser.add_argument("capture", type=Path)
    parser.add_argument("--expected-frames", type=int)
    parser.add_argument("--window-ms", type=int, default=200)
    args = parser.parse_args()
    row = measure(args.capture.read_bytes(), args.window_ms, args.expected_frames)
    row.update({
        "expected_channels": "440 Hz left / 880 Hz right",
        "minimum_positive_windows": 2,
        "minimum_longest_contiguous_windows": 4,
        "raw_audio_embedded": False,
        "full_fidelity_audio_qualified": False,
        "device_surrogate_qualified": False,
    })
    if row["positive_windows"] < 2 or row["longest_contiguous_windows"] < 4:
        raise SystemExit("no sustained intended stereo measurement")
    print(json.dumps(row, indent=2))


def self_test():
    good = pcm_bytes(tones(RATE * 3 // 5))
    result = measure(good, expected_frames=RATE * 3 // 5)
    assert result["positive_windows"] >= 2
    assert result["captured_seconds"] == 0.6
    swapped = pcm_bytes((right, left) for left, right in tones(RATE * 3 // 5))
    assert measure(swapped)["positive_windows"] == 0
    for invalid in (b"", b"\0\0"):
        try:
            measure(invalid)
        except AssertionError:
            pass
        else:
            raise AssertionError("non-audio input should not pass")
    try:
        measure(good[:-4], expected_frames=RATE * 3 // 5)
    except AssertionError:
        pass
    else:
        raise AssertionError("truncated input should not pass")
    print("audio geometry, stereo, empty-input, and truncation checks passed")


if __name__ == "__main__":
    import sys
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    else:
        cli()
