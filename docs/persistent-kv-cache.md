# Persistent Qwen context cache

Status: **opt-in macOS and Windows runtime adapters**. The cache core is shared Rust code;
`runtime-cache/llama_cache.py` integrates a capability-tested llama.cpp profile
with llama-swap. It is installed separately from the tray app, so enabling it
does not require a new app installer or changes to harness routes. Windows
Strata uses `runtime-cache/strata_cache.py`; its benchmark is recorded below.

## Retention contract

- At most **three snapshots total per host**, shared across profiles; one latest
  completed snapshot per profile in this first iteration. Pending writes also
  consume a slot. A fourth reservation evicts the least recently used eligible
  snapshot before writing. Prefer preserving the profile being replaced until
  its new save succeeds.
- Expire after **ten days without successful use**. A new snapshot starts its
  lifetime at save time; a verified restore refreshes it. Listing, failed restore
  attempts and maintenance do not. Cleanup runs before operations and hourly
  through the wrapper or a user LaunchAgent. Expired snapshots cannot be restored;
  files are removed on the next maintenance run (after wake if the host slept).
- Store files in a private, host-local cache directory, outside repositories and
  telemetry. These files contain conversation state, including token IDs.
- An OS lock allows one catalog owner. UUID filenames, SQLite publication and
  exact file-size checks keep partial writes out of the usable catalog. Do not
  delete a pending file after an HTTP timeout: native serialization may still be
  running. Recover pending/orphan files only after confirming runtime shutdown.
- Match the model, projector/draft, runtime build and effective state-affecting
  settings. A display name or profile ID alone is insufficient. Never assume
  llama.cpp and Strata formats, quantizations or machines are interchangeable.

## Runtime findings

