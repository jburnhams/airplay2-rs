#!/usr/bin/env python3
"""Explicitly authorized gen 1 TCP tone/capture controller.

Use only after exact ``HARDWARE_GRANT tcp-stereo-tone`` from the coordinator.
This is not discovery, a fuzz runner, or a device-configuration command. It runs
one checked TCP probe and one fixed physical line-in capture. It never changes
routing/defaults, selects microphones or monitors, or invents success.

Dry-run ``--plan`` performs no recording, analysis, or network operation.
Generated/captured audio stays only at the explicitly supplied private path.
"""
from __future__ import annotations

import argparse
import ipaddress
import json
import os
from pathlib import Path
import signal
import shutil
import subprocess
from typing import Any, Callable

from verify_raop_audio import measure

ROOT = Path(__file__).resolve().parents[1]
PROBE = ROOT / "target/debug/examples/raop_tcp_probe"
RATE = 44_100
WINDOW_FRAMES = RATE // 5


def plan(seconds: int, output: str | Path, address: str) -> dict[str, Any]:
    if not isinstance(seconds, int) or isinstance(seconds, bool) or not 1 <= seconds <= 3:
        raise ValueError("physical tone seconds must be an integer from 1 through 3")
    path = Path(output).expanduser()
    if not path.is_absolute():
        raise ValueError("capture output must be an explicit absolute private path")
    path = path.resolve()
    if path.is_relative_to(ROOT):
        raise ValueError("capture output must be an absolute path outside the repository")
    host, separator, port_text = address.rpartition(":")
    ipaddress.IPv4Address(host)
    if not separator or not port_text.isdigit() or not 1 <= int(port_text) <= 65535:
        raise ValueError("address must be numeric-ip:port")
    capture_frames = (seconds + 2) * RATE
    if capture_frames % WINDOW_FRAMES:
        raise AssertionError("capture must comprise whole 200 ms analysis windows")
    capture = [
        "pw-record", "--raw", "--format", "s16", "--rate", str(RATE),
        "--channels", "2", "--target", "57", "--sample-count",
        str(capture_frames), str(path),
    ]
    probe = [
        "timeout", "--foreground", "--signal=TERM", "--kill-after=3s", "30s",
        str(PROBE), address, f"--tone-seconds={seconds}",
    ]
    return {
        "address": address,
        "seconds": seconds,
        "output": str(path),
        "capture_frames": capture_frames,
        "capture_bytes": capture_frames * 4,
        "capture_command": capture,
        "probe_command": probe,
        "capture_is_playback_verification": False,
        "full_fidelity_audio_qualified": False,
        "qualified_surrogate": False,
    }


def _signal_owned_group(child: subprocess.Popen, name: str, signum: int) -> None:
    """Verify the exact session-created process group; never kill by name."""
    try:
        group = os.getpgid(child.pid)
        session = os.getsid(child.pid)
    except ProcessLookupError:
        return
    if group != child.pid or session != child.pid:
        raise RuntimeError(f"{name} escaped its owned session/process group")
    try:
        os.killpg(group, signum)
    except ProcessLookupError:
        pass


def _stop_owned(child: subprocess.Popen | None, name: str) -> None:
    """Terminate a whole owned group, then reap the wrapper and drain its pipes."""
    if child is None:
        return
    if child.poll() is not None:
        child.communicate()
        return
    _signal_owned_group(child, name, signal.SIGTERM)
    try:
        child.communicate(timeout=0.5)
    except subprocess.TimeoutExpired:
        _signal_owned_group(child, name, signal.SIGKILL)
        child.communicate()


def wait_process(child: subprocess.Popen, name: str, timeout: float) -> int:
    try:
        child.communicate(timeout=timeout)
    except subprocess.TimeoutExpired as error:
        # Killing only the `timeout` wrapper can strand its probe child. Signal
        # the session/process group created for this specific owned wrapper.
        _signal_owned_group(child, name, signal.SIGTERM)
        try:
            child.communicate(timeout=1)
        except subprocess.TimeoutExpired:
            _signal_owned_group(child, name, signal.SIGKILL)
            child.communicate()
        raise RuntimeError(f"{name} exceeded its boundary") from error
    _stop_owned(child, name)
    if child.returncode is None:
        raise RuntimeError(f"{name} is still running after its boundary")
    return child.returncode


