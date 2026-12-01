import http.client
import json
import threading
import unittest
from http.server import HTTPServer

from server import MAX_BODY, make_handler, parse_request

NOUL = {"type": "noul", "instructions": "Is it a refund request?"}


class RequestTests(unittest.TestCase):
    def test_accepts_text_and_json_states(self):
        choice = {"type": "choice", "instructions": "Which?", "multiple": True,
                  "criteria": {"a": "First", "b": None}}
        score = {"type": "score", "instructions": "How urgent?", "criteria": ["low", "high"]}
        questions = {"n": NOUL, "c": choice, "s": score}
        for state in ("text", {"subject": "hi"}, ["a"]):
            payload = {"model": "jev", "state": state, "questions": questions}
            self.assertEqual(parse_request(payload), (state, questions))

    def test_rejects_media_and_bad_requests(self):
        spoken = {**NOUL, "instructions": {"type": "audio", "path": "/etc/hosts"}}
        for payload in [
            [], {}, {"state": "x"}, {"state": "", "questions": {"n": NOUL}},
            {"state": None, "questions": {"n": NOUL}},
            {"state": "x", "questions": {}},
            {"state": "x", "questions": {"n": NOUL}, "images": ["/etc/hosts"]},
            {"state": "x", "questions": {"n": NOUL}, "files": ["http://example.com"]},
            {"state": "x", "questions": {"n": spoken}},
            {"state": "x", "questions": {"n": {**NOUL, "type": "box"}}},
            {"state": "x", "questions": {"n": {**NOUL, "media": "a"}}},
            {"state": "x", "questions": {"n": {**NOUL, "criteria": [{"path": "a"}]}}},
            {"state": "x", "questions": {"n": {**NOUL, "criteria": 5}}},
            {"state": "x", "questions": {str(i): NOUL for i in range(17)}},
        ]:
            with self.assertRaises(ValueError, msg=str(payload)):
                parse_request(payload)


class FakeDecider:
    def decide(self, state, questions):
        if state == "boom":
            raise RuntimeError("secret state text")
        return {"answers": {name: {"type": "noul", "noul": 1.0} for name in questions},
                "usage": {"input_tokens": 3, "output_tokens": 0}}


class HttpTests(unittest.TestCase):
    def setUp(self):
        self.server = HTTPServer(("127.0.0.1", 0), make_handler(FakeDecider()))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def call(self, method, path, body=None):
        connection = http.client.HTTPConnection(*self.server.server_address, timeout=5)
        connection.request(method, path, body)
        response = connection.getresponse()
        result = response.status, json.loads(response.read())
        connection.close()
        return result

    def test_answers_and_probes(self):
        body = json.dumps({"state": "x", "questions": {"n": NOUL}})
        status, result = self.call("POST", "/v1/systemone", body)
        self.assertEqual((status, result["answers"]["n"]["noul"]), (200, 1.0))
        self.assertEqual(result["model"], "d1-2b")
        self.assertEqual(self.call("GET", "/health")[0], 200)
        self.assertEqual(self.call("GET", "/v1/models")[0], 200)

    def test_errors(self):
        self.assertEqual(self.call("POST", "/v1/chat/completions", "{}")[0], 404)
        self.assertEqual(self.call("POST", "/v1/systemone", "not json")[0], 400)
        body = json.dumps({"state": "boom", "questions": {"n": NOUL}})
        status, result = self.call("POST", "/v1/systemone", body)
        self.assertEqual((status, result), (500, {"error": "decision failed"}))

    def test_rejects_oversized_bodies_before_reading_them(self):
        connection = http.client.HTTPConnection(*self.server.server_address, timeout=5)
        connection.putrequest("POST", "/v1/systemone")
        connection.putheader("Content-Length", str(MAX_BODY + 1))
        connection.endheaders()
        self.assertEqual(connection.getresponse().status, 413)
        connection.close()


if __name__ == "__main__":
    unittest.main()
