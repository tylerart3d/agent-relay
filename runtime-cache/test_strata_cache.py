"""Strata adapter tests. Lifecycle tests use a synthetic server."""
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
import strata_cache as cache

ADAPTER = Path(__file__).with_name("strata_cache.py")
FAKE_SERVER = r'''
import json, os, sys, urllib.parse
from http.server import BaseHTTPRequestHandler, HTTPServer
opt = lambda n: sys.argv[sys.argv.index(n) + 1]
root = opt("--slot-save-path") if "--slot-save-path" in sys.argv else json.load(open(opt("--config"))).get("slot_save_path")
state = {"prompt": 0, "held": 0}
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def out(self, code, body):
        d = json.dumps(body).encode(); self.send_response(code)
        self.send_header("Content-Length", str(len(d))); self.end_headers(); self.wfile.write(d)
    def do_GET(self):
        if self.path == "/slots":
            self.out(200, [{"id": 0, "is_processing": False, "n_prompt_tokens": state["prompt"]}])
        else: self.out(200, {"held": state["held"], "pid": os.getpid()})
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not self.path.startswith("/slots"):
            n = body.get("n", 5000); state.update(prompt=n, held=n + 2); return self.out(200, {})
        path, state["prompt"] = os.path.join(root, body["filename"]), 0
        if "save" in self.path:
            open(path, "wb").write(b"state" + str(state["held"]).encode())
            self.out(200, {"id_slot": 0, "filename": body["filename"], "n_saved": state["held"], "n_written": os.path.getsize(path)})
        else:
            refuse = os.path.join(root, "refuse-restores")
            if os.path.exists(refuse):
                left = int(open(refuse).read()) - 1
                open(refuse, "w").write(str(left)) if left else os.remove(refuse)
                return self.out(503, {"error": {"kind": "memory"}})
            data = open(path, "rb").read()
            if not data.startswith(b"state"): return self.out(400, {"error": "checksum"})
            state["held"] = int(data[5:])
            self.out(200, {"id_slot": 0, "filename": body["filename"], "n_restored": state["held"]})
HTTPServer(("127.0.0.1", int(opt("--port"))), H).serve_forever()
'''


def command(server, config):
    if os.name != "nt":
        return [str(server), "serve", "--config", str(config), "--host", "127.0.0.1", "--port", "{upstream_port}"]
    return [sys.executable, str(server), "--engine", "strata", "--config", str(config), "--host", "127.0.0.1",
            "--port", "{upstream_port}", "--slot-save-path", "{cache_dir}"]


class CompatibilityTests(unittest.TestCase):
    def test_settings_and_models_invalidate_but_relay_rewrites_do_not(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            server, first = root / "server.py", root / "m-00001-of-00002.gguf"
            second = root / "m-00002-of-00002.gguf"
            for path in (server, first, second):
                path.write_bytes(b"one")
            config = {"exe": "e", "args": ["--native", str(first), "--max-context", "262144"], "log": "a"}
            base = cache.compatibility(config, str(server), "r")
            self.assertEqual(base, cache.compatibility(
                {**config, "log": "b", "port": 9, "_agentrelay_context_source": "x"}, str(server), "r"))
            changed = {**config, "args": ["--native", str(first), "--max-context", "131072"]}
            self.assertNotEqual(base, cache.compatibility(changed, str(server), "r"))
            self.assertNotEqual(base, cache.compatibility(config, str(server), "other"))
            second.write_bytes(b"changed")
            self.assertNotEqual(base, cache.compatibility(config, str(server), "r"))
            # A sibling shard the run does not name may be removed; that still changes the identity.
            named_second = {**config, "args": ["--ple-gguf", str(second)]}
            present = cache.compatibility(named_second, str(server), "r")
            first.unlink()
            absent = cache.compatibility(named_second, str(server), "r")
            self.assertNotEqual(present, absent)
            self.assertEqual(absent, cache.compatibility(named_second, str(server), "r"))

    def test_posix_command_is_single_slot_loopback_strata_serve(self):
        strata = str(Path(__file__).resolve())
        good = [strata, "serve", "--config", "/c.json", "--host", "127.0.0.1", "--port", "{upstream_port}"]
        self.assertEqual(cache.validate_posix_command(good), "/c.json")
        for bad in (good + ["--parallel", "2"], good + ["--config", "x"], ["strata"] + good[1:],
                    [strata, "chat"] + good[2:], [x.replace("127.0.0.1", "0.0.0.0") for x in good]):
            with self.assertRaises(ValueError):
                cache.validate_posix_command(bad)

    def test_a_new_engine_version_changes_a_component_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "1").mkdir()
            (root / "1" / "engine").write_bytes(b"one")
            first = cache.runtime_hash(directory)
            self.assertEqual(first, cache.runtime_hash(directory))
            (root / "2").mkdir()
            (root / "2" / "engine").write_bytes(b"two")
            self.assertNotEqual(first, cache.runtime_hash(directory))

    @unittest.skipUnless(os.name == "nt", "Windows command form")
    def test_only_a_single_slot_loopback_strata_command_is_accepted(self):
        good = command(Path(__file__).resolve(), "C:/config.json")
        self.assertEqual(cache.validate_command(good), "C:/config.json")
        for bad in (good + ["--parallel", "2"], [x.replace("127.0.0.1", "0.0.0.0") for x in good],
                    good + ["--config", "x"], ["python"] + good[1:], good[:-2]):
            with self.assertRaises(ValueError):
                cache.validate_command(bad)


