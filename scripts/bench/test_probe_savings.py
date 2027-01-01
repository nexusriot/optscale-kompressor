"""Tests for probe-savings.py against a provider made of its documented rules.

Run with: python3 -m unittest discover -s scripts/bench -p 'test_*.py'
No provider, no spend.
"""

import contextlib
import hashlib
import http.server
import importlib.util
import io
import json
import os
import sys
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).with_name("probe-savings.py")
spec = importlib.util.spec_from_file_location("probe_savings", SCRIPT)
probe = importlib.util.module_from_spec(spec)
sys.modules["probe_savings"] = probe
spec.loader.exec_module(probe)


def digest(value) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


class Provider(http.server.ThreadingHTTPServer):
    """Caches `system`, binds each thinking block to what precedes it, and lets
    an entry be read only once the response that wrote it has begun."""

    daemon_threads = True

    def __init__(self, header_breaks=False):
        super().__init__(("127.0.0.1", 0), Handler)
        self.header_breaks, self.cached, self.lock = header_breaks, set(), threading.Lock()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def reply(self, status, body, stream=False):
        raw = json.dumps(body).encode()
        if stream:
            raw = b"event: message_start\ndata: " + json.dumps(
                {"type": "message_start", "message": body}).encode() + b"\n\n"
        self.send_response(status)
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        beta = self.headers.get("anthropic-beta")
        dropped = []
        for at, message in enumerate(body["messages"]):
            for block in message["content"] if isinstance(message["content"], list) else []:
                if block["type"] == "thinking" and block["signature"] != digest(body["messages"][:at]):
                    policy = body["thinking"].get("block_binding", {}).get("prefix_mismatch_behavior")
                    if policy != "drop_block":
                        self.reply(400, {"error": {"message": f"The block is {probe.BOUND}."}})
                        return
                    dropped.append({"type": "thinking_dropped"})
        key = digest([body.get("system"), beta if self.server.header_breaks else None])
        with self.server.lock:
            hit = key in self.server.cached
        time.sleep(0.05)
        with self.server.lock:
            self.server.cached.add(key)
        last = body["messages"][-1]["content"]
        content = [{"type": "thinking", "thinking": "", "signature": digest(body["messages"])}]
        if isinstance(last, str) and last.startswith("Call the retrieve"):
            content.append({"type": "tool_use", "id": "t1", "name": "r", "input": {}})
        else:
            content.append({"type": "text", "text": "ok"})
        size = 5_000 if body.get("system") else 0
        self.reply(200, {"content": content, "input_transformations": dropped,
                         "usage": {"cache_read_input_tokens": size if hit else 0,
                                   "cache_creation_input_tokens": 0 if hit else size}},
                   body.get("stream"))


class ProbeTest(unittest.TestCase):
    def ask(self, name, **rules):
        server = Provider(**rules)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        out = io.StringIO()
        with mock.patch.dict(os.environ, {"ANTHROPIC_API_KEY": "k"}), \
                contextlib.redirect_stdout(out):
            code = probe.main([name, f"http://127.0.0.1:{server.server_address[1]}"])
        return code, out.getvalue()

    def test_an_addition_that_keeps_the_prefix_is_free_and_one_that_does_not_is_not(self):
        code, said = self.ask("additions")
        self.assertEqual(code, 0)
        self.assertIn("diagnostics: free", said)
        self.assertIn("the thinking header: free", said)
        code, said = self.ask("additions", header_breaks=True)
        self.assertEqual(code, 0)
        self.assertIn("the thinking header: costs the cache", said)

    def test_changed_history_and_a_vanished_round_are_told_from_the_controls(self):
        code, said = self.ask("thinking")
        self.assertEqual(code, 0, said)
        lines = said.splitlines()
        self.assertIn("200, nothing dropped", lines[1])
        self.assertIn("400, bound", lines[2])
        self.assertIn("200, nothing dropped", lines[4])
        self.assertIn("400, bound", lines[5])

    def test_siblings_write_together_and_read_after_the_headers(self):
        code, said = self.ask("siblings")
        self.assertEqual(code, 0)
        self.assertIn("together: 4 wrote the opening, 0 read it", said)
        self.assertIn("at headers: 1 wrote the opening, 3 read it", said)

    def test_a_dry_run_needs_no_credentials_and_sends_nothing(self):
        for name in probe.PROBES:
            with mock.patch.dict(os.environ, clear=True), \
                    mock.patch.object(probe.Client, "send", side_effect=AssertionError), \
                    contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(probe.main([name, "--dry-run"]), 0)
            self.assertRegex(out.getvalue(), r"at most \$0\.\d\d")


if __name__ == "__main__":
    unittest.main()
