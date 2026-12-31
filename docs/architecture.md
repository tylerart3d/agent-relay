# Agent Relay Architecture

CPU embedding-only profiles can run alongside chat/vision using an isolated
persistent llama-swap group. Normal model switches preserve them; explicit
host-wide unload/stop still clears them. See [CPU embeddings](embeddings.md).

Voice workloads use a dedicated WebSocket path rather than chat-completion
adapters. See [Voice runtime](voice-runtime.md) for NVIDIA/MLX protocols,
the microphone UI, session cancellation, and idle-TTL guarantees.

## Goals and boundaries

Agent Relay provides a tray-driven control plane over Tailscale-connected computers. From any online host, the user can inspect inference profiles and start, stop, or clear workloads on another host. Models and inference engines are installed outside this application; it never downloads, copies, or deletes them. The deployed v1 text protocol remains supported while the capability-based adapter contract in [runtime-adapters.md](runtime-adapters.md) adds Ollama, vLLM, and ComfyUI.

`Agent Relay` is the product name and `agent-relay` is the repository/package name.
This identity intentionally starts with fresh application storage and harness
configuration; no compatibility layer for earlier product identities is maintained.

## Per-host application

### Codex CLI connector

The Codex launcher writes only the `model_providers.agentrelay` provider in the
user's Codex configuration, preserving cloud defaults, credentials, and approval
settings. It launches `codex -c model=agentrelay -c model_provider=agentrelay`.
Explicit launch overrides avoid differences between Codex profile formats.
The provider uses the Responses API at `/clients/codex/v1`, with no OpenAI login
required by Relay. The stable `agentrelay` model resolves to the currently selected
Codex target on every request; changes affect subsequent requests, not an active
generation. The selected runtime must implement the Responses API, including
streaming and tool calls; Chat Completions compatibility alone is insufficient.
This connector launches Codex locally, not a remotely controlled Codex session.
For Codex Responses requests, Relay consolidates system/developer text into the
leading instructions field to accommodate templates that reject later system
messages. User and tool messages retain their roles and ordering. Basic shell
tool execution is verified; namespaced MCP tools remain runtime-dependent.
Codex launches receive the selected profile's context size and an 80% compaction
threshold. Existing sessions retain their launch-time context settings.
Each launch also writes a local `codex-model-catalog.json` and passes it as an
explicit catalog override. The catalog describes the Relay alias and its context
window without importing cloud-model marketing text or unsupported capabilities.
It conservatively advertises text input; native vision and namespaced tools still
require separate end-to-end runtime validation.

### CLI project folders

Each CLI's launch menu has a native folder picker and up to eight recent local
folders, preselected with the last choice. Selections are stored per harness in this installation's webview storage, not
sent to peers or telemetry. Both direct launch and model-selection launch pass
the folder to the terminal; missing or relative directories are rejected.
Home is the explicit default. Remote project browsing is not implemented.

Every installation runs the same Tauri application with four Rust-side responsibilities:

