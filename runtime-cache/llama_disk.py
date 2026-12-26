"""Opt-in Windows llama-swap adapter that lets llama-server write its disk prompt cache.

llama-server's `--cache-disk` saves its conversations when it shuts down cleanly and
loads the matching one back after a restart. llama-swap ends a Windows process by
force, which loses them. This adapter asks llama-server to stop first.

cmdStop must run `llama_disk.py stop --cache-dir DIR --pid ${PID}`. A forced kill of
this process ends llama-server too, through a kill-on-close job object.

With `--dsv41-slots-gb N` the command is Strata's server with its dsv41 (DeepSeek)
engine instead. That engine writes its conversation slots when it is told to quit,
which the same stop signal leads to.

llama-swap talks to the server directly. Each load and unload writes its outcome,
and nothing else, for Agent Relay to show.
"""
import argparse
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from llama_cache import emit, flag_value  # noqa: E402
import strata_cache  # noqa: E402  (shared Windows helpers)


def validate_command(command: list, cache_dir: str, slots_gb: int = 0) -> None:
    if not command or not Path(command[0]).is_absolute():
        raise ValueError("An absolute server path is required after --")
    if flag_value(command, "--host") != "127.0.0.1":
        raise ValueError("Native command must contain exactly --host 127.0.0.1")
    if Path(cache_dir).is_symlink():
        raise ValueError("Cache directory must not be a link")
    if slots_gb:
        return
    if flag_value(command, "--cache-disk") != "{cache_dir}":
        raise ValueError("Native command must contain exactly --cache-disk {cache_dir}")
    if not (flag_value(command, "--cache-disk-max-size") or "").isdigit():
        raise ValueError("Native command must limit --cache-disk-max-size (MiB)")


def slot_environment(root: Path, slots_gb: int, days: float) -> dict:
    """Strata 0.2.43's own names for the dsv41 engine's slots. They are undocumented."""
    return {"STRATA_DS4_SLOT_DIR": str(root), "STRATA_DS4_SLOT_GB": str(slots_gb),
            "STRATA_DS4_SLOT_DAYS": str(max(1, round(days))),
            "STRATA_DS4_SLOT_KEEP": "4", "STRATA_DS4_SLOT_MIN": "4096"}


def files(root: Path) -> list:
    return [path for pattern in ("*.cache", "slot-*.bin", "slot-*.meta") for path in root.glob(pattern)]


def entries(root: Path) -> dict:
    found = {}
    for path in files(root):
        try:
            stat = path.stat()
            found[path.name] = (stat.st_size, stat.st_mtime_ns)
        except OSError:
            pass
    return found


def prune(root: Path, days: float) -> None:
    """Remove conversations not written for `days`. Only while no server runs."""
    limit = time.time() - days * 86400
    for path in files(root):
        try:
            if path.stat().st_mtime < limit:
                path.unlink()
        except OSError:
            pass


def ensure_console() -> None:
    """A stop signal needs a console shared with llama-server; make a hidden one."""
    import ctypes
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    if kernel.GetConsoleCP():
        return
    if kernel.AllocConsole():
        kernel.GetConsoleWindow.restype = ctypes.c_void_p
        window = kernel.GetConsoleWindow()
        if window:
            ctypes.WinDLL("user32").ShowWindow(ctypes.c_void_p(window), 0)


def serve(args) -> int:
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    validate_command(command, args.cache_dir, args.dsv41_slots_gb)
    root = Path(args.cache_dir)
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    root = root.resolve()
    prune(root, args.max_age_days)
    strata_cache.own_job()
    ensure_console()
    stop_file = root / f"stop-{os.getpid()}"
    stop_file.unlink(missing_ok=True)
    before = entries(root)
    environment = dict(os.environ)
    if args.dsv41_slots_gb:
        environment.update(slot_environment(root, args.dsv41_slots_gb, args.max_age_days))
    child = subprocess.Popen([part.replace("{cache_dir}", str(root)) for part in command], env=environment,
                             creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
    try:
        while not stop_file.exists():
            if child.poll() is not None:
                return child.returncode or 1
            time.sleep(0.2)
        began = time.monotonic()
        # The server writes its conversations, then exits.
        child.send_signal(signal.CTRL_BREAK_EVENT)
        try:
            child.wait(args.stop_timeout)
        except subprocess.TimeoutExpired:
            emit("save_failed_or_deadline_exceeded")
            strata_cache.record(args.model_id, save="failed")
            return 0
        after = entries(root)
        saved = any(before.get(name) != entry for name, entry in after.items())
        emit("saved" if saved else "nothing_new_to_save", files=len(after),
             ms=round((time.monotonic() - began) * 1000))
        strata_cache.record(args.model_id, save="saved" if saved else "kept" if after else "skipped")
        return 0
    finally:
        strata_cache.end_tree(child)
        stop_file.unlink(missing_ok=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(dest="action", required=True)
    run = actions.add_parser("serve")
    run.add_argument("--cache-dir", required=True)
    # llama-swap's model id (${MODEL_ID}); names the outcome Relay reports.
    run.add_argument("--model-id")
    run.add_argument("--max-age-days", type=float, default=10)
    run.add_argument("--stop-timeout", type=float, default=20)
    run.add_argument("--dsv41-slots-gb", type=int, default=0)
    run.add_argument("command", nargs=argparse.REMAINDER)
    end = actions.add_parser("stop")
    end.add_argument("--cache-dir", required=True)
    end.add_argument("--pid", type=int, required=True)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("This adapter is for Windows; other systems stop llama-server with SIGTERM")
    if args.action == "stop":
        (Path(args.cache_dir) / f"stop-{args.pid}").touch()
        return
    sys.exit(serve(args))


if __name__ == "__main__":
    main()
