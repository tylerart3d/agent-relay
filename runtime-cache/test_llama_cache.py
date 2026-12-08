import importlib.util
import json
from pathlib import Path
import socket
import tempfile
import threading
import unittest

spec = importlib.util.spec_from_file_location("llama_cache", Path(__file__).with_name("llama_cache.py"))
cache = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cache)


class CacheWrapperTests(unittest.TestCase):
    def test_context_and_model_replacements_invalidate(self):
        with tempfile.TemporaryDirectory() as directory:
            model = Path(directory) / "model.gguf"
            model.write_bytes(b"weights-one")
            command = ["/runtime", "--model", str(model), "--ctx-size", "131072"]
            before = cache.compatibility(command, "runtime-one")
            self.assertNotEqual(before, cache.compatibility(command, "runtime-two"))
            self.assertNotEqual(before, cache.compatibility(command[:-1] + ["262144"], "runtime-one"))
            model.write_bytes(b"weights-two")
            self.assertNotEqual(before, cache.compatibility(command, "runtime-one"))

    def test_all_shards_are_fingerprinted_and_missing_shard_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            first = Path(directory) / "qwen-00001-of-00002.gguf"
            second = first.with_name("qwen-00002-of-00002.gguf")
            first.write_bytes(b"first")
            second.write_bytes(b"second")
            before = cache.compatibility(["/runtime", str(first)], "build")
            second.write_bytes(b"changed")
            self.assertNotEqual(before, cache.compatibility(["/runtime", str(first)], "build"))
            second.unlink()
            with self.assertRaises(FileNotFoundError):
                cache.compatibility(["/runtime", str(first)], "build")

    def test_enforces_private_runtime_and_separate_kv_for_several_slots(self):
        command = [str(Path(__file__).resolve()), "--host", "127.0.0.1", "--port", "{upstream_port}",
                   "--slot-save-path", "{cache_dir}", "--parallel", "1"]
        cache.validate_command(command)
        cache.validate_command(command[:-1] + ["2", "--no-kv-unified"])
        for invalid in [command + ["--parallel", "4"], command[:-1] + ["2"],
                        command[:-1] + ["5", "--no-kv-unified"], command[:-1] + ["2", "--kv-unified"],
                        command[:-1] + ["2", "--no-kv-unified", "-kvu"],
                        command[:-2], [x.replace("127.0.0.1", "0.0.0.0") for x in command]]:
            with self.assertRaises(ValueError):
                cache.validate_command(invalid)

    def test_unload_saves_when_idle_and_any_slot_holds_tokens(self):
        side, conversation = {"id": 0, "is_processing": False, "n_prompt_tokens": 3061}, \
            {"id": 1, "is_processing": False, "n_prompt_tokens": 96467}
        self.assertTrue(cache.saveable([side, conversation]))
        # A slot that never ran omits its count.
        self.assertTrue(cache.saveable([{"id": 0, "is_processing": False}, conversation]))
        self.assertFalse(cache.saveable([side, dict(conversation, is_processing=True)]))
        self.assertFalse(cache.saveable([{"id": 0, "is_processing": False, "n_prompt_tokens": 0},
                                         {"id": 1, "is_processing": False}]))
        self.assertFalse(cache.saveable([]))

    def test_outcomes_are_recorded_per_profile_without_content(self):
        with tempfile.TemporaryDirectory() as directory:
            original = cache.OUTCOMES
            cache.OUTCOMES = Path(directory) / "kv-cache-outcomes"
            try:
                cache.record("qwen4/bot", restore="restored")
                cache.record("qwen4/bot", save="saved")
                cache.record("maintenance", save="saved")
                files = list(cache.OUTCOMES.iterdir())
                self.assertEqual([f.name for f in files], ["qwen4%2Fbot.json"])
                data = json.loads(files[0].read_text())
                self.assertEqual((data["restore"], data["save"]), ("restored", "saved"))
                self.assertEqual(set(data), {"restore", "restore_at_ms", "save", "save_at_ms"})
            finally:
                cache.OUTCOMES = original

    def test_streaming_bytes_and_disconnect_propagate(self):
        upstream = socket.socket()
        upstream.bind(("127.0.0.1", 0))
        upstream.listen()
        received = []
        closed = threading.Event()
        def native():
            with upstream.accept()[0] as connection:
                received.append(connection.recv(4096))
                connection.sendall(b"data: {\"token\":\"hello\"}\n\n")
                connection.settimeout(3)
                if connection.recv(1) == b"":
                    closed.set()
        thread = threading.Thread(target=native)
        thread.start()
        proxy = cache.Proxy(0, upstream.getsockname())
        serve = threading.Thread(target=proxy.serve_forever)
        serve.start()
        try:
            with socket.create_connection(proxy.server_address) as client:
                client.sendall(b"POST /v1/chat/completions HTTP/1.1\r\n\r\n")
                self.assertEqual(client.recv(4096), b"data: {\"token\":\"hello\"}\n\n")
            self.assertTrue(closed.wait(3), "consumer cancellation must close upstream")
            self.assertEqual(received, [b"POST /v1/chat/completions HTTP/1.1\r\n\r\n"])
        finally:
            proxy.shutdown()
            proxy.close_connections()
            proxy.server_close()
            upstream.close()
            thread.join(3)
            serve.join(3)


if __name__ == "__main__":
    unittest.main()