1. **Supervisor** starts the bundled, pinned `llama-swap` service as an independent process when no compatible listener exists, or adopts the existing listener after a tray restart or upgrade. Release builds enforce one Agent Relay process; the user may register or remove the native login entry from Settings. `llama-swap` starts idle; no profile is preloaded.
2. **Peer API** reports host health, profile inventory, loaded model, runtime, request activity, memory, throughput, uptime, and recent errors. It accepts load, unload, cancel, and restart commands.
3. **Fleet proxy** exposes a general local OpenAI-compatible `/v1` endpoint plus client-scoped Pinned and Auto routes. It maintains the cached fleet catalog and streams requests to the selected host without buffering or SSE re-encoding. The same loopback listener exposes a small `/api/v1` management surface used by the packaged `agentrelayctl` agent CLI.
4. **Tray UI** is the command surface. Left- or right-click opens the same frameless, app-rendered fleet popup; selecting a host opens a second adjacent fly-out window with that node's profiles and lifecycle actions. Its Settings panel persists System, Light, or Dark appearance per host, toggles the native OS login entry, and configures detected harnesses on any online peer. The separate compact, read-only status window opens from the popup. The popup docks at a fixed spot, not at the pointer: on Windows the tray corner of the work area, 12 px from the taskbar edge (whichever edge the taskbar is on); on macOS just under the menu-bar icon. It grows away from that edge. Windows 11 rounds, borders and shadows the frameless windows natively (the content stays square so no transparent corner can show); macOS uses true window transparency (`macOSPrivateApi`) with CSS rounding. Errors from the popup and fly-out appear in a third frameless **notice** window beside the popup, one keyed notice per source, kept until dismissed or until the source clears it, so an error never covers or reflows the controls. Closing a window or quitting Agent Relay leaves the inference service and loaded model running. The per-machine controls are: **On/Off**, which pauses the machine (new work and loads are refused, running requests finish, the model stays loaded); **Unload**, which frees the model's memory immediately and cancels any running request (from the tray and status window there is no confirmation; the CLI and peers still need an explicit force); and **Restart service**, a recovery action for a stuck `llama-swap`. Stopping `llama-swap` remains a CLI operation (`agentrelayctl service stop`).

Each node also owns a bounded SQLite telemetry store. Generation observers send
privacy-safe timing and token metadata through a nonblocking queue, so database
writes never gate response streaming. Detailed events roll into hourly and daily
totals; prompt text, response text, project paths, and conversation identifiers
are excluded. The status window reads recent summaries locally. Prometheus text
metrics are available on loopback and the Tailscale-bound peer API for optional
Grafana collection. See [telemetry.md](telemetry.md).

No separate coordinator is required. Each app derives its network view from the Tailscale peer inventory and keeps manual `fleet.json` entries as authoritative overrides. Online addresses are probed for the Agent Relay protocol marker; verified nodes are cached in `discovered-hosts.json`, so an offline laptop remains visible. Peers communicate over their Tailscale addresses. A configured peer name that matches a tailnet host name or MagicDNS name is resolved to that peer's Tailscale IPv4 from the same inventory, refreshed with each discovery scan, instead of through system DNS: system DNS can return a LAN address for the same name (for example when the command-line tailscaled cannot take over the macOS resolver), and the peer API does not listen there. IP literals and names outside the tailnet are used as configured. Agent Relay does not modify Tailscale configuration. The peer transport uses no additional application credentials because the network is private and single-user, and the peer API only binds to the Tailscale interface.

The peer contract is served on port `38473`: `GET /api/v1/status` reports state and the `agent-relay-peer-v1` marker, `POST /api/v1/control/load` and `POST /api/v1/control/unload` perform host-local lifecycle actions, `GET /api/v1/harnesses` and `POST /api/v1/harness/configure` manage local client connections, `GET /api/v1/harness/opencode/sessions` returns a read-only inventory of root OpenCode conversations, and `/api/v1/harness/{hermes|opencode|pi}/deliver` runs a native harness session on that peer. At startup, the app obtains its interface address from `tailscale ip -4` and binds directly to that Tailscale IPv4 address. Discovery checks `TAILSCALE_CLI_PATH`, the inherited `PATH`, standard installed locations, and the CLI bundled in the macOS app; it forces the bundled app executable into CLI mode. If discovery or binding fails while Tailscale is still starting, Fleet reports the error and retries every five seconds. Binding health is included in the local fleet snapshot instead of failing silently. Peer failures retain the last known catalog and last-seen time while marking the host offline. A status check that only times out does not count at first: an online peer keeps its state for 10 seconds of timed-out checks, because a machine under full load (a render, a long prompt) can take longer than `request_timeout_ms` to answer. A refused connection or a wrong answer marks it offline at once.

