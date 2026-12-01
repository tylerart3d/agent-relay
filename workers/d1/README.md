# d1 decision worker

Optional, external text decision service for Apple Silicon using Liquid AI's d1-2B on
MLX-VLM. It answers yes/no (`noul`), `choice`, and `score` questions about a text or
JSON state with probabilities. It does not chat or write text. Model weights and
dependencies are not bundled with Agent Relay.

Model: https://huggingface.co/LiquidAI/d1-2B-MLX-8bit (LFM Open License v1.0; review
its commercial revenue threshold). Validated revision:
`3247d0483b11e5da31fa10e7979c23252fbe3580`. `model.safetensors` SHA-256:
`b88f8e9e2c90597d9f913d52a9d2f9fff4d5338e47ea07ca8ab4e774f5ae4869`.

Install `requirements.txt` in a dedicated Python 3.12 environment, separate from any
MLX-LM environment, and download the model to a local directory. Launch and test:

```text
python server.py --model /path/to/d1-2B-MLX-8bit --port 5810
python -m unittest discover -s workers/d1
python workers/d1/smoke_http.py
```

Register it as an independent worker. Both the resource pool and the group are
required, so loading d1 never evicts the host's chat model:

```yaml
models:
  d1-2b:
    cmd: >-
      /path/to/python /path/to/server.py
      --model /path/to/d1-2B-MLX-8bit --port ${PORT} --cache-mb 128
    proxy: http://127.0.0.1:${PORT}
    checkEndpoint: /health
    ttl: 600
    metadata:
      runtime: mlx
      kind: worker
      capabilities: [http_service]
      resource_pool: decisions
groups:
  decisions:
    swap: false
    exclusive: false
    persistent: true
    members: [d1-2b]
```

From any Relay machine, use the local Relay endpoint:

```text
POST http://127.0.0.1:38475/api/worker/<host>/d1-2b/v1/systemone
Content-Type: application/json

{"state": "I was charged twice, please refund one.",
 "questions": {
   "refund": {"type": "noul", "instructions": "Is this a refund request?"},
   "team": {"type": "choice", "instructions": "Which team?",
            "criteria": {"billing": "Charges and refunds", "technical": "Faults"}}}}
```

The response has `model`, `answers`, and `usage`. Questions share one pass, so send
them together. `model` in the request is accepted and ignored. A choice may set
`multiple: true`.

Limits: 16 questions and 64 KiB per request. Requests run one at a time. Images,
audio, video, files, and spoken instructions are refused because MLX-VLM would read
them as paths or URLs. States, questions, and answers are never stored or logged.
The machine must be switched on in Relay; an Off machine refuses the request.

`--cache-mb` caps MLX's reusable buffers. Without a cap, memory grew from 2.6 GB to
5.4 GB after long inputs on an 8 GB M1; with 128 MB it stayed under 2.8 GB at the
same speed.

Validation (2026-11-30): WORKSTATION Relay to MINI Relay (M1, 8 GB). First request
4.8 s including load, then 255 ms median for three questions on a short text. With
Gemma E2B loaded too, 268 ms, but the Mac used 4.1 GB of swap and the first decision
took 9.6 s. These are smoke measurements, not an accuracy benchmark.
