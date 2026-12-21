"""Offline harness mocks: no device, recorder, or platform-audio operation."""
from __future__ import annotations

import contextlib
import io
import math
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import capture_raop_tcp_tone as harness

DEFAULT = object()


def stereo(frames: int) -> bytes:
    raw = bytearray()
    for sample in range(frames):
        left = round(7000 * math.sin(2 * math.pi * 440 * sample / 44_100))
        right = round(7000 * math.sin(2 * math.pi * 880 * sample / 44_100))
        raw.extend(struct.pack("<hh", left, right))
    return bytes(raw)


class FakeChild:
    """Popen-shaped state only. It cannot launch a process or a network call."""

    def __init__(self, pid: int, status: int, payload):
        self.pid = pid
        self.status = status
        self.payload = payload
        self.returncode = None
        self.waits = []
        self.communications = 0
        self.ignore_term = False
        self.timeout = False

    def poll(self):
        return self.returncode

    def communicate(self, timeout=None):
        self.communications += 1
        if self.returncode is not None:
            return
        if self.timeout and timeout is not None:
            self.waits.append(timeout)
            raise subprocess.TimeoutExpired("offline-double", timeout)
        self.finish()

    def finish(self):
        if self.returncode is not None:
            return
        self.returncode = -signal.SIGKILL if self.status == "kill" else self.status
        output, raw = self.payload
        if raw is not None:
            output.write_bytes(raw)


class FakeFactory:
    def __init__(self, output: Path, capture_status=1, source_status=0, raw=DEFAULT):
        self.output = output
        self.statuses = []
        self.raw = stereo(88_200) if raw is DEFAULT else raw
        self.calls = []
        self.children = []
        self.capture_status = capture_status
        self.source_status = source_status

    def __call__(self, command, **kwargs):
        capture = not self.children
        status = self.capture_status if capture else self.source_status
        raw = self.raw if capture else None
        child = FakeChild(20_000_000 + len(self.children), status, (self.output, raw))
        self.calls.append((command, kwargs))
        self.children.append(child)
        return child


class HarnessTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.root = Path(self.scratch.name)
        self.output = self.root / "line-in.raw"
        self.config = harness.plan(2, self.output, "192.0.2.1:5000")
        # Real two source-second plan has four capture seconds. Synthetic mock
        # is simply ten analyzer windows; the analyzer itself is unchanged.
        self.assertEqual(self.config["capture_bytes"], 705_600)
        self.config.update(capture_frames=88_200, capture_bytes=352_800)
        self.probe = patch.object(harness, "PROBE", Path(sys.executable))
        self.which = patch.object(harness.shutil, "which", return_value="/offline/pw-record")
        self.probe.start()
        self.which.start()

    def tearDown(self):
        self.which.stop()
        self.probe.stop()
        self.scratch.cleanup()

    def factory(self, capture=1, source=0, raw=DEFAULT):
        return FakeFactory(self.output, capture, source, raw)

    def assert_reaped(self, factory):
        self.assertTrue(all(call[1]["start_new_session"] for call in factory.calls))
        self.assertTrue(all(child.returncode is not None for child in factory.children))
        self.assertTrue(all(child.communications for child in factory.children))

    def test_full_output_status_one_and_zero_report_actual_statuses(self):
        for status in (0, 1):
            with self.subTest(status=status):
                self.output = self.root / f"complete-{status}.raw"
                self.config["output"] = str(self.output)
                factory = self.factory(capture=status)
                report = harness.execute(self.config, child_factory=factory)
                self.assertEqual(report["capture_exit"], status)
                self.assertEqual(report["source_exit"], 0)
                self.assertEqual(report["capture_bytes"], 352_800)
                self.assertEqual(report["positive_windows"], 10)
                self.assertEqual(report["longest_contiguous_windows"], 10)
                self.assertFalse(report["qualified_surrogate"])
                self.assertFalse(report["full_fidelity_audio_qualified"])
                self.assertFalse(report["capture_is_playback_verification"])
                capture_command = factory.calls[0][0]
                self.assertEqual(capture_command[capture_command.index("--target") + 1], "57")
                self.assert_reaped(factory)

    def test_truncated_missing_and_other_statuses_fail(self):
        cases = ((1, b"\0" * 352_799), (0, b"\0" * 351_996),
                 (1, None), (0, None), (2, stereo(88_200)))
        for index, (status, raw) in enumerate(cases):
            with self.subTest(status=status, size=None if raw is None else len(raw)):
                output = self.root / f"reject-{index}.raw"
                self.config["output"] = str(output)
                factory = self.factory(capture=status, raw=raw)
                factory.output = output
                with self.assertRaisesRegex(RuntimeError, "incomplete|unsupported"):
                    harness.execute(self.config, child_factory=factory)
                self.assert_reaped(factory)

    def test_nonzero_source_and_all_zero_capture_rejected(self):
        factory = self.factory(source=7)
        with self.assertRaisesRegex(RuntimeError, "TCP source"):
            harness.execute(self.config, child_factory=factory)
        self.assert_reaped(factory)
        self.output.unlink()
        factory = self.factory(raw=b"\0" * 352_800)
        with self.assertRaisesRegex(RuntimeError, "sustained"):
            harness.execute(self.config, child_factory=factory)
        self.assert_reaped(factory)

    def test_durations_target_and_private_paths_are_bounded(self):
        cases = ((0, self.root / "a.raw", "192.0.2.1:5000"),
                 (4, self.root / "b.raw", "192.0.2.1:5000"),
                 (2, self.root / "c.raw", "localhost:5000"),
                 (2, harness.ROOT / "inside.raw", "192.0.2.1:5000"),
                 (2, "relative.raw", "192.0.2.1:5000"))
        with patch.object(subprocess, "Popen") as spawn:
            for seconds, output, address in cases:
                with self.subTest(seconds=seconds, output=output, address=address), self.assertRaises(ValueError):
                    harness.plan(seconds, output, address)
            argv = ["controller", "--plan", "--address", "192.0.2.1:5000",
                    "--seconds", "2", "--output", str(self.output)]
            with patch.object(sys, "argv", argv), contextlib.redirect_stdout(io.StringIO()) as stdout:
                harness.cli()
            self.assertIn('"capture_bytes": 705600', stdout.getvalue())
            spawn.assert_not_called()
        self.assertFalse(self.output.exists())

        previous_cwd = os.getcwd()
        try:
            os.chdir(self.root)
            with self.assertRaisesRegex(ValueError, "explicit absolute"):
                harness.plan(2, "relative.raw", "192.0.2.1:5000")
        finally:
            os.chdir(previous_cwd)
        self.assertFalse((self.root / "relative.raw").exists())

    def test_missing_grant_and_existing_output_start_no_child(self):
        self.output.write_bytes(b"existing private output")
        factory = self.factory()
        with self.assertRaisesRegex(ValueError, "path must be new"):
            harness.execute(self.config, child_factory=factory)
        self.assertEqual(factory.calls, [])
        self.output.unlink()
        argv = ["controller", "--address", "192.0.2.1:5000", "--seconds", "2",
                "--output", str(self.root / "missing-grant.raw")]
        with patch.object(harness.subprocess, "Popen") as spawn, patch.object(sys, "argv", argv):
            with self.assertRaisesRegex(SystemExit, "physical execution requires"):
                harness.cli()
        spawn.assert_not_called()
        self.assertFalse((self.root / "missing-grant.raw").exists())

    def test_timeout_signals_verified_group_and_escalates_then_reaps(self):
        child = FakeChild(20_000_001, 0, (self.output, None))
        child.timeout = True
        child.ignore_term = True
        groups = []

        def signal_group(group, signum):
            groups.append((group, signum))
            if signum == signal.SIGKILL:
                child.status = "kill"
                child.finish()

        with patch.object(harness.os, "getpgid", return_value=child.pid), \
             patch.object(harness.os, "getsid", return_value=child.pid), \
             patch.object(harness.os, "killpg", side_effect=signal_group), \
             self.assertRaisesRegex(RuntimeError, "exceeded its boundary"):
            harness.wait_process(child, "offline wrapper", 5)
        self.assertEqual(child.returncode, -signal.SIGKILL)
        self.assertEqual(child.waits, [5, 1])
        self.assertEqual(groups, [(child.pid, signal.SIGTERM), (child.pid, signal.SIGKILL)])
        self.assertGreaterEqual(child.communications, 3)

    def test_unverified_group_is_never_signaled(self):
        child = FakeChild(20_000_003, 0, (self.output, None))
        with patch.object(harness.os, "getpgid", return_value=child.pid), \
             patch.object(harness.os, "getsid", return_value=child.pid + 1), \
             patch.object(harness.os, "killpg") as signal_group, \
             self.assertRaisesRegex(RuntimeError, "escaped"):
            harness._signal_owned_group(child, "offline child", signal.SIGTERM)
        signal_group.assert_not_called()

    def test_real_local_group_timeout_kills_wrapper_and_grandchild(self):
        # The wrapper deliberately ignores TERM; its grandchild exits with TERM.
        # No other process group is signaled. No audio or networking is used.
        marker = self.root / "grandchild.pid"
        grandchild_script = (
            "import os,sys; "
            "f=open(sys.argv[1], 'w'); f.write(str(os.getpid())); f.close(); "
            "import signal; signal.pause()"
        )
        wrapper = subprocess.Popen(
            [sys.executable, "-c",
             "import signal,subprocess,sys; "
             "signal.signal(signal.SIGTERM,signal.SIG_IGN); "
             "subprocess.Popen([sys.executable,'-c',sys.argv[1],sys.argv[2]]); signal.pause()",
             grandchild_script, str(marker)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL, start_new_session=True,
        )
        try:
            deadline = time.monotonic() + 1
            pid_text = ""
            while time.monotonic() < deadline:
                if marker.exists():
                    pid_text = marker.read_text()
                    if pid_text.isdigit():
                        break
                os.sched_yield()
            self.assertTrue(pid_text.isdigit())
            grandchild = int(pid_text)
            self.assertEqual(os.getpgid(grandchild), wrapper.pid)
            self.assertNotEqual(grandchild, os.getpgid(0))
            with self.assertRaisesRegex(RuntimeError, "exceeded its boundary"):
                harness.wait_process(wrapper, "offline wrapper", 0.03)
            self.assertIsNotNone(wrapper.returncode)
            # The killed grandchild may linger as a zombie until init reaps it
            # (containers whose PID 1 does not reap never will); a zombie is dead.
            dead = False
            for _ in range(100):
                try:
                    os.kill(grandchild, 0)
                except ProcessLookupError:
                    dead = True
                    break
                try:
                    with open(f"/proc/{grandchild}/stat") as stat:
                        dead = stat.read().rsplit(")", 1)[1].split()[0] == "Z"
                except OSError:
                    dead = True
                if dead:
                    break
                time.sleep(0.01)
            self.assertTrue(dead, "grandchild survived the group kill")
        finally:
            harness._stop_owned(wrapper, "offline wrapper")


if __name__ == "__main__":
    unittest.main()