llama.cpp exposes `--slot-save-path` and `POST /slots/0?action=save|restore`.
Hybrid/recurrent models also need their context checkpoints. Upstream
[PR 26004](https://github.com/ggml-org/llama.cpp/pull/26004) addresses that path.
The inspected M1 source checkout does not include the checkpoint appendix, but
the installed **b11756 / d80619397** binary does. Its real process-restart test
passed with checkpoint reuse. Neither source inspection nor a successful
restore response alone certifies a deployed binary.

The local Strata source implements the same HTTP operations with its own session
format. It includes recurrent state and draft state. The installed Windows
binary contains that feature's markers, but this is not a functional result.
The initial isolated Qwen test could not start because other GPU applications
left insufficient VRAM. The user deferred GPU testing until the accelerator is
free. No WORKSTATION model was started or changed during the M1 rollout.

## Integration boundary

`kv_cache.rs` owns retention; `kv_cache_runtime.rs` owns bounded administrative
HTTP and save/restore validation. The native `kv-cache-probe` executable exposes
these to the POSIX wrapper. The wrapper owns one child and an exclusive runtime
lease; it binds its public loopback socket only after optional restoration.
Inference still passes through llama-swap, then a raw TCP bridge, preserving SSE,
cancellation and llama-swap's idle timer/in-flight accounting.

`cmdStop: /bin/kill -TERM ${PID}` signals only the wrapper. It closes admission,
saves a populated idle slot, then terminates its exact child. Save has a maximum
seven-second deadline; `unloadTimeout: 10` lets llama-swap force cleanup if needed.
Busy slots, force termination and timeouts may skip saving. Interrupted writes
remain pending until runtime death is verified. No shutdown depends on Relay's
tray process being alive.

The runtime executable and sibling dylibs are fully hashed. Command-line state,
all model shards, projector/draft/template files, file size and modification time
contribute to the compatibility digest. Large files use first/last MiB samples;
models must be immutable, not silently edited while preserving timestamps.
Changing context or other launch settings causes a miss. Changing the runtime
requires revalidation and updating its approved hash before launch.

A refused or partial restore kills the fresh child, discards the unusable snapshot
and starts clean before exposing inference. llama.cpp can omit `n_prompt_tokens`
until its first generation, even after a restore. The wrapper explicitly uses
`restore-fresh` only for a new child with no admitted requests. That path verifies
the native restore's filename, slot and token count plus post-restore idle state;
generic `restore` refuses an unknown token count. Known occupied/busy slots are
always refused. Real prefix reuse is separately required by the benchmark.

See [adapter installation and rollback](../runtime-cache/README.md). Keep the
wrapper configuration in the host's source model manifest/generator. Do not rely
on a one-off edit of generated YAML. Cache UI controls
are still future work.

The cache cannot remove the first-ever prefill, accelerate an unrelated prompt,
or eliminate model-weight loading. Memory is released after serialization and
unload. Exact sampled output across restarts is not a promised invariant.

## Reproducible capability test

Build the diagnostic runner (normal sidecar staging prerequisites apply):

```sh
cargo build --manifest-path src-tauri/Cargo.toml --example kv-cache-probe
python scripts/test-kv-restart.py /private/benchmark-spec.json --report /private/result.json
```

The untracked spec contains `endpoint` (unused `http://127.0.0.1:PORT`), `model`,
`cwd`, `cache_dir`, `argv` (the native runtime command, with `{cache_dir}` used
for `--slot-save-path`), and optionally `probe_binary` (the built diagnostic
runner). Use the runner to exercise the real retention core. Its compatibility
argument is a benchmark-only key; production needs the full fingerprint above.
An optional `image_path` pointing to a synthetic PNG repeats the same image in
all three requests, testing multimodal prefix reuse without recording image or
answer content in the report. Report cached text separately from image work:
restoring a slot does not guarantee that the vision encoder skips the image.

The script starts its own process, generates a synthetic common prefix, measures
cold and warm requests, saves state, terminates only its own process tree,
starts a fresh process, restores, and sends a different continuation. Passing
requires nonzero warm reuse and restored reuse of at least 90% of the warm
baseline. It records token counts, timings, native save/restore results and PIDs;
HTTP success and fast restore alone do not count. Logs and snapshots stay private.

After that passes, repeat at representative long-context lengths, then test
streaming, cancellation, a short TTL, a request crossing the TTL boundary,
restart failure, disk full, changed configuration and stale/corrupt snapshots.
No GPU test is run automatically as part of ordinary unit tests.

## Validation so far

- Windows: 210 library tests pass, including 15 new retention/slot tests;
  diagnostic example builds; all-target Clippy and formatting pass.
- M1 macOS: the same cache tests and real llama-swap lifecycle regression cover
  save-on-TTL, request duration exceeding TTL, cancellation, corrupt-cache cold
  fallback and missing fresh-slot metadata.
- Live Strata restart benchmark: passed on WORKSTATION (see below).
- M1 Qwen, 128K context, synthetic 2,728-token prompt: cold request **34.910 s**,
  resident warm request **0.416 s**, request after native restart/restore
  **0.926 s**, reusing **2,712 tokens**. These timings exclude model-weight loading.
  The **556,135,132-byte** snapshot included three recurrent checkpoints; save
  took **198 ms**, restore **288 ms**. The capability test disabled the runtime's
  RAM prompt cache to ensure disk restore was responsible for reuse.
- Production Relay path on M1: manual unload saved the snapshot in **1.579 s**;
  the next request automatically loaded a different native PID, restored **2,712
  cached tokens**, and replied in **9.348 s including model startup**. The snapshot
  use timestamp advanced, Qwen remained loaded, and client configuration was
  byte-for-byte unchanged. Hourly maintenance is enabled independently of the tray.
- Longer real conversations can produce much larger snapshots and exceed the
  bounded save deadline; those unloads fall back to cold startup. Long-context
  latency/disk-full acceptance and a cache-status/clear-cache UI remain follow-up
  work. No GPU test runs automatically in the ordinary unit-test suite.

### OpenBot vision profile — 2026-11-07

The M1's dedicated single-slot 128K OpenBot vision profile now uses the tested
cache wrapper. The source manifest carries its cache settings and 1,024-token
checkpoint spacing. Other profiles, client routes, and the production
**1,800-second idle timeout** are preserved. Retention remains three snapshots
per host and ten unused days; WORKSTATION Strata was not enabled at that time.

- Text-only input on this vision-capable profile: 11,173 prompt tokens took
  **80.631 s** cold, **0.320 s** resident warm, and **0.356 s** after a native
  process restart and restore. Both warm requests reused **11,157 tokens**.
  The saved state was 655,099,072 bytes. These timings exclude weight loading.
- Synthetic image input: 3,754 prompt tokens took **35.780 s** cold,
  **20.305 s** resident warm, and **20.149 s** after restart/restore. Both warm
  runs reused **2,712 text-prefix tokens** and reprocessed the image portion.
  The snapshot was 415,595,904 bytes. This is prefix reuse, not cached vision
  encoder output or evidence that arbitrary long image histories fit a deadline.
- Live Relay lifecycle with a temporary five-second TTL: streaming image
  requests ran **38.854 s** cold and **19.950 s** warm without being unloaded
  mid-request. The host unloaded after **6.650 s** idle, including serialization
  and shutdown. The next request cold-loaded the model, restored **2,712 cached
  tokens**, and completed in **24.569 s**, including startup. Each request had
  answer content, `finish_reason: stop`, and the final SSE completion marker.
  The production 1,800-second timeout was restored after the test.

### Windows Strata - 2026-11-30

Strata 0.2.15, Qwen3.8 Flash Next IQ3_S, 256K context, RTX 4080, about 101,200
tokens of public text. `/slots` reports only the last prompt's tokens and clears
them after a save or restore, so the core uses `HttpSlotBackend::strata`: a save
must hold at least the prompt, and only a fresh process may restore.

- Save **1.4 s**, 1.7 GB. Restore **0.9-1.4 s**. Model load **29 s**, warm or not.
- First token after a restore: **0.5 s** for the next turn, **0.6 s** with the last
  reply rewritten, **0.2 s** for a repeat. Without a restore: **26.8 s**.
- Strata saves **one checkpoint**, at the end of the last prompt, whatever memory
  is free. A request that differs inside the last user message, or rewinds to an
  earlier turn, reuses nothing and reads the whole prompt again.
- Only the live conversation is saved. Parked conversations are lost on unload.
- Another context size, a truncated file and a flipped byte are refused.
- Through Relay: unload with save 1.9-3.4 s, Chandra load and one page 4.1-7.6 s,
  Chandra unload 0.8 s, next turn 30.8 s including load and restore.

On an M1 Max with 64 GB, the same test (Strata 0.2.23, Q2_0) was limited by memory.
Saves and restores need 2,560 MiB free beyond the state. Saves were refused with
218-399 MiB missing, and one restore waited 132 s. Loading took 10-16 s warm, and
a prompt without a restore took 443 s.

The adapter also runs on macOS (`strata serve` command form). On the M1 Max with a
7,462-token prompt (2026-12-01), the first save was refused 188 MiB under the floor.
With `--session-save-reclaim`, which the adapter now adds on macOS, the save
succeeded: lend 6.6 s including it, next turn after a Chandra request 16.1 s with
7,464 tokens reused, against 52.8 s without a snapshot. At 29,964 tokens
the save took 1.5 s and the next turn 16.1 s with 29,966 reused. At 104,016 tokens
(418 s to read) the save was refused for memory, so the next turn read it all again.
A restore right after another unload can also be refused; the adapter waits and
retries, and keeps the snapshot. A save refused after Strata's own retries is not
repeated. Each outcome is reported in Relay's status.

Strata 0.2.28 (engine 0.1.73) on the M1 Max changed the engine hash, so the
wrapper reported `cache_off runtime_changed` until it was approved again
(2026-12-05). Re-verified through Relay with the host idle: a 9,097-token chat
read cold in 31.9 s; unload saved a 366 MB snapshot; after reload the same chat
plus one turn (9,125 tokens) restored with 9,092 tokens reused in 2.0 s.

Qwen4 35B-A3B for the bots (2026-12-06), through Relay with a synthetic
104,979-token chat, both hosts idle:

- WORKSTATION, Strata 0.2.26 UD-IQ3_XXS: cold first token 44.8 s including
  load; unload saved 104,980 tokens (1.49 GB) in 1.8 s; reload restored in
  0.8 s and the next turn's first token came at 20.5 s including load.
- M1 Max, llama.cpp b13024 UD-Q4_K_XL with MTP (`llama_cache.py`): cold first
  token 291.4 s; unload saved 104,981 tokens (3.26 GB, checkpoints and draft
  state included) within a 2 s unload; reload restored them and the next turn's
  first token came at 5.1 s. The llama.cpp save has no free-memory floor, so the
  113K-token thread that Strata Q2_0 could not save fits here.

The run's PLE table is shard 2 of a two-shard GGUF whose shard 1 was removed
after the trunk file was built from it. The compatibility fingerprint counts a
missing sibling shard as absent instead of turning the cache off.

### OpenBot side requests evict the conversation - 2026-12-08

On the M1 bot profile (one slot, 900 s TTL), OpenBot follows each burst of turns
with a short request of 2,600 to 3,100 tokens. It replaced the 90K+ conversation
in the slot. llama.cpp's RAM prompt cache brought the conversation back while the
model stayed loaded, but unload saved the slot, so the snapshot held the side
request (3,061 tokens on 12-07). After reloads, 69K to 77K prompts were read from
scratch: first token 181 to 203 s.

The adapter now accepts up to four slots with `--no-kv-unified` and saves the
idle slot holding the most tokens; restore always targets slot 0 of a fresh
process. Live on the M1: with a unified KV pool, the conversation's idle slot
reported 0 tokens once the side request started in the other slot, and at the
default 0.1 prompt similarity the side request reused the conversation's slot.
With separate KV and `--slot-prompt-similarity 0.5`, a 12.6K-token conversation
stayed in slot 0 while the side request used slot 1, and the next turn read in
1.6 s instead of 27 s.
Strata still requires one slot. The llama.cpp adapter now reports save and
restore outcomes to Relay's status, as the Strata adapter does.

### Every new profile keeps its conversation - 2026-12-26

A new chat profile should save its conversation on unload. Use what its engine offers:

| Engine | Method |
| --- | --- |
| Strata main engine (Qwen3.8, Qwen4) | `strata_cache.py` |
| llama.cpp with `--cache-disk`, Windows | `llama_disk.py` |
| llama.cpp with `--cache-disk`, macOS | The flags alone, no adapter |
| llama.cpp without it, macOS | `llama_cache.py` |
| Strata `dsv41` (DeepSeek V4.1), Windows | `llama_disk.py --dsv41-slots-gb` |
| Strata `nemochonk` (Mistral 5 Nano, 0.1.94) | None found; it keeps conversations in RAM only |

Before enabling a profile, check cached tokens in a request after a real unload and
load. A successful save alone proves nothing.

What broke on WORKSTATION's shared Qwen4 (one slot):

- recall_text requests, mostly under 4,096 tokens, replaced the bots' conversations, so
  unloads reported `skipped`. `--snapshot-idle` saves a conversation while it is live.
- Strata 0.2.31 kept 8,192 MiB free and refused a restore for 45 s with about 4,000 MiB
  available. See the README for the setting.

`llama_disk.py`, tested under llama-swap v282 with llama.cpp b13689 and a 0.6B model on
the CPU: two 2,800-token conversations and a short request, then an unload. Both files
were written in 0.6 s. After the reload each next turn read 3 tokens and reused 2,800.
With `--cache-ram` below the conversation's size nothing was saved.

`--cache-disk` alone, tested on the M1 through Relay with Mistral 5 Nano and llama.cpp
b13692: after an unload and load, the next turn of a 21,000-token conversation read 11
tokens in 0.3 s. The first read had taken 91 s. Its file was 456 MB and the unload took
0.9 s. File sizes at 6,300 and 21,000 tokens suggest about 1.7 GB for a full 128K.

Tested on WORKSTATION through Relay: a first turn, a second turn, a short request from
another client, an unload, a load, then the next turn.

| Model | Conversation | Next turn after the reload | Saved file |
| --- | --- | --- | --- |
| Qwen4, Strata, `--snapshot-idle 3` | 22,537 tokens | read 21 tokens, 0.5 s | 423 MB |
| Hy4.1, llama.cpp b13689 | 18,547 tokens | read 25 tokens, 10.9 s (first turn 44 s) | 239 MB |
| DeepSeek V4.1, Strata 0.2.43 | 12,653 tokens | read 14 tokens | 23 MB |

The DeepSeek engine keeps slots in RAM and writes them only when it is told to quit. A
forced kill loses them. Without `STRATA_DS4_SLOT_KEEP` it keeps none.

Relay waits up to 25 seconds for an unload, so a large save does not report a failure.

Disk caching addresses unload/reload overhead. It does not remove single-slot
queueing, an unrelated conversation's prefill, or OpenBot's five-minute agent
silence limit; see [OpenBot timeout findings](openbot.md).
