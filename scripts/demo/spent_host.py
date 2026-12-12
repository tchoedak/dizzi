"""A model host whose usage is spent: every request is the 429
`insufficient_quota` OpenAI sends, and `GET /v1/models` lists one model so
the /model picker has something to show. Prints its port, then serves until
killed. For scripts/demo/failover.sh."""
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SPENT = json.dumps({"error": {"code": "insufficient_quota", "type": "insufficient_quota",
    "message": "You exceeded your current quota, please check your plan and billing details."}}).encode()
MODELS = json.dumps({"data": [{"id": "model-a"}]}).encode()

class Host(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def answer(self, code, body):
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self): self.answer(200, MODELS)
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        self.answer(429, SPENT)

server = ThreadingHTTPServer(("127.0.0.1", 0), Host)
print(server.server_address[1], flush=True)
server.serve_forever()
