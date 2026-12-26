"""Opt-in llama-swap adapter for Windows and macOS that keeps Strata's prompt cache across unloads.

On a normal unload it saves the live conversation and then ends Strata. On the next
load it restores that snapshot before accepting requests. Any cache problem falls
back to an ordinary cold start: caching never makes the model unavailable.

cmdStop must run `strata_cache.py stop --cache-dir DIR --pid ${PID}`. A forced kill
of this process ends Strata too, on Windows through a kill-on-close job object. On
macOS cmdStop may also send SIGTERM; Strata stays in llama-swap's process group.

Each load and unload writes its outcome, and nothing else, for Agent Relay to show.
"""
import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.parse

sys.path.insert(0, str(Path(__file__).resolve().parent))
import llama_cache  # noqa: E402  (shared helpers from the llama.cpp adapter)
from llama_cache import emit, file_digest, read_json  # noqa: E402

# Launch-only settings. They cannot change the saved state, and Relay rewrites its
# managed copy of the config, so its path and timestamp must not matter either.
VOLATILE_CONFIG = {"_agentrelay_context_source", "log", "port", "host", "open_browser", "idle_unload_s"}


class Proxy(llama_cache.Proxy):
    # On Windows SO_REUSEADDR would let two processes share the port. On macOS a
    # quick reload needs it: the old connections keep the port in TIME_WAIT.
    allow_reuse_address = os.name != "nt"


def runtime_hash(engine: str) -> str:
    """Hash the engine fully and sample its sibling libraries and server source."""
    executable = Path(engine).resolve(strict=True)
    if executable.is_dir():
        # A component tree: a new engine version changes the identity.
        digest = hashlib.sha256()
        for item in sorted(p for p in executable.rglob("*") if p.is_file()):
            digest.update(str(item.relative_to(executable)).encode())
            digest.update(file_digest(item, full=True).encode())
        return digest.hexdigest()
    digest = hashlib.sha256(file_digest(executable, full=True).encode())
    for library in sorted(executable.parent.glob("*.dll")):
        digest.update(library.name.encode())
        digest.update(file_digest(library).encode())
    return digest.hexdigest()


def tree_digest(directory: Path) -> str:
    entries = [(str(p.relative_to(directory)), p.stat().st_size, p.stat().st_mtime_ns)
               for p in sorted(directory.rglob("*")) if p.is_file()]
    return hashlib.sha256(json.dumps(entries).encode()).hexdigest()


def compatibility(config: dict, server: str, runtime: str) -> str:
    stable = {k: v for k, v in config.items() if k not in VOLATILE_CONFIG}
    digest = hashlib.sha256(json.dumps(stable, sort_keys=True, ensure_ascii=False).encode())
    digest.update(runtime.encode())
    digest.update(file_digest(Path(server), full=True).encode())
    paths = list(config.get("args", [])) + [v for v in (config.get("vision") or {}).values() if isinstance(v, str)]
    for argument in sorted({a for a in paths if isinstance(a, str) and os.path.isabs(a)}):
        path = Path(argument)
        if path.is_dir():
            digest.update(tree_digest(path).encode())
        elif path.is_file():
            match = re.match(r"^(.*)-\d{5}-of-(\d{5})\.gguf$", path.name)
            shards = [path] if not match else [
                path.with_name(f"{match[1]}-{n:05d}-of-{match[2]}.gguf") for n in range(1, int(match[2]) + 1)]
            for shard in shards:
                digest.update(str(shard).encode())
                # A shard removed after a derived file was built from it (the run
                # names only the other) counts as absent rather than stopping the cache.
                digest.update(file_digest(shard).encode() if shard.is_file() else b"absent")
    return digest.hexdigest()


OUTCOMES = Path.home() / ".agentrelay" / "kv-cache-outcomes"


