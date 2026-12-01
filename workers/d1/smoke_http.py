"""Exercise a running Relay worker route using synthetic text only."""
import argparse
import json
import statistics
import time
import urllib.error
import urllib.request

parser = argparse.ArgumentParser()
parser.add_argument("--url", default="http://127.0.0.1:38475/api/worker/mini/d1-2b")
args = parser.parse_args()


def post(path, body):
    request = urllib.request.Request(args.url + path, json.dumps(body).encode(),
                                     {"Content-Type": "application/json"})
    started = time.perf_counter()
    try:
        with urllib.request.urlopen(request, timeout=180) as response:
            status, result = response.status, json.load(response)
    except urllib.error.HTTPError as error:
        status, result = error.code, json.loads(error.read())
    return status, result, (time.perf_counter() - started) * 1000


questions = {
    "refund": {"type": "noul", "instructions": "Is the customer asking for a refund?"},
    "team": {"type": "choice", "instructions": "Which team should handle this?",
             "criteria": {"billing": "Charges, refunds, invoices",
                          "technical": "App or site faults"}},
    "urgency": {"type": "score", "instructions": "How urgent is this?",
                "criteria": ["Can wait", "Today", "Blocking the customer now"]},
}
status, result, cold = post("/v1/systemone", {
    "state": "I was charged twice this month, please refund one of them.", "questions": questions})
assert status == 200, (status, result)
assert result["answers"]["refund"]["noul"] > 0.5
assert result["answers"]["team"]["choice"] == "billing"
warm = []
for index in range(8):
    status, result, elapsed = post("/v1/systemone", {
        "state": f"Ticket {index}: the app crashes on the settings page.", "questions": questions})
    assert status == 200 and result["answers"]["refund"]["noul"] < 0.5
    assert result["answers"]["team"]["choice"] == "technical"
    warm.append(elapsed)
assert post("/v1/systemone", {"state": "x", "questions": questions, "images": ["/etc/hosts"]})[0] == 400
assert post("/v1/chat/completions", {})[0] == 404
print(json.dumps({"ok": True, "first_ms": round(cold), "warm_median_ms": round(statistics.median(warm))}))
