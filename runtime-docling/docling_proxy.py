"""llama-swap adapter for Granite Docling served by mlx_vlm.server.

Starts mlx_vlm.server on a private loopback port and serves ${PORT} in front of
it. For each POST /v1/chat/completions it:

- pads every base64 page image onto one white US-letter canvas (scaled down to
  fit, anchored top-left). mlx-vlm 0.8.4 fails a batch whose images tile
  differently; one canvas size makes every page tile alike;
- adds the text prompt "<doclang>" when the request's last user message has
  none, and "skip_special_tokens": false when the request does not say, so the
  location tokens survive.

The response is streamed back unchanged, plus one header per padded image:
``X-Docling-Page-Extent: <x>,<y>`` is where the page ends on DocLang's 512-unit
location grid (x and y run 0..512 over the canvas). To map a location back onto
the original page: ``page_x = x / extent_x * page_width``, same for y.

GET /health answers 503 until the model has finished loading, so llama-swap
never forwards a page that mlx_vlm.server would refuse with model_loading.

No request content is logged or stored. Python 3.10+, Pillow (mlx-vlm's own).
"""
import argparse
import base64
import io
import json
import signal
import socket
import socketserver
import subprocess
import sys
import threading
import time
import urllib.request
from typing import Optional

from PIL import Image

CANVAS = (1224, 1584)  # US letter at 144 dpi, the size the bench measured
GRID = 512
MAX_BODY = 256 * 1024 * 1024
CHAT_PATHS = {"/v1/chat/completions", "/chat/completions"}


def pad_page(data: bytes) -> tuple[bytes, tuple[int, int]]:
    """Return the page on the letter canvas as PNG, and its extent on the grid."""
    with Image.open(io.BytesIO(data)) as source:
        image = source.convert("RGB")
    width, height = CANVAS
    scale = min(width / image.width, height / image.height, 1.0)
    if scale < 1.0:
        image = image.resize((max(1, round(image.width * scale)),
                              max(1, round(image.height * scale))), Image.LANCZOS)
    canvas = Image.new("RGB", CANVAS, "white")
    canvas.paste(image, (0, 0))
    out = io.BytesIO()
    canvas.save(out, format="PNG")
    extent = (round(GRID * image.width / width), round(GRID * image.height / height))
    return out.getvalue(), extent


def prepare(body: dict) -> list[tuple[int, int]]:
    """Pad page images and fill DocLang defaults in place; return page extents."""
    extents = []
    messages = body.get("messages")
    if not isinstance(messages, list):
        return extents
    for message in messages:
        content = message.get("content") if isinstance(message, dict) else None
        if not isinstance(content, list):
            continue
        for part in content:
            if not isinstance(part, dict) or part.get("type") != "image_url":
                continue
            image = part.get("image_url")
            url = image.get("url") if isinstance(image, dict) else image
            if not isinstance(url, str) or not url.startswith("data:image/") or ";base64," not in url:
                continue  # Only inline images can be padded; others pass through.
            padded, extent = pad_page(base64.b64decode(url.split(";base64,", 1)[1]))
            new_url = "data:image/png;base64," + base64.b64encode(padded).decode()
            if isinstance(image, dict):
                image["url"] = new_url
            else:
                part["image_url"] = new_url
            extents.append(extent)
    users = [m for m in messages if isinstance(m, dict) and m.get("role") == "user"]
    if users:
        last = users[-1]
        content = last.get("content")
        if isinstance(content, list) and not any(
                isinstance(p, dict) and p.get("type") == "text" and str(p.get("text", "")).strip()
                for p in content):
            content.append({"type": "text", "text": "<doclang>"})
        elif isinstance(content, str) and not content.strip():
            last["content"] = "<doclang>"
    body.setdefault("skip_special_tokens", False)
    return extents


def read_head(connection: socket.socket) -> tuple[bytes, bytes]:
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = connection.recv(65536)
        if not chunk:
            raise ConnectionError("closed before headers")
        data += chunk
        if len(data) > 1024 * 1024:
            raise ValueError("headers too large")
    head, rest = data.split(b"\r\n\r\n", 1)
    return head, rest


