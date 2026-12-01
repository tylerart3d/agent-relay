"""Private, stateless text decision worker (Liquid AI d1 on MLX). Nothing is stored."""
import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer

MAX_BODY = 64 * 1024
MAX_QUESTIONS = 16
QUESTION_TYPES = ("noul", "choice", "score")
QUESTION_KEYS = {"type", "instructions", "criteria", "multiple"}
MODEL_ID = "d1-2b"


def parse_request(payload):
    """Return (state, questions), accepting text only.

    Media fields and non-text instructions are refused because mlx-vlm would read
    them as file paths or URLs.
    """
    if not isinstance(payload, dict) or not set(payload) <= {"model", "state", "questions"}:
        raise ValueError("provide only model, state and questions")
    state = payload.get("state")
    if not isinstance(state, (str, dict, list)) or not state:
        raise ValueError("state must be nonempty text or JSON")
    questions = payload.get("questions")
    if not isinstance(questions, dict) or not 1 <= len(questions) <= MAX_QUESTIONS:
        raise ValueError(f"questions must name 1 to {MAX_QUESTIONS} questions")
    for question in questions.values():
        if not isinstance(question, dict) or not set(question) <= QUESTION_KEYS:
            raise ValueError("a question has only type, instructions, criteria and multiple")
        if question.get("type") not in QUESTION_TYPES:
            raise ValueError("type must be noul, choice or score")
        instructions = question.get("instructions")
        if not isinstance(instructions, str) or not instructions.strip():
            raise ValueError("instructions must be text")
        criteria = question.get("criteria")
        if not isinstance(criteria, (dict, list, type(None))):
            raise ValueError("criteria must be text")
        texts = criteria.values() if isinstance(criteria, dict) else criteria or []
        if not all(text is None or isinstance(text, str) for text in texts):
            raise ValueError("criteria must be text")
    return state, questions


class Decider:
    def __init__(self, model, cache_mb):
        os.environ["HF_HUB_OFFLINE"] = "1"
        os.environ["TRANSFORMERS_OFFLINE"] = "1"
        import mlx.core as mx
        from mlx_vlm import load

        # Uncapped, MLX keeps freed buffers: about 5.4 GB after long inputs.
        mx.set_cache_limit(cache_mb << 20)
        self.model, _processor = load(model)
        self.decide("warm up", {"ok": {"type": "noul", "instructions": "Is this a test?"}})

    def decide(self, state, questions):
        return self.model.system_one(state, questions)


def make_handler(decider):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass  # Never log states, questions or answers.

        def setup(self):
            super().setup()
            self.connection.settimeout(15)

        def reply(self, code, body):
            data = json.dumps(body, allow_nan=False).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            if self.path == "/v1/models":
                # Relay's lifecycle readiness probe; this does not expose a chat API.
                self.reply(200, {"object": "list", "data": [{"id": MODEL_ID, "object": "model"}]})
            elif self.path == "/health":
                self.reply(200, {"status": "ready", "model": MODEL_ID})
            else:
                self.reply(404, {"error": "unknown endpoint"})

        def do_POST(self):
            if self.path != "/v1/systemone":
                self.reply(404, {"error": "unknown endpoint"})
                return
            try:
                if self.headers.get("Transfer-Encoding"):
                    raise ValueError("Content-Length required")
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 < size <= MAX_BODY:
                    self.reply(413, {"error": f"body must be 1 to {MAX_BODY} bytes"})
                    return
                state, questions = parse_request(json.loads(self.rfile.read(size)))
                result = decider.decide(state, questions)
            except json.JSONDecodeError:
                self.reply(400, {"error": "body must be JSON"})
            except (ValueError, TypeError, TimeoutError) as error:
                self.reply(400, {"error": str(error)})
            except Exception:
                self.reply(500, {"error": "decision failed"})
            else:
                self.reply(200, {"model": MODEL_ID, **result})

    return Handler


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", required=True, help="local d1 MLX model directory")
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--cache-mb", type=int, default=128)
    args = parser.parse_args()
    if not os.path.isdir(args.model):
        parser.error("--model must be a local directory")
    decider = Decider(args.model, max(0, args.cache_mb))
    # Serial requests bound peak memory; Relay provides network access.
    HTTPServer(("127.0.0.1", args.port), make_handler(decider)).serve_forever()


if __name__ == "__main__":
    main()