@unittest.skipUnless(os.environ.get("KV_CACHE_PROBE"), "needs KV_CACHE_PROBE=path to kv-cache-probe")
class LifecycleTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        root = Path(self.directory.name)
        self.server, self.config, self.cache = root / "server.py", root / "config.json", root / "cache"
        self.server.write_text(f"#!{sys.executable}\n" + FAKE_SERVER)
        self.server.chmod(0o755)
        self.home = root / "home"
        engine = root / "engine.exe"
        engine.write_bytes(b"engine")
        self.config.write_text(json.dumps({"exe": str(engine), "args": ["--max-context", "4096"]}))
        self.runtime = cache.runtime_hash(str(engine))
        self.processes = []

    def tearDown(self):
        for process in self.processes:
            if os.name != "nt":
                # Like llama-swap, end the whole group: the adapter has no job object here.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            elif process.poll() is None:
                process.kill()
            process.wait(10)
            process.stdout.close()
        time.sleep(0.5)
        self.directory.cleanup()

    def start(self, runtime=None, extra=(), port=None):
        with socket.socket() as reserve:
            reserve.bind(("127.0.0.1", 0))
            self.port = port or reserve.getsockname()[1]
        process = subprocess.Popen(
            [sys.executable, str(ADAPTER), "serve", "--listen-port", str(self.port), "--cache-dir", str(self.cache),
             "--profile", "qwen", "--model-id", "bot/qwen", "--probe", os.environ["KV_CACHE_PROBE"],
             "--verified-runtime", runtime or self.runtime, *extra, "--", *command(self.server, self.config)],
            stdout=subprocess.PIPE, text=True, start_new_session=os.name != "nt",
            env={**os.environ, "HOME": str(self.home), "USERPROFILE": str(self.home)})
        self.processes.append(process)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                return process, self.get()
            except OSError:
                self.assertIsNone(process.poll())
                time.sleep(0.1)
        self.fail("adapter did not become ready")

    def outcome(self):
        # The name matches Relay's urlencoding of the model id.
        data = json.loads((self.home / ".agentrelay" / "kv-cache-outcomes" / "bot%2Fqwen.json").read_text())
        return data.get("restore"), data.get("save")

    def get(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/health", timeout=3) as response:
            return json.load(response)

    def prompt(self, tokens=5000):
        urllib.request.urlopen(urllib.request.Request(
            f"http://127.0.0.1:{self.port}/v1/chat/completions", json.dumps({"n": tokens}).encode()), timeout=3).close()

    def stop(self, process):
        subprocess.run([sys.executable, str(ADAPTER), "stop", "--cache-dir", str(self.cache),
                        "--pid", str(process.pid)], check=True)
        self.assertEqual(process.wait(15), 0)
        return [json.loads(line)["kv_cache"] for line in process.stdout.read().splitlines()]

    def alive(self, pid):
        if os.name != "nt":
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return False
            return True
        out = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True, text=True).stdout
        return str(pid) in out

    def test_unload_saves_and_next_load_restores(self):
        process, health = self.start()
        self.assertEqual(health["held"], 0)
        self.prompt()
        self.assertEqual(self.outcome(), ("none", None))
        self.assertIn("saved", self.stop(process))
        self.assertEqual(self.outcome(), ("none", "saved"))
        self.assertFalse(self.alive(health["pid"]))
        process, health = self.start()
        self.assertEqual(health["held"], 5002)
        # Nothing new was asked, so the existing snapshot is kept, not replaced.
        self.assertIn("save_skipped_busy_or_short", self.stop(process))
        self.assertEqual(self.outcome(), ("restored", "kept"))
        process, health = self.start()
        self.assertEqual(health["held"], 5002)

    def test_short_side_prompt_keeps_the_long_snapshot(self):
        process, _ = self.start()
        self.prompt()
        self.stop(process)
        process, _ = self.start()
        self.prompt(tokens=20)
        self.assertIn("save_skipped_busy_or_short", self.stop(process))
        self.assertEqual(self.outcome(), ("restored", "skipped"))
        _, health = self.start()
        self.assertEqual(health["held"], 5002)

    def test_restore_refused_for_memory_is_retried_and_keeps_the_snapshot(self):
        process, _ = self.start()
        self.prompt()
        self.stop(process)
        (self.cache / "refuse-restores").write_text("2")
        process, health = self.start()
        self.assertEqual((health["held"], self.outcome()[0]), (5002, "restored"))
        self.stop(process)
        (self.cache / "refuse-restores").write_text("99")
        process, health = self.start(extra=("--restore-wait", "1"))
        self.assertEqual((health["held"], self.outcome()[0]), (0, "failed"))
        (self.cache / "refuse-restores").unlink()
        self.stop(process)
        _, health = self.start()
        self.assertEqual(health["held"], 5002)

    @unittest.skipIf(os.name == "nt", "Windows does not keep a closed listener's port")
    def test_reload_on_the_same_port_right_after_traffic(self):
        for _ in range(3):
            process, _ = self.start(port=getattr(self, "port", None))
            # The server closes first, which leaves the port in TIME_WAIT.
            self.prompt()
            self.stop(process)

    def test_damaged_snapshot_and_changed_runtime_still_serve(self):
        process, _ = self.start()
        self.prompt()
        self.stop(process)
        snapshot = next(self.cache.glob("*.bin"))
        snapshot.write_bytes(b"X" * snapshot.stat().st_size)
        process, health = self.start()
        self.assertEqual(health["held"], 0)
        self.prompt()
        self.assertEqual(self.outcome()[0], "failed")
        self.assertIn("restore_failed_using_cold_start", self.stop(process))
        process, health = self.start(runtime="other")
        self.assertEqual(health["held"], 0)
        self.assertIn("cache_off", self.stop(process))
        self.assertEqual(self.outcome(), ("off", "off"))

    def test_an_idle_conversation_survives_a_later_short_request(self):
        process, _ = self.start(extra=("--snapshot-idle", "1"))
        self.prompt(9000)
        deadline = time.monotonic() + 10
        while not list(self.cache.glob("*.bin")) and time.monotonic() < deadline:
            time.sleep(0.1)
        time.sleep(0.5)
        self.prompt(700)
        time.sleep(2.5)
        # Saved once while live; the short request neither saved nor replaced it.
        self.assertEqual(self.stop(process), ["ready", "saved", "save_skipped_busy_or_short"])
        self.assertEqual(self.outcome()[1], "kept")
        process, health = self.start(extra=("--snapshot-idle", "1"))
        self.assertEqual(health["held"], 9002)
        self.stop(process)

    def test_without_the_idle_option_a_short_request_replaces_the_conversation(self):
        process, _ = self.start()
        self.prompt(9000)
        time.sleep(2)
        self.prompt(700)
        self.assertEqual(self.stop(process), ["ready", "save_skipped_busy_or_short"])
        self.assertEqual(self.outcome()[1], "skipped")

    @unittest.skipUnless(os.name == "nt", "POSIX relies on llama-swap's process group")
    def test_forced_kill_ends_the_server(self):
        process, health = self.start()
        process.kill()
        process.wait(10)
        deadline = time.monotonic() + 5
        while self.alive(health["pid"]) and time.monotonic() < deadline:
            time.sleep(0.1)
        self.assertFalse(self.alive(health["pid"]))


if __name__ == "__main__":
    unittest.main()
