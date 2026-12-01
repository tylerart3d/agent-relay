"""Opt-in Windows llama-swap adapter that keeps Strata's prompt cache across unloads.

On a normal unload it saves the live conversation and then ends Strata. On the next
load it restores that snapshot before accepting requests. Any cache problem falls
back to an ordinary cold start: caching never makes the model unavailable.

cmdStop must run `strata_cache.py stop --cache-dir DIR --pid ${PID}`. A forced kill
of this process ends Strata too, through a kill-on-close job object.
"""
import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import llama_cache  # noqa: E402  (shared helpers from the llama.cpp adapter)
from llama_cache import emit, file_digest, read_json  # noqa: E402

# Launch-only settings. They cannot change the saved state, and Relay rewrites its
# managed copy of the config, so its path and timestamp must not matter either.
VOLATILE_CONFIG = {"_agentrelay_context_source", "log", "port", "host", "open_browser", "idle_unload_s"}


class Proxy(llama_cache.Proxy):
    # On Windows SO_REUSEADDR would let two processes share the port.
    allow_reuse_address = False


def runtime_hash(engine: str) -> str:
    """Hash the engine fully and sample its sibling libraries and server source."""
    executable = Path(engine).resolve(strict=True)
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
                digest.update(file_digest(shard).encode())
    return digest.hexdigest()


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


def lock_cache(root: Path):
    """Hold the cache for this process, or return None when another one has it."""
    import msvcrt
    handle = (root / "runtime.lock").open("a+b")
    deadline = time.monotonic() + 5
    while True:
        try:
            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            return handle
        except OSError:
            if time.monotonic() > deadline:
                handle.close()
                return None
            time.sleep(0.25)


def run_probe(args, action: str, endpoint: str, fingerprint: str, timeout: float) -> dict:
    result = subprocess.run([args.probe, action, args.cache_dir, endpoint, args.profile, fingerprint, "strata"],
                            capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"cache {action} failed (exit {result.returncode})")
    return json.loads(result.stdout)


def end_tree(child) -> None:
    if child is None or child.poll() is not None:
        return
    subprocess.run(["taskkill", "/T", "/F", "/PID", str(child.pid)], capture_output=True)
    child.wait(timeout=10)


def serve(args) -> int:
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    config_path = validate_command(command)
    own_job()
    root = Path(args.cache_dir)
    cache = fingerprint = None
    try:
        if root.is_symlink():
            raise ValueError("cache directory must not be a link")
        root.mkdir(parents=True, exist_ok=True)
        args.cache_dir = str(root.resolve())
        cache = lock_cache(root)
        if cache is None:
            emit("cache_off", reason="in_use")
        else:
            config = json.loads(Path(config_path).read_text(encoding="utf-8-sig"))
            runtime = runtime_hash(config["exe"])
            if runtime != args.verified_runtime:
                emit("cache_off", reason="runtime_changed", runtime=runtime)
            else:
                fingerprint = compatibility(config, command[1], runtime)
    except Exception as error:
        emit("cache_off", reason=type(error).__name__)
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        port = reserve.getsockname()[1]
    endpoint = f"http://127.0.0.1:{port}"
    native = [x.replace("{upstream_port}", str(port)).replace("{cache_dir}", args.cache_dir) for x in command]
    stop_file = root / f"stop-{os.getpid()}"
    stop_file.unlink(missing_ok=True)
    stopped = threading.Event()

    def start():
        child = subprocess.Popen(native)
        deadline = time.monotonic() + args.startup_timeout
        while time.monotonic() < deadline:
            if stop_file.exists():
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

    child = proxy = None
    restored = False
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
            candidates = []
            try:
                catalog = run_probe(args, "prune", endpoint, fingerprint, 30)
                candidates = [e for e in catalog["snapshots"] if e["ready"] and e["profile"] == args.profile
                              and e["compatibility"] == fingerprint]
                if candidates:
                    began = time.monotonic()
                    result = run_probe(args, "restore-fresh", endpoint, fingerprint, 60)
                    restored = True
                    emit("restored", tokens=result["snapshot"]["tokens"],
                         ms=round((time.monotonic() - began) * 1000))
            except Exception:
                # A partial restore must never serve inference.
                emit("restore_failed_using_cold_start")
                end_tree(child)
                for entry in candidates:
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
        pruned = time.monotonic()
        while not stop_file.exists():
            if child.poll() is not None:
                raise RuntimeError("Strata exited")
            if fingerprint and time.monotonic() - pruned >= 3600:
                pruned = time.monotonic()
                try:
                    run_probe(args, "prune", endpoint, fingerprint, 30)
                except Exception:
                    emit("prune_failed")
            stopped.wait(0.2)
        # Close admission and every open connection before inspecting the slot.
        proxy.shutdown()
        proxy.close_connections()
        proxy.server_close()
        proxy = None
        if fingerprint:
            try:
                slots = read_json(endpoint, "/slots", timeout=1)
                if (len(slots) == 1 and not slots[0]["is_processing"]
                        and slots[0].get("n_prompt_tokens", 0) >= args.min_tokens):
                    began = time.monotonic()
                    result = run_probe(args, "save", endpoint, fingerprint, args.save_timeout)
                    emit("saved", tokens=result["snapshot"]["tokens"], bytes=result["snapshot"]["bytes"],
                         ms=round((time.monotonic() - began) * 1000))
                else:
                    emit("save_skipped_busy_or_short")
            except Exception:
                # The pending write is recovered at the next start, after Strata ends.
                emit("save_failed_or_deadline_exceeded")
        return 0
    finally:
        if proxy:
            proxy.shutdown()
            proxy.close_connections()
            proxy.server_close()
        end_tree(child)
        stop_file.unlink(missing_ok=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(dest="action", required=True)
    run = actions.add_parser("serve")
    run.add_argument("--listen-port", type=int, required=True)
    run.add_argument("--cache-dir", required=True)
    run.add_argument("--profile", required=True)
    run.add_argument("--probe", required=True)
    run.add_argument("--verified-runtime", required=True)
    run.add_argument("--startup-timeout", type=int, default=600)
    run.add_argument("--save-timeout", type=float, default=6)
    # A short side prompt must not replace the snapshot of a long conversation.
    run.add_argument("--min-tokens", type=int, default=4096)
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
    if os.name != "nt":
        parser.error("this adapter is for Windows; use llama_cache.py elsewhere")
    if not 1 <= args.save_timeout <= 7:
        parser.error("save-timeout must be between 1 and 7 seconds (Relay unload deadline)")
    sys.exit(serve(args))


if __name__ == "__main__":
    main()