def record(model, **fields) -> None:
    """Merge fixed outcome words and times into this model's file. Best effort."""
    if not model:
        return
    try:
        OUTCOMES.mkdir(mode=0o700, parents=True, exist_ok=True)
        path = OUTCOMES / (urllib.parse.quote(model, safe="-._~") + ".json")
        try:
            current = json.loads(path.read_text())
        except (OSError, ValueError):
            current = {}
        now = int(time.time() * 1000)
        for name, value in fields.items():
            current[name], current[name + "_at_ms"] = value, now
        temporary = path.with_suffix(f".{os.getpid()}.tmp")
        temporary.write_text(json.dumps(current))
        os.replace(temporary, path)
    except OSError:
        pass


def validate_posix_command(command: list) -> str:
    """Return the config path of an exact loopback `strata serve` command."""
    if len(command) < 2 or not Path(command[0]).is_absolute() or command[1] != "serve":
        raise ValueError("An absolute strata path and serve are required after --")
    for flag, expected in [("--host", "127.0.0.1"), ("--port", "{upstream_port}")]:
        positions = [i for i, arg in enumerate(command) if arg == flag]
        if len(positions) != 1 or command[positions[0] + 1:positions[0] + 2] != [expected]:
            raise ValueError(f"Native command must contain exactly {flag} {expected}")
    positions = [i for i, arg in enumerate(command) if arg == "--config"]
    if (len(positions) != 1 or positions[0] + 1 >= len(command)
            or any(x in command for x in ("--parallel", "--batch", "--slot-save-path"))):
        raise ValueError("Native command must contain exactly one --config and one slot")
    return command[positions[0] + 1]


def validate_command(command: list) -> str:
    """Return the config path of an exact single-slot loopback Strata command."""
    if len(command) < 2 or not all(Path(part).is_absolute() for part in command[:2]):
        raise ValueError("Absolute python and server.py paths are required after --")
    for flag, expected in [("--engine", "strata"), ("--host", "127.0.0.1"), ("--port", "{upstream_port}"),
                           ("--slot-save-path", "{cache_dir}")]:
        positions = [i for i, arg in enumerate(command) if arg == flag]
        if len(positions) != 1 or command[positions[0] + 1:positions[0] + 2] != [expected]:
            raise ValueError(f"Native command must contain exactly {flag} {expected}")
    if "--parallel" in command or "--batch" in command:
        raise ValueError("Strata saves only single-slot sessions")
    positions = [i for i, arg in enumerate(command) if arg == "--config"]
    if len(positions) != 1:
        raise ValueError("Native command must contain exactly one --config")
    return command[positions[0] + 1]


def own_job() -> None:
    """Put this process in a job that kills every child when this process ends."""
    from ctypes import wintypes

    class Basic(ctypes.Structure):
        _fields_ = [("PerProcessUserTimeLimit", ctypes.c_int64), ("PerJobUserTimeLimit", ctypes.c_int64),
                    ("LimitFlags", wintypes.DWORD), ("MinimumWorkingSetSize", ctypes.c_size_t),
                    ("MaximumWorkingSetSize", ctypes.c_size_t), ("ActiveProcessLimit", wintypes.DWORD),
                    ("Affinity", ctypes.c_size_t), ("PriorityClass", wintypes.DWORD),
                    ("SchedulingClass", wintypes.DWORD)]

    class Extended(ctypes.Structure):
        _fields_ = [("Basic", Basic), ("IoInfo", ctypes.c_uint64 * 6), ("ProcessMemoryLimit", ctypes.c_size_t),
                    ("JobMemoryLimit", ctypes.c_size_t), ("PeakProcessMemoryUsed", ctypes.c_size_t),
                    ("PeakJobMemoryUsed", ctypes.c_size_t)]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateJobObjectW.restype = wintypes.HANDLE
    kernel.GetCurrentProcess.restype = wintypes.HANDLE
    kernel.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
    kernel.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    job = kernel.CreateJobObjectW(None, None)
    limits = Extended()
    limits.Basic.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    if (not job or not kernel.SetInformationJobObject(job, 9, ctypes.byref(limits), ctypes.sizeof(limits))
            or not kernel.AssignProcessToJobObject(job, kernel.GetCurrentProcess())):
        raise OSError(ctypes.get_last_error(), "could not create the Strata job object")
    # The handle stays open for this process's lifetime.


