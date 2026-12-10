# Granite Docling adapter for llama-swap

`docling_proxy.py` serves IBM's Granite Docling V2 2B (DocLang output) through
llama-swap and Agent Relay. It is installed separately from the tray app, next to
a pinned `mlx-vlm` virtual environment, and runs that environment's
`mlx_vlm.server` on a private loopback port.

What it adds in front of `mlx_vlm.server` 0.8.4:

- **One page canvas.** Every inline (`data:`) page image is scaled down to fit
  and pasted top-left on a white 1224 × 1584 canvas (US letter at 144 dpi).
  mlx-vlm 0.8.4 fails a whole batch when its pages split into different tile
  counts (`[concatenate] ... shapes (1,25), (1,21)`); one canvas size avoids
  that. Pages are never scaled up, so render them at about 144 dpi.
- **DocLang defaults.** When the last user message has no text, it adds the
  prompt `<doclang>`. When the request does not set `skip_special_tokens`, it
  sends `false`, which keeps DocLang's location tokens.
- **Page extent.** Each padded image adds a response header
  `X-Docling-Page-Extent: <x>,<y>`: where the page ends on DocLang's 512-unit
  location grid. Map a location back onto the original page with
  `page_x = x / extent_x * page_width` (and the same for y).
- **Real readiness.** `GET /health` answers 503 until the model is loaded.
  `mlx_vlm.server` itself answers 200 during its startup preload, so llama-swap
  would otherwise forward pages that get `503 model_loading`.

The response is streamed back unchanged. No request content is logged or stored.
Temperature is left to Relay: give the profile
`inference_controls.temperature.default: 0` and do not allow request temperature.

## Profile

```yaml
granite-docling-v2-2b-8bit:
  cmd: >-
    /opt/mlx-vlm/.venv/bin/python /opt/mlx-vlm/docling_proxy.py --listen-port ${PORT} --
    /opt/mlx-vlm/.venv/bin/mlx_vlm.server --model /models/granite-docling-v2-2b-8bit
    --host 127.0.0.1 --port {upstream_port} --max-tokens 16384 --max-num-seqs 8
  proxy: http://127.0.0.1:${PORT}
  ttl: 900
  metadata:
    runtime: mlx
    kind: text
    capabilities: [chat, vision_input]
    resource_pool: documents
    context_length: 131072
    context_slots: 8
    inference_controls:
      temperature: { min: 0.0, max: 1.0, step: 0.05, default: 0.0 }
groups:
  documents:
    swap: false
    exclusive: false
    persistent: true
    members: [granite-docling-v2-2b-8bit]
```

`resource_pool: documents` with its own persistent, non-exclusive group makes it a
side model (Relay 2.15.0, `docs/auto-routing.md`): it stays loaded beside the
machine's chat model, and neither waits for nor displaces the other. Check that
the machine has memory for both.

## Client list

On the Relay the client calls (WORKSTATION for recall):

```json
"recall_docling": {
  "mode": "auto",
  "models": [{"model": "m1-pro/granite-docling-v2-2b-8bit", "tools": false}],
  "minimum_context": 32768,
  "max_concurrent": 8
}
```

The client posts to `/clients/recall_docling/v1/chat/completions` with model
`agentrelay` and one page image per request. It retries `503 host_occupied`
(the chat model is loaded) and `503 host_reclaimed` (the chat model took the
machine back mid-batch) like any background client.

## Measured on the M1 Max (2026-12-09)

Eight pages at once through this list, rendered at 100-200 dpi with no client
padding: all eight returned DocLang with location tokens, 101 s wall time
including the model load. The bench kit measured about 5.5 pages a minute at 8
in flight and 11 GB of memory; 16 in flight was no faster and used 15 GB.

## Tests

```sh
python -m unittest test_docling_proxy   # needs Pillow
```
