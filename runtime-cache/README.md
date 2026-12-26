# Opt-in llama.cpp disk cache adapter

This POSIX adapter supports tested llama.cpp profiles with one to four slots.
It uses Python 3.9+ (standard library only) plus Agent Relay's native retention
helper. It is deployed separately from the tray app. Windows Strata uses
`strata_cache.py`; see [Strata](#strata-windows-and-macos). Read
[the retention contract](../docs/persistent-kv-cache.md) first.

## Installation

1. Stage the normal platform sidecars, then build the helper:
   `cargo build --manifest-path src-tauri/Cargo.toml --release --example kv-cache-probe`.
2. Copy `llama_cache.py` and the helper into a stable, host-local runtime folder.
   Use one private cache directory per machine for all enabled profiles.
3. Run `scripts/test-kv-restart.py` against the exact native build/model/settings
   before enabling. Require substantial prefix reuse after process restart, not
   just a successful save/restore response. Revalidate runtime upgrades.
4. Compute the native runtime approval hash by importing `llama_cache.py` and
   calling `runtime_hash('/absolute/path/to/llama-server')`. It includes sibling
   dylibs. Do not substitute a version string or hash of the Python launcher.
5. Wrap the model's existing command in its source manifest/generator. Preserve
   context, sampling, model/projector paths and TTL. The native command must use
   `--host 127.0.0.1 --port {upstream_port} --parallel N` (1 to 4) and add
   `--slot-save-path {cache_dir}`. With more than one slot, add `--no-kv-unified`
   and multiply `--ctx-size` by the slot count: each slot gets its share. In a
   unified pool llama.cpp empties an idle slot when another starts. Keep `--ctx-size` visible for Relay overrides.

Example (replace illustrative absolute paths and `TESTED_RUNTIME_DIGEST`):

```yaml
models:
  qwen:
    cmd: >-
      /usr/bin/python3 /opt/agentrelay-cache/llama_cache.py
      --listen-port ${PORT} --cache-dir /private/agentrelay-cache
      --profile qwen --probe /opt/agentrelay-cache/kv-cache-probe
      --verified-runtime TESTED_RUNTIME_DIGEST --
      /opt/llama.cpp/llama-server --model /models/qwen.gguf
      --host 127.0.0.1 --port {upstream_port} --ctx-size 131072
      --parallel 1 --slot-save-path {cache_dir}
    proxy: http://127.0.0.1:${PORT}
    ttl: 1800
    cmdStop: /bin/kill -TERM ${PID}
    unloadTimeout: 10
```

`${PORT}` and `${PID}` are llama-swap substitutions. `{upstream_port}` and
`{cache_dir}` are wrapper substitutions. `cmdStop` must signal the wrapper PID
only, so the child can serialize before exiting. The child stays in llama-swap's
process group for forced cleanup. Do not add `--no-slots`.

On unload the wrapper saves the idle slot that holds the most tokens, and a new
process restores it into slot 0. Use two slots when a client sends short side
requests (titles, summaries) between turns of a long conversation: the side
request then takes the other slot, and the long conversation is what gets saved.
Raise `--slot-prompt-similarity` (0.5 works for OpenBot): at the default 0.1 a
short request that shares only the chat template reuses the conversation's slot.
With one slot, whatever ran last is saved. Each save and restore result is
written to `~/.agentrelay/kv-cache-outcomes` and shown in Relay's status.

6. Schedule the following through a user LaunchAgent (`StartInterval: 3600`,
   `RunAtLoad: true`), using a `ProgramArguments` array with absolute paths:

```sh
/usr/bin/python3 /opt/agentrelay-cache/llama_cache.py \
  --maintenance --cache-dir /private/agentrelay-cache \
  --probe /opt/agentrelay-cache/kv-cache-probe
```

Maintenance never starts a model. It exits while the wrapper holds the runtime
lock; the active wrapper prunes hourly itself. Following a crash, recovery refuses
to delete pending writes while the recorded child PID is still alive. Retention
resumes on login/wake; snapshots older than ten unused days cannot be restored.

7. With incoming requests paused, restart llama-swap idle, then verify a normal
   Relay request, unload, automatic reload, and actual cached-token reuse. Leave
   client endpoints and model aliases unchanged.

## Validation

```sh
python -m unittest discover -s runtime-cache -p test_llama_cache.py
cargo test --manifest-path src-tauri/Cargo.toml --lib kv_cache
python runtime-cache/test_lifecycle.py --swap /path/to/llama-swap \
  --probe /absolute/path/to/kv-cache-probe
```

The POSIX lifecycle regression uses the real llama-swap binary and a synthetic
CPU-only server, including llama.cpp's missing fresh-slot token count. It covers
TTL save/reload, streaming across TTL, cancellation, corrupt restore and bounded
manual unload. The real-model restart benchmark requires an available accelerator.

`kv-cache-probe list ROOT http://127.0.0.1:1 PROFILE inspection` inspects the
catalog. Wrapper events report `ready`, `saved`, `restored` or fallback without
prompt content. `restore-fresh`, `recover` and `discard:UUID` are lifecycle-owner
operations: never call them against a populated/live runtime by hand.

## Strata (Windows and macOS)

`strata_cache.py` saves the live Strata conversation on a normal unload and restores
it on the next load, before accepting requests. Copy it, `llama_cache.py`, and the
release `kv-cache-probe.exe` into a stable folder. Get the approval hash with
`python strata_cache.py runtime-hash /path/to/strata.exe`.

```yaml
    cmd: >-
      "PYTHON" "strata_cache.py" serve
      --listen-port ${PORT} --cache-dir "PRIVATE_DIR"
      --profile qwen --probe "kv-cache-probe.exe" --verified-runtime HASH --
      "PYTHON" "server.py" --engine strata --config "CONFIG.json"
      --host 127.0.0.1 --port {upstream_port} --slot-save-path {cache_dir}
    cmdStop: >-
      "PYTHON" "strata_cache.py" stop --cache-dir "PRIVATE_DIR" --pid ${PID}
    unloadTimeout: 10
```

Use absolute paths. Keep exactly one `--config`, so Relay's context control still
works. A changed runtime, a damaged snapshot, or a cache in use by another process
falls back to a cold start. Sessions under 4,096 tokens are not saved
(`--min-tokens`), so a side prompt does not replace a long conversation. A forced
kill of the adapter also ends Strata, through a job object.

Add `--model-id ${MODEL_ID}` so Relay can show whether the last unload saved and the
last load restored (`kv_cache` in `GET /api/v1/status`, `saved` in a lend).

macOS uses the same file with the `strata` launcher. The adapter adds the save
directory to a private copy of the config. When the config's `exe` is a Strata
component, `--engine-root` names the folder of engine versions and `runtime-hash`
takes that folder; a new version turns the cache off until it is approved again.

```yaml
    cmd: >-
      "PYTHON" "strata_cache.py" serve
      --listen-port ${PORT} --cache-dir "PRIVATE_DIR" --model-id ${MODEL_ID}
      --profile qwen --probe "kv-cache-probe" --engine-root "ENGINE_VERSIONS"
      --verified-runtime HASH --
      "/path/to/strata" serve --config "CONFIG.json"
      --host 127.0.0.1 --port {upstream_port}
    cmdStop: /bin/kill -TERM ${PID}
```

Saves and restores need 2,560 MiB free beyond the state on Apple Silicon. The
adapter adds `--session-save-reclaim` so Strata may free its own caches first. A
refused save is reported as `failed`; a refused restore is retried for `--restore-wait`
(45 s, less for a small snapshot), then the model starts cold and the snapshot is kept. `--restore-timeout`
(60 s) bounds one attempt.

```text
KV_CACHE_PROBE=/path/to/kv-cache-probe.exe python runtime-cache/test_strata_cache.py
```

When the model is shared with a client whose requests replace the conversation (recall
on the bots' model), add `--snapshot-idle 3`. The adapter then also saves a
conversation once it has been idle for three seconds, and an unload after a short
request keeps that snapshot. Raise `--min-tokens` above the other client's usual
prompt size, because the newest saved conversation is the one restored. Each save
writes the whole state, about 1 GB at 64K tokens.

Strata may set its free-memory floor for Qwen4 from the PC's RAM (8,192 MiB on 96 GB) and
then refuse restores with the model loaded. `--conversation-cache-min-free-mib 2560`
in the config's `args` sets the engine's own default instead.

## llama.cpp on Windows

`llama_disk.py` uses llama-server's own disk prompt cache (`--cache-disk`, experimental,
tested with b13689). llama-server writes every conversation it holds when it stops
cleanly, and a later request loads the one that matches, so more than one conversation
survives an unload. llama-swap ends Windows processes by force; the adapter sends
Ctrl+Break and waits instead. It needs no probe, runtime hash or slot settings.

```yaml
    cmd: >-
      "PYTHON" "llama_disk.py" serve --cache-dir "PRIVATE_DIR" --model-id ${MODEL_ID} --
      "llama-server.exe" --model "MODEL.gguf" --host 127.0.0.1 --port ${PORT}
      --cache-ram 4096 --cache-disk {cache_dir} --cache-disk-max-size 20000
    cmdStop: >-
      "PYTHON" "llama_disk.py" stop --cache-dir "PRIVATE_DIR" --pid ${PID}
    unloadTimeout: 25
```

- Copy `llama_cache.py` and `strata_cache.py` beside it.
- `--cache-ram` must be larger than the largest conversation. llama-server skips a
  bigger one with only a log line, and nothing is saved.
- Use a directory of its own per profile. `--cache-disk-max-size` (MiB) is required;
  the oldest files go first. Files not written for ten days are removed at load.
- On macOS llama-swap already stops llama-server with SIGTERM, so `--cache-disk`
  needs no adapter there. Create the directory first, with mode 700. Linux should
  behave the same; it is not tested.

For Strata's dsv41 engine (DeepSeek), add `--dsv41-slots-gb 20` before `--` and give
Strata's normal server command after it. The adapter sets the engine's slot variables,
and Strata tells the engine to quit on the same stop signal. The variables are
undocumented, so check them again after a Strata update.

```text
python runtime-cache/test_llama_disk.py
```

## Rollback and limits

Pause requests and unload normally, restore the original native model command,
remove `cmdStop`/`unloadTimeout` overrides and the source manifest's cache settings,
then restart llama-swap idle. Boot out the exact cache-maintenance LaunchAgent.
Cache deletion is safe only after its wrapper and native child have both stopped.

The store retains at most three ready/pending snapshots total, one latest ready
snapshot per profile. Saving is best effort within seven seconds. Force-kill,
disk failure, active inference or oversized saves may require a cold restart.
Restoring a prefix does not load model weights, supply conversation history, or
make unrelated prompts faster. Changed contexts/configurations do not reuse an
incompatible snapshot. Runtime changes require a fresh capability benchmark.
