#!/usr/bin/env python3
"""Cut the site's audio examples out of line-in captures and measure them.

Each argument is `codec=path`, where the path is a raw capture (44.1 kHz,
signed 16-bit little-endian, stereo) recorded from the line out of an AirPort
Express gen 1 while the sender played 440 Hz on the left and 880 Hz on the
right:

    python3 site/scripts/make_captures.py alac=alac.raw pcm=pcm.raw

For each capture it:

1. applies the same 200 ms window test as `tools/verify_raop_audio.py`
   (the intended tone dominates the other tone 5 to 1 and 50 Hz hum 20 to 1,
   in both channels) to the whole capture, less any partial last window;
2. takes the longest run of passing windows and cuts 5.0 s starting 0.4 s
   into it;
3. writes the cut, samples unchanged, to `site/public/captures/gen1-<codec>.wav`;
4. measures the cut and adds it to `site/src/content/captures.json`.

The spectrum is a single-frequency discrete Fourier transform (what the
Goertzel algorithm computes) of the whole Hann-windowed cut, at 240
log-spaced frequencies from 40 Hz to 8000 Hz, in dB relative to the
channel's strongest frequency. Needs numpy.
"""
from __future__ import annotations

import json
import sys
import wave
from pathlib import Path

import numpy as np

RATE = 44_100
WINDOW = RATE // 5  # 200 ms
CUT_SECONDS = 5.0
LEAD_IN_SECONDS = 0.4
POINTS = 240
LOW_HZ, HIGH_HZ = 40.0, 8000.0
FLOOR_DB = -140.0
SITE = Path(__file__).resolve().parent.parent
DEVICE = "AirPort Express gen 1 (AirPort4,107, AirTunes/105.1)"
RECORDED = "2026-12-21"
METHOD = (
    "Single-frequency DFT (Goertzel) of the whole cut with a Hann window, at "
    f"{POINTS} log-spaced frequencies from {LOW_HZ:g} Hz to {HIGH_HZ:g} Hz; dB "
    "relative to the channel's strongest frequency. The peak frequency is the "
    "largest FFT bin, refined by the same DFT in 0.01 Hz steps."
)


def power_at(samples: np.ndarray, frequencies) -> np.ndarray:
    """Power of `samples` at each frequency, by direct correlation."""
    time = np.arange(len(samples)) / RATE
    return np.array([
        abs(np.dot(samples, np.exp(-2j * np.pi * frequency * time))) ** 2
        for frequency in frequencies
    ]) / len(samples) ** 2


def window_passes(segment: np.ndarray) -> bool:
    left = power_at(segment[:, 0], (440, 880, 50))
    right = power_at(segment[:, 1], (440, 880, 50))
    return bool(left[0] > 5 * left[1] and left[0] > 20 * left[2]
                and right[1] > 5 * right[0] and right[1] > 20 * right[2])


def verify(frames: np.ndarray) -> dict:
    """The verifier's counts, and where the longest passing run starts."""
    total = len(frames) // WINDOW
    positive = longest = current = start = 0
    for index in range(total):
        if window_passes(frames[index * WINDOW:(index + 1) * WINDOW]):
            positive += 1
            current += 1
            if current > longest:
                longest, start = current, index - current + 1
        else:
            current = 0
    return {"positive_windows": positive, "longest_contiguous_windows": longest,
            "total_windows": total, "window_ms": 200, "run_start_window": start}


def decibels(power: float, reference: float) -> float:
    if power <= 0:
        return FLOOR_DB
    return round(max(FLOOR_DB, 10 * np.log10(power / reference)), 1)


def channel(samples: np.ndarray, frequencies: np.ndarray) -> dict:
    windowed = samples * np.hanning(len(samples))
    bins = np.abs(np.fft.rfft(windowed))
    bins[0] = 0
    coarse = np.argmax(bins) * RATE / len(samples)
    fine = coarse + np.arange(-30, 31) * 0.01
    fine_power = power_at(windowed, fine)
    peak_hz = float(fine[np.argmax(fine_power)])
    reference = float(fine_power.max())
    tones = power_at(windowed, (440, 880))
    return {
        "peak_hz": round(peak_hz, 1),
        "db_440": decibels(tones[0], reference),
        "db_880": decibels(tones[1], reference),
        "spectrum_db": [decibels(power, reference)
                        for power in power_at(windowed, frequencies)],
    }


def make(codec: str, raw_path: Path, frequencies: np.ndarray) -> dict:
    raw = raw_path.read_bytes()
    raw = raw[:len(raw) // 4 * 4]
    frames = np.frombuffer(raw, dtype="<i2").reshape(-1, 2)
    measured = frames.astype(float)
    result = verify(measured)
    start = result.pop("run_start_window") * WINDOW + int(LEAD_IN_SECONDS * RATE)
    length = int(CUT_SECONDS * RATE)
    run_end = start - int(LEAD_IN_SECONDS * RATE) + result["longest_contiguous_windows"] * WINDOW
    if start + length > run_end:
        raise SystemExit(f"{codec}: the longest tone run is too short for the cut")
    cut = frames[start:start + length]

    name = f"gen1-{codec}.wav"
    target = SITE / "public" / "captures" / name
    target.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(target), "wb") as out:
        out.setnchannels(2)
        out.setsampwidth(2)
        out.setframerate(RATE)
        out.writeframes(cut.astype("<i2").tobytes())

    result["full_fidelity_audio_qualified"] = False
    result["note"] = ("Whole capture, by the window test of tools/verify_raop_audio.py: "
                      "the right tone on the right channel, not bit-exact audio. "
                      "full_fidelity_audio_qualified: false")
    return {
        "id": f"gen1-{codec}",
        "codec": codec,
        "file": f"captures/{name}",
        "device": DEVICE,
        "recorded": RECORDED,
        "seconds": CUT_SECONDS,
        "sample_rate": RATE,
        "cut_starts_at_seconds": round(start / RATE, 2),
        "peak": int(np.abs(cut.astype(int)).max()),
        "left": channel(cut[:, 0].astype(float), frequencies),
        "right": channel(cut[:, 1].astype(float), frequencies),
        "verifier": result,
    }


def main(arguments: list[str]) -> None:
    if not arguments or any("=" not in argument for argument in arguments):
        raise SystemExit(__doc__)
    frequencies = np.geomspace(LOW_HZ, HIGH_HZ, POINTS)
    captures = []
    for argument in arguments:
        codec, path = argument.split("=", 1)
        captures.append(make(codec, Path(path), frequencies))
    document = {
        "method": METHOD,
        "frequencies_hz": [round(float(frequency), 2) for frequency in frequencies],
        "captures": captures,
    }
    target = SITE / "src" / "content" / "captures.json"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(document, indent=1) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
