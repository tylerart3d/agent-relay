"""llama.cpp disk-cache adapter tests. The lifecycle tests use a synthetic server."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import llama_disk

ADAPTER = Path(__file__).with_name("llama_disk.py")
FAKE_SERVER = r'''
import os, signal, sys, time
root = sys.argv[sys.argv.index("--cache-disk") + 1]
mode = os.environ.get("FAKE_MODE", "save")
stop = []
signal.signal(signal.SIGBREAK, lambda *_: stop.append(1))
if mode == "slots":
    assert os.environ["STRATA_DS4_SLOT_DIR"] == root and os.environ["STRATA_DS4_SLOT_GB"] == "20"
open(os.path.join(root, "server.pid"), "w").write(str(os.getpid()))
while not stop or mode == "hang":
    time.sleep(0.05)
if mode == "save":
    open(os.path.join(root, "talk.cache"), "wb").write(b"state")
if mode == "slots":
    open(os.path.join(root, "slot-1.bin"), "wb").write(b"state")
'''


class CommandTests(unittest.TestCase):
    def test_only_a_bounded_loopback_disk_cache_is_accepted(self):
        good = [str(Path(__file__).resolve()), "--host", "127.0.0.1", "--cache-disk", "{cache_dir}",
                "--cache-disk-max-size", "20000"]
        llama_disk.validate_command(good, "unused")
        for bad in (good[:-2], [x.replace("127.0.0.1", "0.0.0.0") for x in good], ["llama-server"] + good[1:],
                    [x.replace("{cache_dir}", "elsewhere") for x in good], good[:-1] + ["-1"]):
            with self.assertRaises(ValueError):
                llama_disk.validate_command(bad, "unused")

    def test_strata_slots_need_no_llama_flags_but_stay_on_loopback(self):
        good = [str(Path(__file__).resolve()), "--host", "127.0.0.1"]
        llama_disk.validate_command(good, "unused", 20)
        with self.assertRaises(ValueError):
            llama_disk.validate_command(good, "unused")
        with self.assertRaises(ValueError):
            llama_disk.validate_command(good[:-1] + ["0.0.0.0"], "unused", 20)

    def test_old_conversations_are_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            old, new = root / "old.cache", root / "new.cache"
            old.write_bytes(b"x")
            new.write_bytes(b"x")
            os.utime(old, (time.time() - 11 * 86400,) * 2)
            llama_disk.prune(root, 10)
            self.assertEqual([p.name for p in root.iterdir()], ["new.cache"])


@unittest.skipUnless(os.name == "nt", "Windows adapter")
class LifecycleTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.root = Path(self.directory.name)
        self.cache = self.root / "cache"
        (self.root / "server.py").write_text(FAKE_SERVER)

    def tearDown(self):
        self.process.kill()
        self.process.wait(10)
        self.process.stdout.close()
        time.sleep(0.3)
        self.directory.cleanup()

    def start(self, mode="save", flags=0, extra=()):
        self.process = subprocess.Popen(
            [sys.executable, str(ADAPTER), "serve", "--cache-dir", str(self.cache), "--model-id", "hy/4", *extra, "--",
             sys.executable, str(self.root / "server.py"), "--host", "127.0.0.1", "--cache-disk", "{cache_dir}",
             "--cache-disk-max-size", "100"],
            stdout=subprocess.PIPE, text=True, creationflags=flags,
            env={**os.environ, "USERPROFILE": str(self.root / "home"), "FAKE_MODE": mode})
        deadline = time.monotonic() + 15
        while not (self.cache / "server.pid").exists():
            self.assertLess(time.monotonic(), deadline)
            self.assertIsNone(self.process.poll())
            time.sleep(0.05)
        time.sleep(0.3)
        return int((self.cache / "server.pid").read_text())

    def stop(self):
        subprocess.run([sys.executable, str(ADAPTER), "stop", "--cache-dir", str(self.cache),
                        "--pid", str(self.process.pid)], check=True)
        self.assertEqual(self.process.wait(15), 0)
        path = self.root / "home" / ".agentrelay" / "kv-cache-outcomes" / "hy%2F4.json"
        return json.loads(path.read_text())["save"]

    def alive(self, pid):
        listed = subprocess.run(["tasklist", "/FI", f"PID eq {pid}"], capture_output=True, text=True).stdout
        return str(pid) in listed

    def test_a_stop_lets_the_server_save(self):
        # llama-swap runs under Agent Relay without a visible console.
        for flags in (0, subprocess.CREATE_NO_WINDOW, subprocess.DETACHED_PROCESS):
            with self.subTest(flags=flags):
                for path in self.cache.glob("*"):
                    path.unlink()
                pid = self.start(flags=flags)
                self.assertEqual(self.stop(), "saved")
                self.assertTrue((self.cache / "talk.cache").exists())
                self.assertFalse(self.alive(pid))
                self.process.stdout.close()

    def test_a_strata_slot_counts_as_saved(self):
        self.start(mode="slots", extra=("--dsv41-slots-gb", "20"))
        self.assertEqual(self.stop(), "saved")

    def test_nothing_to_save_is_reported(self):
        self.start(mode="empty")
        self.assertEqual(self.stop(), "skipped")

    def test_a_server_that_does_not_stop_is_ended(self):
        pid = self.start(mode="hang", extra=("--stop-timeout", "1"))
        self.assertEqual(self.stop(), "failed")
        self.assertFalse(self.alive(pid))

    def test_a_forced_kill_ends_the_server(self):
        pid = self.start()
        self.process.kill()
        self.process.wait(10)
        deadline = time.monotonic() + 5
        while self.alive(pid) and time.monotonic() < deadline:
            time.sleep(0.1)
        self.assertFalse(self.alive(pid))


if __name__ == "__main__":
    unittest.main()
