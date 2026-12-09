import base64
import http.server
import importlib.util
import io
import json
from pathlib import Path
import threading
import unittest
import urllib.error
import urllib.request

from PIL import Image

spec = importlib.util.spec_from_file_location("docling_proxy", Path(__file__).with_name("docling_proxy.py"))
proxy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(proxy)


def png(width, height, color="black"):
    out = io.BytesIO()
    Image.new("RGB", (width, height), color).save(out, format="PNG")
    return out.getvalue()


def data_url(raw):
    return "data:image/png;base64," + base64.b64encode(raw).decode()


class PaddingTests(unittest.TestCase):
    def test_every_page_lands_on_one_canvas_top_left(self):
        for size, extent in [((2448, 3168), (512, 512)),   # letter at 288 dpi: scaled down
                             ((1224, 792), (512, 256)),    # landscape half page
                             ((612, 792), (256, 256))]:    # small page: not scaled up
            padded, got = proxy.pad_page(png(*size))
            with Image.open(io.BytesIO(padded)) as image:
                self.assertEqual(image.size, proxy.CANVAS)
                self.assertEqual(image.getpixel((0, 0)), (0, 0, 0))
                corner = (0, 0, 0) if extent == (512, 512) else (255, 255, 255)
                self.assertEqual(image.getpixel((1223, 1583)), corner)
            self.assertEqual(got, extent)

    def test_defaults_fill_only_what_the_request_left_out(self):
        body = {"messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": data_url(png(100, 100))}}]}]}
        extents = proxy.prepare(body)
        self.assertEqual(extents, [(42, 32)])
        content = body["messages"][0]["content"]
        self.assertEqual(content[-1], {"type": "text", "text": "<doclang>"})
        self.assertIs(body["skip_special_tokens"], False)
        with Image.open(io.BytesIO(base64.b64decode(content[0]["image_url"]["url"].split(",", 1)[1]))) as image:
            self.assertEqual(image.size, proxy.CANVAS)
        own = {"skip_special_tokens": True, "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "https://example.invalid/page.png"}},
            {"type": "text", "text": "<doclang> [<ocr>]"}]}]}
        self.assertEqual(proxy.prepare(own), [])
        self.assertEqual(own["messages"][0]["content"][1]["text"], "<doclang> [<ocr>]")
        self.assertIs(own["skip_special_tokens"], True)
        self.assertEqual(own["messages"][0]["content"][0]["image_url"]["url"],
                         "https://example.invalid/page.png")


class Upstream(http.server.BaseHTTPRequestHandler):
    seen = []

    def log_message(self, *_):
        pass

    def do_POST(self):
        Upstream.seen.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        for part in (b'data: {"t":"<text>"}\n\n', b"data: [DONE]\n\n"):
            self.wfile.write(part)
            self.wfile.flush()


class ProxyTests(unittest.TestCase):
    def test_health_waits_for_the_model_and_pages_are_rewritten(self):
        upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
        server = proxy.Proxy(0, upstream.server_address)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{server.server_address[1]}"
        try:
            with self.assertRaises(urllib.error.HTTPError) as loading:
                urllib.request.urlopen(base + "/health", timeout=5)
            self.assertEqual(loading.exception.code, 503)
            server.ready.set()
            body = {"model": "docling", "stream": True, "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": data_url(png(1224, 792))}}]}]}
            request = urllib.request.Request(base + "/v1/chat/completions", json.dumps(body).encode(),
                                             {"Content-Type": "application/json"})
            with urllib.request.urlopen(request, timeout=10) as response:
                self.assertEqual(response.headers["X-Docling-Page-Extent"], "512,256")
                self.assertEqual(response.read(), b'data: {"t":"<text>"}\n\ndata: [DONE]\n\n')
            sent = Upstream.seen[-1]
            self.assertEqual(sent["messages"][0]["content"][-1]["text"], "<doclang>")
            self.assertIs(sent["skip_special_tokens"], False)
        finally:
            server.shutdown()
            server.server_close()
            upstream.shutdown()
            upstream.server_close()


if __name__ == "__main__":
    unittest.main()
