"""One deliberately blocked completion for the graceful shutdown test."""

import json
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        print("generation started", flush=True)
        for _ in range(300):
            if Path("/tmp/release").exists():
                break
            time.sleep(0.1)
        else:
            self.send_error(504)
            return
        body = json.dumps({
            "choices": [{"message": {"content": "answer-after-shutdown"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3},
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


HTTPServer(("0.0.0.0", 8080), Provider).serve_forever()
