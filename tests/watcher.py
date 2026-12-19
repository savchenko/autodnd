"""Exercise the autodnd executable in an isolated runtime directory."""

import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

BINARY = Path(sys.argv.pop(1)).resolve()
CALL = {"id": 7, "type": "PipeWire:Interface:Node", "info": {
    "state": "running", "props": {"media.class": "Stream/Input/Audio"}}}
VIDEO = {"id": 9, "type": "PipeWire:Interface:Node", "info": {
    "state": "running", "props": {"media.class": "Stream/Input/Video"}}}
SINK = {"id": 4, "type": "PipeWire:Interface:Node", "info": {
    "state": "running", "props": {"media.class": "Audio/Sink"}}}
PULSE = b"Event 'change' on source-output #7\n"
DEFAULT_ON = 'echo on >> "$XDG_RUNTIME_DIR/actions"'
DEFAULT_OFF = 'echo off >> "$XDG_RUNTIME_DIR/actions"'


def until(check, timeout=4):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.02)
    raise AssertionError(
        f"condition timed out at {check.__code__.co_filename}:{check.__code__.co_firstlineno}"
    )


def alive(pid):
    try:
        text = Path(f"/proc/{pid}/status").read_text()
    except OSError:
        return False
    return not any(line.startswith("State:\tZ") for line in text.splitlines())