The supervised llama-swap endpoint is loopback-only on port `38474`, and the stable client endpoint is loopback-only on port `38475`. Port `38475` also serves fleet-wide status and lifecycle commands under `/api/v1`; these management routes are never bound to Tailscale directly. Remote inference and control are delegated through the existing Tailscale-bound peer API. Agent Relay creates an empty no-preload configuration with a 1,800-second idle TTL unless `fleet.json` names another relative or absolute profile file. When llama-swap expires a model, the next inventory poll clears the loaded model, the tray shows the host as **Idle**, and the profile remains selectable for reload. The pinned service version is reported in peer status. Agent Relay launches the service with detached standard streams and a separate process group so tray replacement cannot terminate a loaded model. Explicit stop and restart controls still cancel, unload, and terminate the verified listener.

The native harness delivery API remains available independently of the removed
Photon gateway. Its on-demand OpenCode runner is loopback-only on port `38476`;
delivery calls create or resume a native session in the specified project.
Inventory access is read-only. Pi delivery uses noninteractive JSON mode and a
deterministic session UUID. Deliveries are serialized on each harness host and
do not copy or relocate repository files. Auto routing selects inference models;
it does not attach to, transfer, or archive harness conversations.

## Auto and host admission (v2)

See [Auto routing](auto-routing.md) for configuration and compatibility rules.
Policy belongs to the initiating Relay instance; machine availability belongs to
and persists on the target host. A shared ordered approval list can be overridden
per client. Existing clients default to Manual (`pinned`). Auto can cold-start on
idle hosts. It never evicts a model in use. A model that Auto itself loaded counts as
free once it has served nothing for five minutes (`AUTO_SWAP_IDLE`). Any other loaded
model may be replaced after 60 seconds (`SWAP_IDLE_AFTER`), only when no other machine
can take the request without unloading one, so an agent pausing between steps keeps its
model. See [Replacing an idle model](auto-routing.md#replacing-an-idle-model-2220). Target-side lifecycle locks serialize readiness and
active-request registration. Off refuses every new request, named or Auto;
only loads by hand still work. Off cancels no stream; it unloads the machine's models
once admitted work finishes. Switching back On, or loading a chat model there by hand,
cancels that release. A harness launched from Relay in
Auto starts loading its first eligible model at launch, under the same rules.

Context admission uses two text-token estimates rather than the UTF-8 byte upper
bound. The high estimate counts three ASCII characters per token, a token per
non-ASCII byte, tool-schema and framing overhead, requested output, and an image
allowance; models whose context holds it are preferred. The low estimate counts
five ASCII characters and four non-ASCII bytes per token, with no output
reservation; a model whose context is below it is refused. A model between the
two is tried after every model that fits fully, largest context first, and its
runtime decides. When no approved model can take a request and one was refused for
its size, Relay answers HTTP 400 `context_length_exceeded` in OpenAI's wording, which agent
clients such as OpenCode treat as overflow and answer by compacting. Inline PNG,
JPEG, GIF, and WebP images count one token per 28x28 pixels (64 to 16,384) read
from their headers; remote or unreadable images reserve 16,384 tokens. It also
enforces the client's configured minimum capacity. The runtime remains the final
authority on actual tokenization; Relay does not replay context failures. Empty
candidate sets return bounded per-model exclusion reasons without request content.

The peer status advertises `available` and `routing_version: 3`. Auto requires
version 3 at both ends: `control/reserve-auto` returns a model-bound single-use
reservation after readiness; inference consumes it through
`X-AgentRelay-Reservation`. `control/release-auto` releases unused tickets.
Destination-owned leases account for pinned work and native slot activity,
preventing concurrent origin Relays from overbooking a host. Runtime slot limits
remain authoritative. CPU embedding services use a separate resource pool.
Only preflight failures may try another host; inference is never replayed.

Free loaded capacity precedes idle cold starts and busy resident models. A
bounded 30-second admission queue exposes aggregate client counts to the tray
and `/api/v1/routing/waiting`. Optional `X-AgentRelay-Session` hints provide
bounded, expiring, in-memory conversation affinity and are stripped before
forwarding. No session identifiers enter telemetry. Responses still include
`X-AgentRelay-Model` and `X-AgentRelay-Route-Mode`. Response bytes remain streamed
unchanged: Relay does not invent assistant tokens to reset a harness watchdog.

Routing client names are the built-in harnesses plus clients defined only under
`routing.clients` in `fleet.json` (2.8.0). Config-defined clients are Auto-only,
limited to 32 names of 1-32 lowercase letters, digits or underscores, and carry no
launch integration. The bound keeps the client label in route telemetry finite.
See [Auto routing](auto-routing.md#clients-defined-in-fleetjson-280).

Temperature is locked to the model profile's default unless the client policy sets
`allow_request_temperature` (2.9.0): then the request's value, else the policy's
`temperature`, else the profile default, clamped to the profile's min/max. Direct
`/v1` requests stay locked. The applied value is echoed in `x-agentrelay-temperature`.

## Manual mode (machine selection)

Manual mode (stored as `pinned` for compatibility) routes a harness to a machine,
not to a model. Each machine has one **selected model**: the last chat model a
user loaded there explicitly, from a host menu, a route or launch menu, a peer's
`control/load`, or `agentrelayctl load`. The machine saves it in its own
`fleet.json` (`selected_model_id`) and advertises it in peer status, so every
Relay sees the same choice. It survives idle unloads. Auto preparation, direct
`host/model` requests, and manual requests load models without changing it, so
API traffic such as OCR never moves a machine's selection.

A harness's saved `host/model` route names its machine. A manual request uses
that machine's selected model, falling back to the saved profile when the
machine reports no selection (an older peer, or nothing loaded yet). It loads
the selection with a non-forced load when nothing else is loaded. It never
replaces a different loaded foreground model; it returns
`manual_model_unavailable` (HTTP 409) naming both models. CPU services such as
embeddings do not occupy the machine. An offline machine refuses manual
work, and so does an Off machine. A pinned machine uses its pinned model instead of
the selected one; see [Pinned machines](auto-routing.md#pinned-machines-2200). The host menu marks each machine's selection **Selected**.
Changing it affects every Manual harness on that machine; harness context
windows written at connect time are not rewritten until the harness is routed
again.

## Profiles and routing

Profiles are displayed as a flat, host-first list. Runtime variants remain distinct. Text model IDs use `<host>/<profile>`, for example `gpu-host/coding-vllm` or `studio/reasoning-mlx`. Every profile advertises its workload kind, capabilities, lifecycle adapter, and resource pool. Hermes and OpenCode only see compatible text profiles; ComfyUI workflow profiles use a separate queue-oriented route.

`GET /v1/models` returns the cached union of compatible text profiles. The client-scoped `/clients/hermes/v1/models` and `/clients/opencode/v1/models` endpoints return one virtual `agentrelay` model and any configured [model names](auto-routing.md#model-names-2200). Agent Relay resolves that alias through the initiating machine's saved route; Pinned routes fail explicitly when their target is unavailable. Auto routes use the approved-model policy described in [Auto routing](auto-routing.md).

The proxy removes the host qualifier and forwards text inference through
llama-swap's normal model-dispatch endpoint, retaining the rewritten local
profile ID in the request body. It never sends Relay inference directly to the
child server URL reported by `/running`, nor through the generic `/upstream`
passthrough: only normal dispatch calls the process `ServeHTTP` path that owns
the per-model in-flight guard and last-use timestamp used by idle TTL expiry.
Consequently, a streaming request cannot be unloaded at the TTL boundary, and
the idle countdown begins only after that request completes. A cold start begun
for an inference request runs in its own task that holds the lifecycle lock, so
a client that gives up mid-start (OpenCode's provider timeout is five minutes)
no longer aborts a slow start halfway: the model finishes loading for the retry,
or idle TTL unloads it. llama-swap's `healthCheckTimeout` still bounds the start. Non-OpenAI workflow
paths such as ComfyUI continue to use the model-qualified passthrough. Streaming
bodies pass through both proxies without buffering or SSE re-encoding,
preserving connection backpressure and cancellation propagation. Release
measurements compare direct `llama-swap`, local-proxy, and
remote-over-Tailscale latency and throughput.

Memory telemetry samples every five seconds. NVIDIA hosts publish framebuffer usage from `nvidia-smi`; Apple Silicon hosts publish unified-memory usage from the operating system. Other hosts fall back to system RAM. The streaming proxy observes runtime timing metadata without altering response bytes; when a runtime omits timings, it estimates throughput from OpenAI usage totals and elapsed request time. Peer status carries both the latest request rate and the sum of completed requests whose generation windows overlapped, allowing the UI to report aggregate throughput and concurrency without extra inference or GPU polling. Throughput history clears when the loaded profile changes.

## Lifecycle and conflicts

Each host may have zero or one loaded profile. Different hosts may run models concurrently. Loading onto an idle host happens immediately. If a host is actively generating, the initiating machine asks whether to cancel and force the switch. Confirmation terminates the active stream, unloads the current profile, verifies memory release, then loads the requested profile; there is no grace countdown.

Agent Relay consumes adapter in-flight state and retains cancellation IDs only in memory. A normal control request returns a conflict while any request is active. A forced request cancels those IDs, explicitly unloads the current profile, then applies the requested operation. Loading always unloads a different profile in the same resource pool first.

The styled primary tray popup stacks one row per host and opens from either tray button. Selecting a row opens an adjacent profile submenu showing current state, available profiles, and unload action; the local node also exposes start or restart for `llama-swap`. Offline nodes and their cached profiles remain visible but disabled. The popup has three sections. **Machines** lists the hosts with their On/Off switches and an **Unload all** action (immediate). **Routes** has one line each for OpenCode, Hermes, OpenBot, and VS Code. **Launch** has one line per CLI (OpenCode, Hermes, Codex, Claude Code, Copilot, Pi); a line opens that CLI's launch menu and never launches by itself. Each harness line shows its Auto status (last assigned model or queued requests) or its pinned model. Opening a route line shows **Auto** first, then one row per machine with that machine's selected model; choosing a row applies Manual mode on that machine at once. Each machine row has **Change model**, which lists the machine's compatible models; picking one makes it the machine's selection and routes the harness there, and the list warns when other Manual harnesses use that machine. A launch menu has the same machine list, then the project folder, then the thinking level, then a **Launch** button. Choices in a launch menu are only selected until Launch is pressed; they start from the CLI's saved route, last folder, and saved level. Launch saves the mode and thinking level in one routing update and launches. Choosing a machine loads its selected model first with a non-forced load, so a busy host returns an error instead of cancelling work, and nothing is saved or launched. OpenCode's app and CLI share one routing policy because they share one configuration file. This menu is the only place that switches a harness between Auto and a pinned model; Settings › Auto routing shows the mode and edits approved models, minimum context, ordering, and concurrency. The parent and submenu dismiss together when focus leaves both windows. Settings always opens collapsed on a new tray invocation. The header has refresh; the footer opens Agent Relay Status. A debounced content watcher detects profile configuration changes; `llama-swap` reloads them itself (`--watch-config`), so Relay only refreshes its inventory and redraws, without a prompt or restart.

## Client integration

Hermes uses its `custom` provider pointed at `/clients/hermes/v1` with `agentrelay` as its only model. Choosing a running model from **Route Hermes** changes the private route and publishes a short-lived intent on a loopback-only bridge. A supported Hermes Desktop runtime plugin sends that intent to one pinned, recently focused Hermes window and acknowledges only after it verifies a fresh draft with the virtual model; deferred and error acknowledgements remain distinguishable from success. Existing chats remain attached to the model they started with. Agent Relay installs and hot-updates this plugin under the local Hermes `desktop-plugins/agent-relay/` directory without patching Hermes core. Browser access to the bridge is limited to packaged-app and loopback origins.

A harness's context window follows the routed model: a pinned route uses the
profile's configured `context_length`, and an Auto launch uses the policy's
minimum context, the smallest window Auto will route to. The value is saved in
`fleet.json`; Hermes receives `model.context_length`, while OpenCode receives
`limit.context` metadata for every Fleet-owned model. There is no separate
client context setting, and connecting never reloads a model to change its
context.

OpenCode uses `/clients/opencode/v1`; its managed `agentrelay` provider contains only the `agentrelay` model and the root default remains `agentrelay/agentrelay`. Choosing a running model afterward changes only Agent Relay's saved target, so later switches do not require a configuration rewrite or app restart. The GUI connector uses Desktop's embedded backend and does not require a separate CLI installation. Connecting restarts Desktop after saving its model selection and restores Relay-managed tabs to the local backend; unrelated remote tabs are preserved. CLI launch and channel-delivery API services remain separate integrations. Configuration discovery respects `OPENCODE_CONFIG`, then the standard cross-platform `~/.config/opencode/opencode.json(c)` location; an explicit fleet setting can override it. Existing files receive a sibling rollback backup before modification, and integration health is included in the fleet snapshot. OpenNotebook integration is deferred and is expected to remain local to its host.

Profiles that advertise a fixed context length, such as llama.cpp, can still be
rewritten and reloaded with a different launch-time context by the peer load
and reload contract (`context_window`). Agent Relay starts llama-swap with configuration watching and
automatically restarts an older adopted control service if it does not observe
the update. Fixed per-profile choices are also persisted in `fleet.json` and
reapplied when a generated llama-swap configuration changes. Managed command
rewrites recognize `--ctx-size`, `-c`, and `LLAMA_ARG_CTX_SIZE`. Dynamic-context
runtimes such as MLX and MTPLX retain their native launch commands while the
client receives the configured limit. An active request prevents an automatic
reload unless the user explicitly confirms a force switch.

Inference controls follow each profile's declared adapter. For Qwen-style
`llama_cpp` profiles, **Off** omits `reasoning_effort`, disables thinking through
`chat_template_kwargs.enable_thinking`, and sets the thinking budget to zero;
the proxy never assumes that the model-specific effort name `none` is valid.
The `strata` adapter instead maps Off to `none`, supports Low/Medium/High,
and sends its budget as `reasoning_budget_tokens` (zero means unlimited).
Profiles advertise supported efforts, budget bounds, and defaults through
`metadata.inference_controls`; these controls are not inferred from model names.

The thinking level is chosen per harness, not per model, because Auto routing
changes the model under a harness. The applied effort is, in order: the effort
the request carries (`reasoning_effort`, `reasoning.effort`, or
`enable_thinking: false`, which means off); the harness's saved level
(`routing.clients.<client>.reasoning_effort`, set in the harness menu or with
`agentrelayctl inference`); the profile's `default_effort`. That effort is then
mapped to the nearest level in the profile's `efforts`, ties going up, so a
harness menu (Off, Low, Medium, High, Extra high) reaches every model's levels
(High is xhigh on Flash Next). The Strata adapter sends xhigh as xhigh, which only
reaches it when the profile lists xhigh, as Qwen4's do. Toggle models turn any graded level
into on; a model that cannot disable thinking maps off to its lowest level. The
mapped level replaces the client's effort and the response carries it in
`x-agentrelay-reasoning`.

The reasoning-token limit is fixed per mapped level: a profile may list
`effort_budgets` (for example `{low: 2048, medium: 8192, xhigh: 16384}`);
otherwise minimal is 512, low 2048, medium 8192, and high 16384 tokens, clipped
to the profile's `budget_min` and `budget_max`, while xhigh and max are
unlimited (`-1`, or `0` for Strata) and `on` uses `default_budget`. The limit
replaces any limit the client sent. Qwen4 profiles follow Qwen's model card:
levels off, low, high and xhigh, default low, and `effort_budgets` of `0`
(Strata) or `-1` (llama.cpp) at every level, so no level is cut short. A
request's own `max_tokens` still bounds reasoning plus answer. Temperature is part of the profile
(`temperature.default`) and replaces any client temperature; older
`min`/`max`/`step` fields are ignored. Per-model efforts saved by earlier
versions are no longer read.

## Platform and packaging

The shared stack is Tauri 2, Rust, React, and TypeScript. Windows x64 and macOS Apple Silicon receive separate artifacts from the same source tree. The pinned `llama-swap` executable and the first-party `agentrelayctl` agent CLI are packaged as platform-specific Tauri sidecars; inference runtimes and model files remain external. macOS releases will require signing and notarization before routine distribution.

## Live harness route actions

Hermes Desktop, OpenCode, and OpenBot expose **Disconnect route** in their
route menus; choosing a model again reroutes. Disconnect clears the persisted and in-memory selection without
unloading the model, modifying conversations, or removing the virtual provider.
Subsequent requests to the client endpoint return `409 route_not_selected`;
already-dispatched requests continue on their original target.

GPU placement and batch sizes remain host-profile settings, not controls in
this UI. `agentrelayctl reload` restarts the routed model with its own profile
context. Reload validates the displayed route, rejects a host now serving a different
model, and runs under the host's lifecycle lock. Active work returns a conflict
until the user explicitly chooses Force reload. Restarting the shared model can
affect other harnesses. The peer endpoint `POST /api/v1/control/reload` accepts
the load-request schema; both peers must support it (0.22.0+). Older peers fail
without falling back to a destructive unload/load sequence.

## Worker profile behavior

The optional `workers/adaface` CPU service exposes face-crop embeddings for Bokeh
through this worker route. It requires externally installed AdaFace IR18 weights
and source. It accepts aligned crops only and never stores image or embedding
content. See its README for the versioned API and input limits.

The optional `workers/d1` service answers text decision questions (`/v1/systemone`)
with Liquid AI's d1-2B on Apple Silicon. It is an independent worker in its own
resource pool, refuses media inputs, and never stores or logs request content. See
its [README](../workers/d1/README.md).

The loopback `POST /api/v1/manage` endpoint is the typed CLI bridge for harness
setup/routing, saved generation controls, explicit reload/disconnect, local CLI
launch, and local service lifecycle. It reuses application validation and conflict
handling, never exposes arbitrary UI commands, and has no availability override.

`kind: worker` marks a llama-swap profile as a supervised HTTP service rather than a
language model (capability `http_service`). llama-swap still launches, health-checks, and
TTL-unloads it. Workers never appear in `/v1/models` and are never text-client targets.
The fleet proxy exposes them at `/api/worker/{host_id}/{model_id}/{path}` and the peer API
at `/api/v1/worker/{model_id}/{path}`; only `GET health` and `GET|POST v1/<segment>/...`
pass, bodies are streamed, WebSocket upgrades are refused.

A worker in its own `resource_pool` (anything other than `default`) is an independent
service, like an isolated embedding service: it runs alongside the host's one foreground
model and never blocks Auto, background OCR admission, or the idle-foreground release.
Its llama-swap profile must sit in a non-exclusive group so loading it never evicts the
foreground model. A worker in the default pool shares the machine's memory with the text
model: each replaces the other, never while a request is running, and a worker request
waits up to 5 minutes for running replies. Relay loads a worker by requesting its `GET /health` through llama-swap,
since a worker need not serve `/v1/models` (whisper.cpp's server does not). A worker whose metadata lists `text_to_speech` or `speech_to_text`
also serves the client voice route `/clients/<client>/voice/v1/` with `GET models`,
`GET audio/voices`, `GET audio/speech/voices`, `POST audio/speech` and
`POST audio/transcriptions`. Relay forwards each to the local machine's speech worker
first, else the first online, switched-on peer that has one, through the worker proxy.
This is the address for OpenBot's OpenAI-compatible "Voice server" setting
(`http://127.0.0.1:38475/clients/openbot/voice/v1`). `WorkloadKind` also gained an
`Unknown` fallback (`#[serde(other)]`) so peers keep decoding status from newer builds.

## Local inference capacity

`GET /api/v1/models/{model_id}/capacity` on the loopback fleet proxy reports
sanitized live llama.cpp slot counts and per-slot context without loading a
model or refreshing its idle timer. Only this monitoring lookup reads the
backend directly; inference remains on llama-swap's tracked dispatch path.
Opt-in `context_slots` metadata keeps context controls expressed per request
while rewriting the total launch context for fixed parallel slots. See
[concurrent document transcription](vision-batching.md).

## OpenBot client route

OpenBot has an independent persisted route at `/clients/openbot/v1`, with the
stable model alias `agentrelay`. It uses native custom-provider configuration;
Hermes and standalone OpenCode selections are unchanged. The shared streaming
proxy retains cancellation, cold loading, and llama-swap idle tracking. See
[OpenBot setup and validation](openbot.md).

## Persistent inference state

The opt-in persistence core in `kv_cache.rs` and `kv_cache_runtime.rs` retains at
most three snapshots per host and expires them after ten unused days. On tested
macOS llama.cpp profiles, `runtime-cache/llama_cache.py` saves through llama-swap's
`cmdStop` lifecycle and restores before admitting requests. A raw TCP bridge
preserves streaming; inference still traverses llama-swap so TTL measures actual
idle time. A failed restore restarts the native child cleanly. An exclusive
runtime lease and hourly user maintenance job protect recovery and retention.
On Windows, `strata_cache.py` does this for Strata, and `llama_disk.py` stops
llama-server cleanly so its own disk prompt cache is written. Relay allows an unload
25 seconds for the save.
See [the cache contract and runtime validation](persistent-kv-cache.md) before
enabling a runtime. Cache payloads are private local data, never telemetry.

### Background reclaim admission

Since 2.3.0, serving hosts advertise opt-in background profiles (`priority:
background` metadata or local reclaim settings) and aggregate state with routing
protocol 4. A destination-owned guard closes admission before draining Relay
leases and native llama.cpp slots. After 90 seconds it cancels only the background
profile, unloads it, and verifies removal before starting the foreground model.
Availability and GPU policy are rechecked under the lifecycle lock. Independent
CPU/Metal embedding pools remain untouched. New background requests receive 503
`host_reclaimed` or `host_occupied` with Retry-After and remain blocked until the
foreground model's actual unload. Already-streaming cancellation ends with a
stream error, never a fabricated success. See [Auto routing](auto-routing.md)
for the client retry contract, cancellation bounds and compatibility. Since 2.9.1 a foreground model that
Auto loaded and that has been idle for the 5-minute swap grace no longer blocks
background work: the host stops advertising itself as reserved, and a background
request replaces the model like another harness's Auto choice would. A model
loaded any other way still blocks until it unloads or the 3-minute starvation
release frees it.
Since 2.10.0 (routing version 5) a peer accepts time-limited **holds**
(`control/hold`, `control/hold-renew`, `control/hold-release`) and a model guard on
`control/unload`. A held model is excluded from Auto swaps, background
displacement and the starvation release, and the host refreshes llama-swap's idle
timer through a file-like `/upstream` path that llama-swap refuses for an unloaded
model. Human controls end a hold. The fleet API is `/api/v1/holds`; see
[Auto routing](auto-routing.md#holds-and-model-guarded-unload-2100).
Routing version 6 adds **lends** (`control/lend`, `control/lend-renew`,
`control/lend-release`): a host unloads an idle client's model and treats the
borrowers' models as background until that client, or a human, takes it back. Peers
also report the last prompt-cache save and restore per profile (`kv_cache`). See
[Lends](auto-routing.md#lends-routing-version-6).
Routing version 9 (2.21.0) adds two optional fields to `control/reserve-auto`: `queued`
lets a waiting normal request take the next slot first, and `make_room` unloads an idle
chat model for a background model without the 3-minute wait. The host decides both under
its own locks; `reclaim.can_make_room` reports that its chat model is unused. See
[Queued work](auto-routing.md#queued-work-2210).
Routing version 10 (2.22.0) adds `reclaim.swap_idle`: the host's loaded model is unused,
whoever loaded it, and `control/reserve-auto` for another model may replace it.