class Proxy(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
    # socketserver's default backlog of 5 reset some of 8 pages sent at once.
    request_queue_size = 64

    def __init__(self, port: int, upstream: tuple[str, int]) -> None:
        self.upstream = upstream
        self.ready = threading.Event()
        super().__init__(("127.0.0.1", port), Handler)


class Handler(socketserver.BaseRequestHandler):
    def reply(self, status: str, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.request.sendall(
            f"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\n"
            "Connection: close\r\n\r\n".encode() + body)

    def handle(self) -> None:
        try:
            head, rest = read_head(self.request)
            lines = head.decode("latin-1").split("\r\n")
            method, target, _ = lines[0].split(" ", 2)
            headers = []
            length = None
            for line in lines[1:]:
                name, _, value = line.partition(":")
                key = name.strip().lower()
                if key == "content-length":
                    length = int(value.strip())
                elif key == "transfer-encoding":
                    self.reply("411 Length Required", {"error": {"message": "send Content-Length"}})
                    return
                elif key not in ("connection", "keep-alive"):
                    headers.append(line)
            path = target.split("?", 1)[0]
            if method == "GET" and path == "/health" and not self.server.ready.is_set():
                self.reply("503 Service Unavailable", {"status": "loading"})
                return
            length = length or 0
            if length > MAX_BODY:
                self.reply("413 Payload Too Large", {"error": {"message": "request too large"}})
                return
            body = rest
            while len(body) < length:
                chunk = self.request.recv(min(1 << 20, length - len(body)))
                if not chunk:
                    return
                body += chunk
            extra = []
            if method == "POST" and path in CHAT_PATHS and body:
                try:
                    payload = json.loads(body)
                    extents = prepare(payload)
                except (ValueError, OSError) as error:
                    self.reply("400 Bad Request", {"error": {
                        "message": f"unreadable request or page image: {type(error).__name__}",
                        "type": "invalid_request_error"}})
                    return
                body = json.dumps(payload).encode()
                extra = [f"X-Docling-Page-Extent: {x},{y}" for x, y in extents]
            upstream = socket.create_connection(self.server.upstream, timeout=10)
            try:
                request = "\r\n".join([lines[0], *headers, f"Content-Length: {len(body)}",
                                       "Connection: close"]) + "\r\n\r\n"
                upstream.sendall(request.encode("latin-1") + body)
                upstream.settimeout(None)
                self.request.settimeout(None)
                first = True
                while True:
                    chunk = upstream.recv(65536)
                    if not chunk:
                        break
                    if first and extra and b"\r\n" in chunk:
                        status_line, remainder = chunk.split(b"\r\n", 1)
                        chunk = status_line + b"\r\n" + "".join(
                            h + "\r\n" for h in extra).encode() + remainder
                    first = False
                    self.request.sendall(chunk)
            finally:
                upstream.close()
        except (OSError, ValueError, ConnectionError):
            pass  # The client left or sent garbage; nothing to report.


def wait_ready(base: str, stop: threading.Event, child: subprocess.Popen, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline and not stop.is_set():
        if child.poll() is not None:
            raise RuntimeError("mlx_vlm.server exited during startup")
        try:
            with urllib.request.urlopen(base + "/health", timeout=3) as response:
                state = json.load(response)
            if state.get("model_ready") or (state.get("loaded_model")
                                            and not state.get("preload_in_progress")):
                return
            if state.get("preload_failures"):
                raise RuntimeError("mlx_vlm.server could not load the model")
        except (OSError, ValueError):
            pass
        stop.wait(0.5)
    raise TimeoutError("model did not become ready")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--listen-port", type=int, required=True)
    parser.add_argument("--startup-timeout", type=float, default=600)
    parser.add_argument("command", nargs=argparse.REMAINDER,
                        help="-- mlx_vlm.server ... --port {upstream_port}")
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command or command.count("{upstream_port}") != 1 or "--model" not in command:
        parser.error("give the mlx_vlm.server command with --model and --port {upstream_port}")
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        upstream_port = reserve.getsockname()[1]
    native = [arg.replace("{upstream_port}", str(upstream_port)) for arg in command]
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    child: Optional[subprocess.Popen] = subprocess.Popen(native)
    proxy = Proxy(args.listen_port, ("127.0.0.1", upstream_port))
    threading.Thread(target=proxy.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
    try:
        wait_ready(f"http://127.0.0.1:{upstream_port}", stop, child, args.startup_timeout)
        proxy.ready.set()
        while not stop.wait(0.5):
            if child.poll() is not None:
                raise RuntimeError("mlx_vlm.server exited")
    finally:
        proxy.shutdown()
        proxy.server_close()
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=5)


if __name__ == "__main__":
    sys.exit(main())