def previous_alive(root: Path) -> bool:
    """A server left by a killed adapter (POSIX has no kill-on-close job)."""
    try:
        os.kill(int((root / "strata.pid").read_text()), 0)
    except (OSError, ValueError):
        return False
    return True


def lock_cache(root: Path):
    """Hold the cache for this process, or return None when another one has it."""
    if os.name == "nt":
        import msvcrt
    else:
        import fcntl
    handle = (root / "runtime.lock").open("a+b")
    deadline = time.monotonic() + 5
    while True:
        try:
            if os.name == "nt":
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                if previous_alive(root):
                    handle.close()
                    return None
            return handle
        except OSError:
            if time.monotonic() > deadline:
                handle.close()
                return None
            time.sleep(0.25)


class NoRoom(Exception):
    """A restore Strata refused for now, before reading anything."""


def run_probe(args, action: str, endpoint: str, fingerprint: str, timeout: float) -> dict:
    result = subprocess.run([args.probe, action, args.cache_dir, endpoint, args.profile, fingerprint, "strata"],
                            capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        # Strata refuses before touching anything when memory is short.
        if action == "restore-fresh" and "HTTP 503" in result.stderr:
            raise NoRoom
        raise RuntimeError(f"cache {action} failed (exit {result.returncode})")
    return json.loads(result.stdout)


def end_tree(child) -> None:
    if child is None or child.poll() is not None:
        return
    if os.name != "nt":
        # Strata ends its own engine on SIGTERM.
        llama_cache.terminate(child)
        return
    subprocess.run(["taskkill", "/T", "/F", "/PID", str(child.pid)], capture_output=True)
    child.wait(timeout=10)


def serve(args) -> int:
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    windows = os.name == "nt"
    config_path = validate_command(command) if windows else validate_posix_command(command)
    stopped = threading.Event()
    if windows:
        own_job()
    else:
        signal.signal(signal.SIGTERM, lambda *_: stopped.set())
        signal.signal(signal.SIGINT, lambda *_: stopped.set())
    root = Path(args.cache_dir)
    cache = fingerprint = None
    try:
        if root.is_symlink():
            raise ValueError("cache directory must not be a link")
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        args.cache_dir = str(root.resolve())
        cache = lock_cache(root)
        if cache is None:
            emit("cache_off", reason="in_use")
        else:
            config = json.loads(Path(config_path).read_text(encoding="utf-8-sig"))
            runtime = runtime_hash(args.engine_root or config["exe"])
            if runtime != args.verified_runtime:
                emit("cache_off", reason="runtime_changed", runtime=runtime)
            else:
                server = command[1] if windows else str(Path(command[0]).resolve(strict=True))
                fingerprint = compatibility(config, server, runtime)
    except Exception as error:
        emit("cache_off", reason=type(error).__name__)
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        port = reserve.getsockname()[1]
    endpoint = f"http://127.0.0.1:{port}"
    native = [x.replace("{upstream_port}", str(port)).replace("{cache_dir}", args.cache_dir) for x in command]
    if fingerprint and not windows:
        # `strata serve` takes the save directory from its config only.
        derived = root / "launch-config.json"
        # The save runs at unload, so Strata may give up its own caches to reach the
        # free-memory floor, which stays in force.
        engine_args = list(config.get("args", []))
        if "--session-save-reclaim" not in engine_args:
            engine_args.append("--session-save-reclaim")
        derived.write_text(json.dumps({**config, "args": engine_args, "slot_save_path": args.cache_dir}))
        native[native.index("--config") + 1] = str(derived)
    stop_file = root / f"stop-{os.getpid()}"
    stop_file.unlink(missing_ok=True)

    def stopping():
        return stopped.is_set() or stop_file.exists()

    def start():
        child = subprocess.Popen(native)
        if cache and not windows:
            (root / "strata.pid").write_text(str(child.pid))
        deadline = time.monotonic() + args.startup_timeout
        while time.monotonic() < deadline:
            if stopping():
                end_tree(child)
                return None
            if child.poll() is not None:
                raise RuntimeError("Strata exited during startup")
            try:
                read_json(endpoint, "/health")
                return child
            except (OSError, ValueError):
                time.sleep(0.2)
        end_tree(child)
        raise TimeoutError("Strata did not become ready")

    def save():
        """Save the live conversation if it is idle and long enough; None when it is not."""
        slots = read_json(endpoint, "/slots", timeout=1)
        if (len(slots) != 1 or slots[0]["is_processing"]
                or (slots[0].get("n_prompt_tokens") or 0) < args.min_tokens):
            return None
        began = time.monotonic()
        snapshot = run_probe(args, "save", endpoint, fingerprint, args.save_timeout)["snapshot"]
        emit("saved", tokens=snapshot["tokens"], bytes=snapshot["bytes"],
             ms=round((time.monotonic() - began) * 1000))
        return snapshot

    child = proxy = None
    candidates = []
    restored = False
    # Tokens last seen in an idle slot and since when; whether this run saved one.
    seen, idle_since, saved_live = 0, 0.0, False
    watch = args.snapshot_idle > 0
    try:
        if fingerprint:
            try:
                # The held lock proves no earlier Strata can still be writing here.
                run_probe(args, "recover", endpoint, fingerprint, 30)
            except Exception:
                emit("cache_off", reason="catalog")
                fingerprint = None
        child = start()
        if child is None:
            return 0
        if fingerprint:
            try:
                catalog = run_probe(args, "prune", endpoint, fingerprint, 30)
                candidates = [e for e in catalog["snapshots"] if e["ready"] and e["profile"] == args.profile
                              and e["compatibility"] == fingerprint]
                if candidates:
                    began = time.monotonic()
                    # Never wait longer than the snapshot could save (500 tokens/s).
                    wait = min(args.restore_wait, max(e["tokens"] for e in candidates) / 500)
                    while True:
                        try:
                            result = run_probe(args, "restore-fresh", endpoint, fingerprint, args.restore_timeout)
                            break
                        except NoRoom:
                            # The previous model's memory can take a while to return.
                            if (time.monotonic() - began >= wait or stopping()
                                    or child.poll() is not None):
                                raise
                            stopped.wait(1)
                    restored = True
                    record(args.model_id, restore="restored")
                    emit("restored", tokens=result["snapshot"]["tokens"],
                         ms=round((time.monotonic() - began) * 1000))
            except Exception as error:
                # A partial restore must never serve inference.
                emit("restore_failed_using_cold_start")
                record(args.model_id, restore="failed")
                end_tree(child)
                # A snapshot that only lacked memory is still good.
                for entry in [] if isinstance(error, NoRoom) else candidates:
                    try:
                        run_probe(args, "discard:" + entry["id"], endpoint, fingerprint, 30)
                    except Exception:
                        fingerprint = None
                child = start()
                if child is None:
                    return 0
        proxy = Proxy(args.listen_port, ("127.0.0.1", port))
        threading.Thread(target=proxy.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
        emit("ready", restored=restored, cache=bool(fingerprint))
        if not fingerprint:
            record(args.model_id, restore="off")
        elif not candidates:
            record(args.model_id, restore="none")
        pruned = polled = time.monotonic()
        while not stopping():
            if child.poll() is not None:
                raise RuntimeError("Strata exited")
            if fingerprint and time.monotonic() - pruned >= 3600:
                pruned = time.monotonic()
                try:
                    run_probe(args, "prune", endpoint, fingerprint, 30)
                except Exception:
                    emit("prune_failed")
            if fingerprint and watch and time.monotonic() - polled >= 1:
                polled = time.monotonic()
                try:
                    slots = read_json(endpoint, "/slots", timeout=1)
                    idle = len(slots) == 1 and not slots[0]["is_processing"]
                    tokens = (slots[0].get("n_prompt_tokens") or 0) if idle else 0
                except Exception:
                    tokens = 0
                if tokens < args.min_tokens or tokens != seen:
                    seen, idle_since = tokens, polled
                elif polled - idle_since >= args.snapshot_idle:
                    # Another client's short request would replace this conversation, and
                    # unload saves only what is live. Strata clears its count on a save,
                    # so each conversation state is written once.
                    try:
                        saved_live = save() is not None or saved_live
                        seen = 0
                    except Exception:
                        # A pending write can only be recovered after Strata ends.
                        emit("live_save_failed")
                        watch = False
            stopped.wait(0.2)
        # Close admission and every open connection before inspecting the slot.
        proxy.shutdown()
        proxy.close_connections()
        proxy.server_close()
        proxy = None
        if fingerprint:
            try:
                if save():
                    record(args.model_id, save="saved")
                else:
                    emit("save_skipped_busy_or_short")
                    # Nothing was asked since a restore: that snapshot is still current.
                    slots = read_json(endpoint, "/slots", timeout=1)
                    untouched = (restored and len(slots) == 1 and not slots[0]["is_processing"]
                                 and not slots[0].get("n_prompt_tokens", 0))
                    record(args.model_id, save="kept" if untouched or saved_live else "skipped")
            except Exception:
                # The pending write is recovered at the next start, after Strata ends.
                emit("save_failed_or_deadline_exceeded")
                record(args.model_id, save="failed")
        else:
            record(args.model_id, save="off")
        return 0
    finally:
        if proxy:
            proxy.shutdown()
            proxy.close_connections()
            proxy.server_close()
        end_tree(child)
        stop_file.unlink(missing_ok=True)
        if cache and not windows and (child is None or child.poll() is not None):
            (root / "strata.pid").unlink(missing_ok=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(dest="action", required=True)
    run = actions.add_parser("serve")
    run.add_argument("--listen-port", type=int, required=True)
    run.add_argument("--cache-dir", required=True)
    run.add_argument("--profile", required=True)
    run.add_argument("--probe", required=True)
    run.add_argument("--verified-runtime", required=True)
    # llama-swap's model id (${MODEL_ID}); names the outcome Relay reports.
    run.add_argument("--model-id")
    # For a config whose exe is a Strata component: the folder of its versions.
    run.add_argument("--engine-root")
    run.add_argument("--restore-timeout", type=float, default=60)
    # How long a restore refused for lack of memory is retried.
    run.add_argument("--restore-wait", type=float, default=45)
    run.add_argument("--startup-timeout", type=int, default=600)
    run.add_argument("--save-timeout", type=float, default=6)
    # A short side prompt must not replace the snapshot of a long conversation.
    run.add_argument("--min-tokens", type=int, default=4096)
    # Also save a conversation once it has been idle this many seconds (0: only at
    # unload). For a model shared with a client whose requests replace it.
    run.add_argument("--snapshot-idle", type=float, default=0)
    run.add_argument("command", nargs=argparse.REMAINDER)
    end = actions.add_parser("stop")
    end.add_argument("--cache-dir", required=True)
    end.add_argument("--pid", type=int, required=True)
    digest = actions.add_parser("runtime-hash")
    digest.add_argument("engine")
    args = parser.parse_args()
    if args.action == "runtime-hash":
        print(runtime_hash(args.engine))
        return
    if args.action == "stop":
        Path(args.cache_dir).mkdir(parents=True, exist_ok=True)
        (Path(args.cache_dir) / f"stop-{args.pid}").touch()
        return
    if not 1 <= args.save_timeout <= 7:
        parser.error("save-timeout must be between 1 and 7 seconds (Relay unload deadline)")
    sys.exit(serve(args))


if __name__ == "__main__":
    main()