def execute(
    config: dict[str, Any],
    child_factory: Callable[..., Any] = subprocess.Popen,
) -> dict[str, Any]:
    # Validate and reserve the private output before starting anything. Tests
    # inject local fake children; importing this module never starts either.
    output = Path(config["output"])
    if not output.parent.is_dir() or output.exists():
        raise ValueError("capture parent must exist and the capture path must be new")
    if not PROBE.is_file() or not os.access(PROBE, os.X_OK):
        raise ValueError("build the checked TCP probe before the authorized measured call")
    if shutil.which("pw-record") is None:
        raise ValueError("the fixed pw-record line-in capture tool is unavailable")

    recording = None
    sending = None
    completed_probe = None
    recording_result = None
    stream = None
    try:
        stream = output.open("xb")
        recording = child_factory(
            config["capture_command"], stdout=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
            start_new_session=True,
        )
        sending = child_factory(
            config["probe_command"], stdout=subprocess.PIPE,
            stdin=subprocess.DEVNULL, stderr=subprocess.STDOUT, text=True,
            start_new_session=True,
        )
        completed_probe = wait_process(sending, "TCP source", 32)
        recording_result = wait_process(
            recording, "line-in capture", config["seconds"] + 5,
        )
    finally:
        _stop_owned(sending, "TCP source")
        _stop_owned(recording, "line-in capture")
        if stream is not None:
            stream.close()

    if completed_probe != 0:
        raise RuntimeError("the TCP source did not complete successfully")
    if recording_result is None:
        raise RuntimeError("the line-in capture did not produce an exit status")
    size = output.stat().st_size if output.exists() else 0
    if size != config["capture_bytes"]:
        raise RuntimeError(
            f"incomplete stereo capture: {size} != {config['capture_bytes']} bytes "
            f"(actual capture_exit={recording_result})",
        )
    if recording_result not in (0, 1):
        raise RuntimeError(f"unsupported recorder exit status: {recording_result}")

    # In this established environment pw-record returns 1 after completing its
    # sample count. Accept that exact status only with complete raw PCM, then
    # retain all normal frequency-strength and sustain checks. A nonzero exit
    # alone is not accepted as capture or playback success.
    report = measure(_verified_bytes(output), expected_frames=config["capture_frames"])
    if report["positive_windows"] < 2 or report["longest_contiguous_windows"] < 4:
        raise RuntimeError("no sustained intended stereo observation")
    return {
        "capture_bytes": size,
        "capture_frames": config["capture_frames"],
        "window_ms": report["window_ms"],
        "positive_windows": report["positive_windows"],
        "longest_contiguous_windows": report["longest_contiguous_windows"],
        "total_windows": report["total_windows"],
        "capture_exit": recording_result,
        "source_exit": completed_probe,
        "capture_is_playback_verification": False,
        "full_fidelity_audio_qualified": False,
        "qualified_surrogate": False,
    }


def _verified_bytes(path: Path) -> bytes:
    """Read private raw audio only for the established analyzer, never log it."""
    return path.read_bytes()


def cli() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--address", required=True, help="explicitly granted numeric device address")
    parser.add_argument("--seconds", type=int, required=True, choices=range(1, 4))
    parser.add_argument("--output", required=True, help="new absolute private path outside the repository")
    parser.add_argument("--plan", action="store_true", help="print argv only; do not read/write or communicate")
    parser.add_argument(
        "--hardware-grant",
        choices=("tcp-stereo-tone",),
        help="literal authorization token, supplied by the coordinator only after its exact grant",
    )
    args = parser.parse_args()
    try:
        config = plan(args.seconds, args.output, args.address)
        if args.plan:
            print(json.dumps(config, indent=2))
            return
        if args.hardware_grant != "tcp-stereo-tone":
            raise ValueError("physical execution requires --hardware-grant tcp-stereo-tone")
        result = execute(config)
        print(json.dumps(result, indent=2))
    except (OSError, RuntimeError, ValueError) as error:
        raise SystemExit(f"bounded tone measurement failed: {error}") from error


if __name__ == "__main__":
    cli()
