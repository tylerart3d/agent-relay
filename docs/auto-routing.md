# Auto routing in Agent Relay 2

Each harness has a **Manual** or **Auto** mode. Manual (stored as `pinned`) uses
the selected model of one machine; see [Manual mode](architecture.md#manual-mode-machine-selection).
Existing installations migrate to Manual, preserving their routes. No models load
during migration or startup.

## Setup

1. Open Settings → Auto routing. Add host/model pairs to the shared approved list
   in preference order. Mark **Tools tested** only after testing that model with
   the harness's tool calls.
2. Choose a harness, enable Auto, and either inherit the shared list or supply
   an independent list. An empty independent list deliberately allows nothing.
3. Set the minimum context to at least the context advertised to your harness.
   Profiles without a declared context size cannot participate in Auto.
4. Save. Existing scoped connections need no endpoint change. Use Configure
   harnesses again for old Pi, Claude Code, Copilot, VS Code, or Hermes CLI
   configurations, which previously used host-qualified model IDs.

All managed clients use model **`agentrelay`**. OpenAI-compatible base URLs are
`http://127.0.0.1:38475/clients/<client>/v1`, with client IDs `hermes`,
`hermes_cli`, `opencode`, `openbot`, `codex`, `pi`, `copilot`, and `vscode`.
OpenCode GUI and CLI share the `opencode` policy. Claude Code uses
`http://127.0.0.1:38475/clients/claude_code` as its Anthropic base URL.
Loopback does not require authentication; a required client key can use
`agentrelay-local`. Direct `/v1` host/model requests remain explicitly pinned.

### Pinned machines (2.20.0)

Each machine is on **Auto** or pinned to one chat model: open the machine's menu and
use **Model for this machine**. The machine saves the pin in its own `fleet.json`
(`pinned_model_id`) and advertises it, so every Relay follows it. Setting a pin loads
and unloads nothing. Any foreground chat model on the machine can be pinned.

![A machine menu with a pinned model](images/machine-pin.png)

Relay decides in this order:

1. A machine that is Off or offline is skipped.
2. A pinned machine comes first, with its pinned model in place of the chat model the
   client's list names there. The machine must be in the client's list. The pinned
   model must pass the usual checks (API, images, context). It needs **Tools tested**
   if the list has its own entry for it; otherwise the replaced entry's setting counts.
3. Otherwise Auto uses the client's list on the other machines.

Set `"pins_first": false` under `routing` (Settings → **Pinned machines first**) to
leave pinned machines in their listed place. A Manual harness on a pinned machine uses
the pin. A direct `host/model` request keeps the model it names.

Pins only govern foreground chat models. Document readers, embeddings and other
background or side models run as before. If the pinned model holds the machine's main
slot, waiting background work is offered to that machine too; after 3 minutes of
waiting, the machine unloads the pinned model when it is idle and unheld. A client
that must keep its own chat model can set `"follow_pins": false` (Settings → **Follow
machine pins**).

Peers need `routing_version: 8` (2.20.0) to save a pin.

### Model names (2.20.0)

The same model has a different profile ID on each machine. A model name groups them:

```json
"routing": {
  "model_groups": {
    "coder": [
      {"model": "gpu-host/coder-q4", "tools": true},
      {"model": "studio/coder-mlx", "tools": true}
    ]
  }
}
```

Add names in Settings → Advanced routing. `/clients/<client>/v1/models` lists them after
`agentrelay`, and a client in either mode can request one. Relay then uses that name's
list with the client's other settings, and picks a machine that is On. A machine
pinned to a different chat model is skipped, because the request asked for this one.
Names are 1-64 lowercase letters, digits, dots, dashes or underscores, starting with a
letter. At most 32 are allowed.

### Clients defined in fleet.json (2.8.0)

A program that is not a built-in harness can get its own Auto list without a code
change. Add an entry under `routing.clients` in the machine's `fleet.json`:

```json
"recall_ocr": {
  "mode": "auto",
  "models": [
    {"model": "workstation/chandra-ocr-2-q8", "tools": false},
    {"model": "m1-pro/chandra-ocr-2-q8", "tools": false}
  ],
  "minimum_context": 65536,
  "max_concurrent": 4,
  "reasoning_effort": "off"
}
```

The program then uses `http://127.0.0.1:38475/clients/recall_ocr/v1` with model
`agentrelay`. Names are 1-32 characters: a lowercase letter, then lowercase
letters, digits or underscores. At most 32 such clients are allowed, they must use
Auto mode, and they have no launch or setup integration. Relay rejects a
`fleet.json` that breaks these rules. The Auto routing settings screen lists them
after the built-in harnesses, marked "(fleet.json)", and edits them like any other
policy. One client has one list; a program that needs two lists uses two clients.
The routed `host/model` is returned in the `x-agentrelay-model` response header.

### Request temperature (2.9.0)

Relay normally replaces a request's temperature with the model profile's default.
An Auto list can turn that off with `"allow_request_temperature": true`. Then the
temperature a request sends is used; a request without one gets the list's
`"temperature"` (0-2), else the profile default. Values are clamped to the
profile's `inference_controls.temperature` `min` and `max`, never rejected. With
the switch off, the list's `temperature` is ignored and the lock stays as before.
Direct `/v1` host/model requests are always locked. Every generation response
carries `x-agentrelay-temperature` with the value sent to the model.

## Selection and recovery

Relay checks the API type, image capability, tool approval, context capacity,
host availability, and peer routing version. Text admission estimates use three
ASCII characters per token, with a byte reservation for non-ASCII text, including
tool-schema keys and JSON framing. Counting every byte as one token falsely
rejected ordinary tool conversations; this was corrected in 2.1.1. Relay reserves
requested output (8K when unspecified), 16K per image, and 2K framing headroom.
Encoded image data is not counted as text. The configured minimum context remains
a hard floor.

That high estimate only ranks models. A model is refused when its context is
below a low estimate: five ASCII characters or four non-ASCII bytes per token,
images as above, and 2K headroom, with no output reservation. The high estimate
was 1.34 times the real count of an OpenCode thread of tool JSON and English and
refused it at about 84,000 real tokens on a 131,072 context, before OpenCode's
own compaction point. Models that meet only the low estimate follow every model
that fits fully, largest context first, and the runtime decides; the runtime
also ends generation when its context fills. This is a heuristic, not exact runtime tokenization: unusual text,
templates, or image processing can still exceed capacity. Runtime context errors
are passed back without replaying the request; unsupported media requires a
pinned route.

Auto prefers free loaded slots, then cold-startable hosts, then busy resident
models. Explicitly reclaimable hosts join the cold-start tier. Within the free loaded tier it prefers this conversation's last host,
then approval order. The destination reserves capacity atomically before loading
or receiving a prompt, so two Relay instances cannot both take the same slot.
Pinned traffic counts against Auto capacity but retains its runtime queueing.
CPU embedding services remain independent.

A client policy may set `prefer_order: true` (Settings → **Prefer listed order**).
Approval order then decides first: the earliest eligible model wins, whether it
is free and loaded, cold-startable, or on a reclaimable background host, even
while a later model is loaded or holds conversation affinity. Eligibility checks
are unchanged, so an unavailable, GPU-busy, or occupied preferred host is skipped.
A preferred model that is loaded but fully busy fails reservation and the request
falls through to the next model. Use this for "prefer WORKSTATION, fall back to
M1, return once WORKSTATION is free". The flag defaults off.

A client policy may also set `max_concurrent` (Settings → **One request at a
time** sets 1; the field accepts 1–64). It applies in Pinned and Auto modes and
counts only generation requests; model listings never wait. A request beyond the
limit waits in arrival order before any routing decision, for up to 10 minutes,
and leaves the queue if the client disconnects. While queued it appears in the
tray's waiting count. On timeout Relay returns `429 client_busy` with
`Retry-After: 5`; nothing was submitted. Because the next request waits for the
client's own running request, a single-slot preferred model that is busy with
that client never sends the next request to a fallback host. Capacity used by
other clients, unavailable hosts, the GPU guard, and load failures still fall
through to the next approved model. OpenBot uses `max_concurrent: 1`.

Profiles may declare `meta.llamaswap.context_slots` (1–256). Without it Auto
conservatively admits one request. A loaded runtime's `/slots` capacity can
reduce that limit, and observed busy slots count alongside Relay reservations.
This does not change the runtime's launch flags or per-slot context.

The native [OpenCode plugin](../integrations/opencode-compaction/README.md)
adds an `X-AgentRelay-Session` hint for OpenCode and OpenBot conversations.
Relay strips it before forwarding and retains only a bounded opaque key in
memory (256 entries, 30 minutes since last assignment). Clients without a hint
still get capacity-aware routing, without conversation affinity. No conversation
content is stored or transferred, and KV caches are not portable between models.
Affinity is a preference, not a guarantee that two bots always use separate hosts:
a multi-slot host may accept both, or only one approved host may be available.

When all eligible capacity is reserved, requests wait up to 30 seconds ([longer behind
queued work](#queued-work-2210)), retrying admission every 500 ms. A machine that is too slow to accept the connection counts
as busy here, so its requests wait too. The bounded queue holds at most 64 requests per initiating
Relay. The tray shows **Waiting for a free model · N queued**; loopback
`GET /api/v1/routing/waiting` exposes only aggregate counts by client. Saturation
returns HTTP 429 `models_busy` with `Retry-After: 5`; a full queue returns
`routing_queue_full`. Cold-start attempts have their own timeout and can extend
the total wait beyond this admission retry window.
Changing policy, capability requirements, or availability is checked again on
each retry. Cancellation releases local leases; unused remote tickets expire
30 seconds after readiness, with best-effort explicit release. Preparation has a
10-minute deadline and pending reservations have a 630-second safety expiry.
Active leases last until the forwarded response completes or is dropped.

Queue status is shown in Relay, not injected into assistant output. OpenBot's
agent-event stall watchdog does not treat SSE comments as model progress. Long
silent prefills can still time out; this update neither modifies OpenBot nor
fabricates progress messages.

Cold starts require no foreground model (including one still starting) and no
active foreground requests on the target. CPU embedding services may continue
alongside the new model. The target checks again under its lifecycle lock. Auto never
evicts a model in use; see [Replacing an idle model](#replacing-an-idle-model-2220) for
unused ones. The opt-in background exception below drains safely first.
A model that Auto itself cold-started ranks with free machines after
five minutes with no requests, reservations or reclaims. The target advertises
this as `reclaim.auto_idle`; the initiator ranks such a host with cold starts,
and the target re-checks ownership and idleness under its lifecycle lock before
replacing it. Any explicit, manual or direct load takes ownership back, and the model
then follows the rules for other idle models. A harness
launched from Relay in Auto asks its first candidate to prepare its model at
launch (`control/prepare-auto` for a peer); failure only means the first request
loads it. It may try another candidate after a readiness
failure, before submitting inference. Once it sends the prompt, Relay does not
automatically replay a failed or partially streamed response. Streaming remains
unbuffered. When no approved model can take a request and one was refused because
the request is larger than its context, Relay returns HTTP 400 with code
`context_length_exceeded` and OpenAI's "maximum context length is N tokens"
wording, so that agent clients compact instead of retrying. Any other empty or
exhausted candidate list returns HTTP 503 with
`no_eligible_model` and per-model reasons (up to eight), such as GPU busy, missing
tool approval, or declared context below the admission estimate/minimum. These
diagnostics include configuration metadata only, never prompt or tool-result text.

## Machine availability

On Windows, Auto also avoids machines with sustained GPU activity from other
applications. A background sampler checks GPU engine counters approximately
every 15 seconds and keeps a one-minute rolling average of the last four samples.
An average of 60% or more over a full window marks the machine busy; an average
below 40% held for 60 seconds clears it. Ordinary desktop apps (browsers,
slicers, virtual cameras, webviews) typically hold 20-40% and do not block Auto;
games and outside CUDA jobs do. Relay, its supervised model processes, and their descendants
are excluded by process ancestry. Only the aggregate percentage is exposed;
process names and IDs are not persisted or sent to peers.

The tray shows **GPU busy · Auto uses another machine**. This never flips the
operator's On/Off switch, unloads a model, interrupts an admitted reply, or
changes Pinned routes. A model already resident may still occupy GPU memory
until idle expiry or explicit unload. After gaming ends, an eligible loaded M1
model can remain selected through conversation affinity; Auto does not bounce back
just because WORKSTATION becomes eligible again, unless the client sets
`prefer_order`.

Counters cover the Windows GPU engines available to the current user. Failed
samples are unknown, not proof of idle; an old busy hint expires after 90 seconds
without a valid sample. The manual Off switch is the reliable exclusion if
hardware counters are unavailable. macOS peers can consume the Windows hint,
but do not currently collect their own GPU-utilization counters.

The **On/Off** switch beside each host persists on that host. Off overrides
everything, pins included (2.20.0): the machine takes no request, from Auto, a Manual
harness, or a `host/model` name, for any model or service on it. A request that names
a model on a machine that is Off or offline goes to another On machine with the same
profile ID, so a document reader or embedding model installed on two machines keeps
working. Without one it fails with `host_unavailable` or `host_offline`. Loading and
unloading by hand, from the tray or the CLI, still works while Off. Admitted work
finishes normally; once it has, the host unloads its models to free memory. Nothing is
cancelled. Switching back On, or loading a chat model there by hand, before then keeps
it loaded. Versions 2.19.0 and 2.19.1 let named requests through while Off. A second Relay GUI can change the switch remotely. There is no
availability mutation in `agentrelayctl` or the loopback management API.

This is an operator workflow boundary, not authorization against malicious code:
the existing trusted peer control network has no independent human identity.
Peers advertise `routing_version: 3` for destination-owned reservations.
Upgrade both the initiating Relay and inference hosts to 2.2.0 before using Auto.
Older peers remain usable with Pinned routes; a version-2 origin cannot submit
its old unreserved Auto requests to a version-3 destination. Availability control
remains compatible with version-2 peers.

## Version 1 retirement

Version 2 removes Photon adapters, gateway packaging, message-route UI, channel
commands, and channel persistence code. Native harness applications own their
conversations. Old gateway configuration is discarded when migrating
`fleet.json`; old channel databases and OS credential entries are left inert,
not opened or deleted. Stop an independently launched legacy gateway before
upgrading. NVIDIA routing components are not required for this deterministic
availability policy.

## Background reclamation (2.3.0)

On the serving machine, mark an OCR profile with `metadata.priority: background`
(`meta.llamaswap.priority` in discovery). Missing/unknown priority is foreground.
`/api/v1/status` exposes `models[].priority`; the host's `reclaim.models` also
includes profiles explicitly opted in through Settings → Auto routing →
**Reclaimable background models on this machine**. Settings persist qualified IDs
in `routing.reclaimable_models`. Metadata is authoritative: remove the source
metadata flag to undo a metadata designation. Defaults change no existing profile.
Both the origin and target need 2.3.0 for reclamation (`routing_version: 4`);
version-3 peers still support ordinary slot reservations without reclamation.

Free loaded slots win; reclaimable hosts rank with cold starts. All normal
model/tools/vision/context/availability/GPU checks remain. The destination closes
background admission atomically and drains accepted pages for up to **90 seconds**.
If any remain, it signals and cancels only that background profile's requests,
unloads that profile, verifies it stopped, and prepares the approved interactive
model. There is no forced unload of other profiles. For llama.cpp profiles Relay
also reads native slot activity, and an unreadable slot probe fails closed. Other
runtimes, such as an MLX document reader served by `mlx_vlm.server` (2.12.0), have
no slot probe: Relay counts llama-swap's in-flight requests for that profile
instead. All background clients must use Relay for admission control.

Background work **never replaces a resident foreground model**, even when it has
no active requests. This applies to pinned inference, Auto, and control loads.
The foreground model keeps its ordinary TTL; after it actually unloads, background
work can load again. There is no five-minute cooldown and no automatic background
job launch.

A client that polls more often than the profile TTL would otherwise keep the
foreground model resident indefinitely. To prevent that starvation, the host
records when background work is first refused with `host_occupied`. Once
refusals have continued for **3 minutes**, the next refusal unloads the resident
foreground model if it is idle: no admitted or reserved request, no llama-swap
in-flight request, no busy native llama.cpp slot, no voice session, and no
reclaim in progress. That refusal still returns 503; the retry after
`Retry-After` is admitted. A busy model is never cancelled and stays resident.
Demand with no refusal for two minutes is treated as gone and the wait restarts.
A later interactive Auto request may reclaim the host again through the normal
90-second drain. Rechecks use native running state under the lifecycle lock, including
starting models. Embedding services in explicitly independent pools stay running.

Before response headers, refusals/cancellation return HTTP **503** with an OpenAI
error `code` of **host_reclaimed** (draining/reserved/cancelled) or **host_occupied**
(foreground resident), plus **Retry-After: 5**. Once streaming headers have already
been sent, HTTP status cannot become 503: cancellation terminates the stream with
an error. Clients must discard partial OCR and retry the page. Normal streams
remain unbuffered; no successful finish marker or fake progress is generated.

Recall must retain its backlog, park the lane on these retryable errors, and
recheck until the foreground unloads. Remove `RECALL_OCR_SWAP_HOSTS=m1-pro`;
recall should never explicitly unload another client's foreground model to make
room for OCR. Since 2.10.0 recall may unload its own text model between phases
with a model-guarded unload (see "Holds and model-guarded unload" below).
The current recall lane code needs an additional retry loop: a status refresh
that finds every host occupied can otherwise end the ingestion run. Relay does
not alter recall code or automatically replay its requests.

Dropped local preparation releases its intent. Remote drains remain bounded if
the origin disconnects before receiving a ticket. Profile cancellation/unload is
bounded separately; failure to stop it prevents an unsafe foreground load. Model
preparation after reclamation has a two-minute deadline; unused ready tickets
expire in 30 seconds. Loading and subsequent prefill can still exceed a harness
watchdog, so 90 seconds is the grace period, not a guaranteed response time.

The tray shows **Finishing background work · N requests remaining** while
preparing and **Reserved for interactive use** while foreground remains resident.
The host `reclaim` object exposes only configured profile IDs, target, admitted
background count, and reservation flag. Native-only requests may keep the host
busy when the admitted count reaches zero. No content or conversation identifiers
are added to telemetry.

Embedding-only profiles may use `resource_pool: embeddings` when their llama-swap
group is persistent, non-exclusive, and `swap: false`. This opt-in allows CPU or
Metal embedding runtimes to coexist; existing `cpu` pools remain supported.
Generic/default GPU pools and chat-capable profiles do not qualify implicitly.

An idle Auto-loaded foreground model (no requests for 5 minutes) yields to
background work as of 2.9.1. Before that, background requests routed through an
Auto list were refused until the foreground model unloaded on its TTL, because
the 3-minute starvation release only starts when a request reaches the host.

## Side models (routing version 7, 2.15.0)

A text model in its own named resource pool, such as a document reader in
`resource_pool: documents`, is a **side model**: it stays loaded beside the
machine's chat model instead of taking turns with it. Its llama-swap group must be
`swap: false`, `exclusive: false` and `persistent: true`, so loading either model
never unloads the other. The default pool never qualifies, and the `cpu`,
`embeddings` and `speech` pools keep their own rules.

- Auto routes to a side model whatever chat model is loaded or busy; nothing is
  reclaimed or drained for it, and it never ends a lend or a hold.
- Its reservations count only against its own `context_slots`. Chat reservations,
  reclaims and the idle-foreground release ignore its work, and it ignores theirs.
- It is never a Manual selection, a background reclaim target, or the host's
  reported `loaded_model_id` while a chat model is loaded.
- Peers below routing version 7 are skipped for side models.
- Host status lists every running model in `loaded_models` (2.17.0), so the tray
  shows a side model next to the chat model.

Check memory first: on the M1 Max (64 GB), Qwen4 35B-A3B (34 GB) beside Granite
Docling (3 GB idle, about 9 GB with 8 pages in flight) peaked at 44 GB wired with
no swap, and the bot's warm first token went from 1.3 s to 3-3.7 s while Docling
read pages.

## Replacing an idle model (2.22.0)

Auto may replace the model on a machine whoever loaded it: a person, a direct request, or
a worker service without its own resource pool, such as a narrator.

- The model must be unused for 60 seconds: no request running or reserved, no hold or
  voice session, and no request ended in that time. The minute covers the gaps between a
  narrator's requests and between an agent's steps. Services beside the model, such as
  embeddings, do not count as its use. The machine reports this as `reclaim.swap_idle` and
  checks it again under its lifecycle lock.
- Such a machine comes after every machine that can take the request without unloading
  someone's model. A pinned model still comes first on its own machine. Queued work
  replaces an idle model only when no other machine can take it, even a busy one.
- When every machine that could take a request has its model in use, the request waits up
  to `busy_model_wait_seconds` (in `routing`, 30 to 3600, default 240). It then gets HTTP
  429 `models_busy`, naming each machine and the model it runs, and what to do. Queued work
  does not wait; it keeps its own retry.
- Relay cuts off no reply or recording for this. A worker without its own resource pool
  waits up to 5 minutes for running replies before it replaces the chat model.
- The machine that runs the model needs routing version 10. An older one keeps a model
  that was loaded by hand.

## Queued work (2.21.0)

A program with a list of waiting work, such as recall, asks which machine can take the
next task and marks its requests, so that chats go first.

### Which machine is ready

```text
GET /api/v1/ready?client=recall_text&client=recall_ocr
```

```json
{"clients": [{"client": "recall_text", "ready": true, "reason": null,
  "host": "<host>", "model": "<host>/<model>", "slots": 1, "vision": true,
  "needs_swap": false, "retry_after": null,
  "machines": [{"host": "<host>", "model": "<host>/<model>", "ready": true,
    "state": "ready", "reason": null, "needs_swap": false, "slots": 1,
    "vision": true, "context": 131072}]}]}
```

- The call loads and reserves nothing. A request sent right after can still be refused.
- `ready` describes a queued request (below). The top-level fields repeat the first
  entry of `machines`, the one Auto would try first. Two ready machines can each take
  a task.
- `state` is `ready`, `busy`, `waits_for_chat_model`, `occupied`, `off`, `offline` or
  `not_supported`. `needs_swap` says that another model has to leave the machine first.
- `slots` is what the model could take now, or once it is loaded. For a side model it is
  the profile's total.
- `retry_after` is in seconds. A client that is unknown or not on Auto gets
  `ready: false` with a reason. A missing or malformed name is 400.
- Relay before 2.21.0 answers 404.

### Marking a request

`x-agentrelay-priority: background` marks an Auto request as queued work (`low` means the
same). Relay removes the header before forwarding. Requests without it behave as before.

- When a normal request has found the machine full, queued requests are refused there
  until it got its slot or stopped asking for 2 seconds.
- A normal request behind queued work waits up to `queued_work_wait_seconds` (in
  `routing`, 30 to 3600, default 600) instead of 30 seconds. The client's own timeout can
  still end it sooner.
- Queued work is never cancelled for a normal request to the same model. A chat request
  still takes a machine from a background model, as described above.
- A queued request for a background model unloads an idle chat model at once instead of
  after 3 minutes, when no other machine that is On can take it. Idle means no request
  running or reserved, no hold or voice session, and nothing in the last 30 seconds. With
  several such machines, only the first is asked.
- Without the mark too, a machine is asked to give up its idle chat model only when no
  other machine can take the background work. A full machine counts as one that can.
- A refused queued request always carries `Retry-After`; its prompt was not submitted.
- The machine that runs the model needs routing version 9. An older one ignores the mark.

## Holds and model-guarded unload (2.10.0)

A **hold** keeps a loaded model resident while another job uses the other
machine. Recall holds OpenBot's model for the length of an OCR batch so that
background work and recall's own text model can only load on the other machine.

```text
POST   /api/v1/holds                  {"client": "openbot", "seconds": 600}
                                      or {"model": "<host>/<model>", "seconds": 600}
POST   /api/v1/holds/{hold_id}/renew  {"seconds": 600}
DELETE /api/v1/holds/{hold_id}
```

- A grant is `200 {"hold_id", "model": "<host>/<model>", "expires_at_ms"}`. The
  hold ID carries its host (`<host>~<id>`); the peer that runs the model owns it.
- `client` names an Auto client; Relay holds that client's last routed model
  (the `routes` map in `GET /api/v1/status`). Refusals carry a `code`:
  `not_loaded` and `no_recent_route` (409: nothing held), `hold_not_found`
  (404: lapsed, released or its model unloaded), `peer_outdated`, `host_offline`.
- One call holds for at most 900 seconds. Holders renew; a crashed holder's hold
  lapses by itself.
- While held, the model is never Auto-swapped, never displaced by background
  work, never released by the 3-minute starvation rule, and llama-swap's idle
  TTL does not expire. Relay refreshes the TTL every 60 seconds with a GET on
  `/upstream/<model>/agentrelay-hold.json`: llama-swap records last use for any
  request it dispatches, and its default `upstream.ignorePaths` refuses such a
  file-like path for a model that is not loaded, so the refresh never starts one.
- Release touches the model once, so idle unload counts from the release and the
  model keeps its full TTL.
- Human controls always win: the tray's Unload, the Off switch, a forced unload
  and any manual load end the hold.

`POST /api/v1/control/unload` accepts `"model": "<profile>"`. Relay then unloads
only when that profile is the loaded one (`409 model_not_loaded` otherwise), and
a non-forced unload through this API never removes a held model (`409 held`).
Peers below routing version 5 would ignore the guard, so Relay refuses a guarded
unload for them (`peer_outdated`).

`GET /api/v1/status` adds `routes`: each Auto client's last routed
`<host>/<model>`, kept per client in memory until Relay restarts. The host's
`reclaim.held_until_ms` reports an active hold; the tray shows "held until".

## Lends (routing version 6)

A **lend** is the opposite of a hold: Relay unloads an idle client's model so another
client may use that machine. The lender always wins it back.

```text
POST   /api/v1/lends                  {"client": "mausbot",
                                       "borrowers": ["recall_ocr", "recall_text"],
                                       "seconds": 600, "hold_id": "<own hold, optional>"}
POST   /api/v1/lends/{lend_id}/renew  {"seconds": 600}
DELETE /api/v1/lends/{lend_id}
```

- A grant is `200 {"lend_id", "host_id", "model", "saved", "expires_at_ms"}`. `saved`
  says whether the lender's prompt cache can be restored on its next load. A renewal
  has no `saved`.
- `200 {"lend_id": null, "reason"}` unloads nothing: `bot_active` (in use, or any
  request on that host in the last 30 seconds), `nothing_loaded`, `not_needed` (every
  borrower has an eligible model on another machine now) or `held` (another hold).
- Errors carry a `code`: `invalid_lend` (400: no borrowers, a borrower without its
  own model list, or no borrower model on that machine), `host_unavailable`,
  `host_offline`, `peer_outdated` (409), `lend_not_found` (404), `lend_failed` (502).
- `client` is resolved to its last routed model. Borrowers' own model lists decide
  what may load; the lender's models are never lent.
- A model loaded by hand is also unloaded when the lender is idle, like the
  3-minute starvation release does.
- While it lasts, the borrowers' models count as background work on that host and
  may replace each other once idle (`reclaim.lent_models`, `reclaim.lent_until_ms`).
- Any other Auto request for that machine, the lender's included, drains the running
  borrower for up to 90 seconds, then loads its model and ends the lend.
- A borrower refused while the lender has or is taking the machine usually gets 503
  `no_eligible_model` without Retry-After, from routing. `host_reclaimed`,
  `host_occupied` and `models_busy` come from a race at the machine. All are
  retryable; a 404 on renewal says the lend is over.
- Tray Unload, Off and any manual load end the lend. A lend or renewal lasts at
  most 900 seconds. After it lapses, a borrower model still resident stays
  reclaimable. Ending a lend does not load the lender's model.
- Without a lend a borrower is an ordinary client again: a model it or a person loads
  afterwards is not reclaimable on the lend's account. A request cancelled by the
  lender's drain gets 503 `host_reclaimed`.

## Prompt cache outcomes

A host's `kv_cache` in `GET /api/v1/status` maps a profile to its last `save`
(`saved`, `kept`, `skipped`, `failed`, `off`) and `restore` (`restored`, `none`,
`failed`, `off`), each with a time in Unix ms. After a `failed` or `skipped` save an
older snapshot may still be restored, covering only part of the prompt. The cache
adapter writes these words to `~/.agentrelay/kv-cache-outcomes`; they hold no
prompt content.