class Desktop:
    def __init__(self, folder):
        self.dir = Path(folder)
        self.procs = []
        self.fifos = {}
        self.env = dict(os.environ, XDG_RUNTIME_DIR=folder,
                        PATH=f"{folder}:{os.environ['PATH']}")
        shutil.copy(BINARY, self.dir / "autodnd")
        for tool in ["pw-mon", "pactl"]:
            fifo = self.dir / f"{tool}.fifo"
            os.mkfifo(fifo)
            self.fifos[tool] = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
            self.script(tool, f'''
echo "$$ $*" >> "$XDG_RUNTIME_DIR/{tool}.starts"
exec cat "$XDG_RUNTIME_DIR/{tool}.fifo"
''')
        self.script("pw-dump", """
echo "$$ $*" >> "$XDG_RUNTIME_DIR/dumps"
if [ -e "$XDG_RUNTIME_DIR/hang" ]; then exec sleep 30; fi
cat "$XDG_RUNTIME_DIR/graph"
test ! -e "$XDG_RUNTIME_DIR/fail"
""")
        self.graph([])

    def script(self, name, body):
        path = self.dir / name
        path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
        path.chmod(0o755)

    def graph(self, nodes):
        temp = self.dir / "graph.tmp"
        temp.write_text(json.dumps(nodes))
        temp.replace(self.dir / "graph")

    def start(self, on_cmd=DEFAULT_ON, off_cmd=DEFAULT_OFF):
        proc = subprocess.Popen(
            [self.dir / "autodnd", "--on", on_cmd, "--off", off_cmd],
            env=self.env,
        )
        self.procs.append(proc)
        return proc

    def lines(self, name):
        path = self.dir / name
        return path.read_text().splitlines() if path.exists() else []

    def pulse(self):
        os.write(self.fifos["pactl"], PULSE)

    def close(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
        for fd in self.fifos.values():
            os.close(fd)


class WatcherTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.d = Desktop(folder.name)
        self.addCleanup(self.d.close)

    def test_capture_transitions_and_filtering(self):
        d = self.d
        d.graph([SINK])
        d.start()
        until(lambda: d.lines("actions") == ["off"])
        self.assertTrue(d.lines("pw-mon.starts")[0].endswith(" -N -o -a -p"))
        self.assertTrue(d.lines("pactl.starts")[0].endswith(" subscribe"))
        self.assertTrue(d.lines("dumps")[0].endswith(" -N"))
        # Self-generated client events and inert node changes must not wake pw-dump.
        os.write(
            d.fifos["pw-mon"],
            b"added:\n\tid: 8\n\ttype: PipeWire:Interface:Client/3\n\n"
            b"removed:\n\tid: 8\n\nchanged:\n\tid: 4\n\n",
        )
        os.write(d.fifos["pactl"], b"Event 'change' on sink #4\n")
        time.sleep(0.35)
        self.assertEqual(len(d.lines("dumps")), 1)
        # Fragmented pw-mon node add wakes pw-dump; short probe is ignored.
        d.graph([CALL])
        os.write(d.fifos["pw-mon"], b"added:\n\tid: 7\n\ttype: PipeWire:Inter")
        os.write(d.fifos["pw-mon"], b"face:Node/3\n\n")
        until(lambda: len(d.lines("dumps")) == 2)
        d.graph([])
        d.pulse()
        until(lambda: len(d.lines("dumps")) == 3)
        time.sleep(0.1)
        self.assertEqual(d.lines("actions"), ["off"])
        # Burst of events coalesces; sustained audio capture triggers --on.
        d.graph([CALL])
        os.write(d.fifos["pactl"], PULSE * 25)
        until(lambda: d.lines("actions") == ["off", "on"])
        self.assertEqual(len(d.lines("dumps")), 4)
        # Brief drop during a call does not trigger --off.
        d.graph([])
        d.pulse()
        until(lambda: len(d.lines("dumps")) == 5)
        time.sleep(0.3)
        d.graph([CALL])
        d.pulse()
        until(lambda: len(d.lines("dumps")) == 6)
        time.sleep(5.1)
        self.assertEqual(d.lines("actions"), ["off", "on"])
        # Stopping capture triggers --off after the off-debounce delay.
        d.graph([])
        d.pulse()
        until(lambda: d.lines("actions") == ["off", "on", "off"], timeout=7)
        # Video capture also triggers --on and clears with --off.
        d.graph([VIDEO])
        d.pulse()
        until(lambda: d.lines("actions") == ["off", "on", "off", "on"])
        d.graph([])
        d.pulse()
        until(lambda: d.lines("actions") == ["off", "on", "off", "on", "off"], timeout=7)

    def test_handoff_restart_and_shutdown(self):
        d = self.d
        first = d.start()
        until(lambda: d.lines("actions") == ["off"])
        second = d.start()
        self.assertEqual(first.wait(timeout=3), 0)
        until(lambda: d.lines("actions") == ["off", "off"])
        old_monitors = [int(d.lines(f"{tool}.starts")[0].split()[0]) for tool in ["pw-mon", "pactl"]]
        self.assertTrue(all(not alive(pid) for pid in old_monitors))
        self.assertEqual(int((d.dir / "autodnd.pid").read_text()), second.pid)
        for count, tool in enumerate(["pactl", "pw-mon"], start=3):
            pid = int(d.lines(f"{tool}.starts")[-1].split()[0])
            os.kill(pid, signal.SIGTERM)
            until(lambda: len(d.lines("pactl.starts")) == count)
            until(lambda: len(d.lines("dumps")) == count)
        self.assertEqual(d.lines("actions"), ["off", "off"])
        second.send_signal(signal.SIGINT)
        self.assertEqual(second.wait(timeout=2), 0)
        for tool in ["pw-mon", "pactl"]:
            for line in d.lines(f"{tool}.starts"):
                self.assertFalse(alive(int(line.split()[0])))

    def test_failed_and_timed_out_dumps(self):
        d = self.d
        d.graph([CALL])
        (d.dir / "fail").touch()
        d.start()
        until(lambda: d.lines("dumps"))
        time.sleep(0.2)
        (d.dir / "fail").unlink()
        (d.dir / "graph").write_text("[{")
        d.pulse()
        until(lambda: len(d.lines("dumps")) == 2)
        (d.dir / "hang").touch()
        d.pulse()
        until(lambda: len(d.lines("dumps")) == 3)
        hung = int(d.lines("dumps")[-1].split()[0])
        until(lambda: not alive(hung), timeout=6)
        self.assertEqual(d.lines("actions"), [])
        (d.dir / "hang").unlink()
        d.graph([])
        d.pulse()
        until(lambda: d.lines("actions") == ["off"])

    def test_handoff_kills_blocked_command_process_group(self):
        d = self.d
        blocked_cmd = 'sleep 30 & echo "$!" > "$XDG_RUNTIME_DIR/child-pid"; wait'
        old = d.start(off_cmd=blocked_cmd)
        until(lambda: d.lines("child-pid"))
        child_pid = int(d.lines("child-pid")[0])
        d.start()
        self.assertEqual(old.wait(timeout=2), 0)
        until(lambda: d.lines("actions") == ["off"])
        until(lambda: not alive(child_pid), timeout=2)

    def test_failing_command_does_not_restart_monitors(self):
        d = self.d
        d.start(off_cmd='echo off-fail >> "$XDG_RUNTIME_DIR/actions"; exit 1')
        until(lambda: d.lines("actions") == ["off-fail"])
        time.sleep(0.3)
        self.assertEqual(len(d.lines("pw-mon.starts")), 1)
        d.graph([CALL])
        d.pulse()
        until(lambda: d.lines("actions") == ["off-fail", "on"])

    def test_signal_interrupts_snapshot_and_stale_pid_is_harmless(self):
        d = self.d
        unrelated = subprocess.Popen(["sleep", "30"])
        self.addCleanup(unrelated.wait)
        self.addCleanup(unrelated.terminate)
        (d.dir / "autodnd.pid").write_text(str(unrelated.pid))
        (d.dir / "hang").touch()
        watcher = d.start()
        until(lambda: d.lines("dumps"))
        watcher.terminate()
        self.assertEqual(watcher.wait(timeout=2), 0)
        self.assertIsNone(unrelated.poll())
        pid = int(d.lines("dumps")[0].split()[0])
        self.assertFalse(alive(pid))

    def test_cli_help_and_errors_do_not_disrupt_running_watcher(self):
        d = self.d
        running = d.start()
        until(lambda: d.lines("actions") == ["off"])
        for flag in ["--help", "-h", "--version", "-V"]:
            res = subprocess.run(
                [d.dir / "autodnd", flag],
                env=d.env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 0)
        for bad_args in [
            [],
            ["--on", "true"],
            ["--on", "", "--off", "true"],
            ["--on", "true", "--off", "false", "extra"],
        ]:
            res = subprocess.run(
                [d.dir / "autodnd", *bad_args],
                env=d.env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 2)
            self.assertIn("usage:", res.stderr)
        self.assertIsNone(running.poll())


if __name__ == "__main__":
    unittest.main(verbosity=2)
