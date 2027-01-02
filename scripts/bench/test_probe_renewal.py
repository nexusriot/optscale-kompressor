"""Tests for probe-renewal.py, against caches that renew in each possible way.

Run with: python3 -m unittest discover -s scripts/bench -p 'test_*.py'
No provider, no spend, no waiting: the clock is the tests' own.
"""

import contextlib
import http.server
import importlib.util
import io
import json
import os
import sys
import threading
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import promptcache  # noqa: E402

spec = importlib.util.spec_from_file_location("probe_renewal", HERE / "probe-renewal.py")
probe = importlib.util.module_from_spec(spec)
sys.modules["probe_renewal"] = probe
spec.loader.exec_module(probe)

MODEL = "claude-opus-5-5"


class Provider(promptcache.PromptCache):
    """The shared model, or one that differs in a renewal rule."""

    def __init__(self, marked_only=False, shrinks=False, never_expires=False):
        super().__init__(strict=True)
        self.marked_only, self.shrinks, self.never_expires = marked_only, shrinks, never_expires

    def answer(self, body, at_ms):
        before = {key: entry.expires for key, entry in self.entries.items()}
        bill = self.bill(body, at_ms)
        marked = {at for at, _ in promptcache.breakpoints_of(body, promptcache.anthropic_blocks(body))}
        assert bill.status == 200
        for i in range(bill.read_blocks):
            entry = self.entries.get(bill.hashes[i])
            if entry is None:
                continue
            if self.marked_only and i < bill.read_blocks - 1 and i not in marked:
                entry.expires = before[bill.hashes[i]]
            if self.shrinks and i == bill.read_blocks - 1:
                entry.expires = at_ms + promptcache.FIVE_MINUTES_MS
        if self.never_expires:
            for entry in self.entries.values():
                entry.expires = float("inf")
        return {"cache_read_input_tokens": bill.read,
                "cache_creation": {"ephemeral_5m_input_tokens": bill.write_5m,
                                   "ephemeral_1h_input_tokens": bill.write_1h}}


class Clock:
    def __init__(self):
        self.t = 1000.0

    def now(self):
        return self.t

    def sleep(self, seconds):
        self.t += seconds


def ask(provider, repeat=2, request_s=2.0, spoil=None):
    clock = Clock()

    def send(body):
        usage = provider.answer(body, clock.t * 1000)
        clock.t += request_s
        return spoil(usage) if spoil else usage

    answers, wrong = probe.run(probe.timeline(MODEL, repeat), send, clock.now, clock.sleep,
                               say=lambda _line: None)
    return probe.verdicts(answers, wrong), wrong


class ProbeTest(unittest.TestCase):
    def test_the_model_as_it_stands_is_confirmed(self):
        found, wrong = ask(Provider())
        self.assertEqual(wrong, [])
        self.assertEqual(found, {"prefix": probe.HIT, "hour": probe.HIT})

    def test_a_provider_that_renews_only_marked_entries_is_told_apart(self):
        found, wrong = ask(Provider(marked_only=True))
        self.assertEqual(wrong, [])
        self.assertEqual(found, {"prefix": probe.MISS, "hour": probe.HIT})

    def test_a_provider_that_shrinks_the_hour_is_told_apart(self):
        found, wrong = ask(Provider(shrinks=True))
        self.assertEqual(wrong, [])
        self.assertEqual(found, {"prefix": probe.HIT, "hour": probe.MISS})

    def test_a_cache_that_outlives_its_lifetime_answers_nothing(self):
        found, wrong = ask(Provider(never_expires=True))
        self.assertEqual(found, {"prefix": None, "hour": None})
        self.assertTrue(any("never read" in line for line in wrong))

    def test_a_gateway_that_drops_the_hour_spoils_only_that_question(self):
        def five_minutes_only(usage):
            usage["cache_creation"]["ephemeral_1h_input_tokens"] = 0
            return usage

        found, _ = ask(Provider(), spoil=five_minutes_only)
        self.assertEqual(found, {"prefix": probe.HIT, "hour": None})

    def test_requests_sent_late_answer_nothing(self):
        found, wrong = ask(Provider(), request_s=30)
        self.assertTrue(any("late" in line for line in wrong))
        self.assertEqual(found, {"prefix": None, "hour": None})

    def test_repeats_that_disagree_answer_nothing(self):
        found = probe.verdicts({"prefix/1": "hit", "prefix/2": "miss", "hour/1": "hit"}, [])
        self.assertEqual(found, {"prefix": None, "hour": "hit"})

    def test_every_block_is_over_every_models_minimum(self):
        least = max(m["min_cacheable"] for m in json.loads(
            (HERE.parents[1] / "fixtures/anthropic-prices.json").read_text())["models"].values())
        self.assertGreater(probe.RULES * probe.LEAST_PER_RULE, least)

    def test_the_estimate_is_not_below_what_the_model_bills(self):
        steps, provider = probe.timeline(MODEL, 1), Provider()
        wrote = [provider.bill(s.body, s.minute * 60_000) for s in steps]
        _, _, write_5m, write_1h, _ = probe.price(MODEL)
        billed = sum(b.write_5m * write_5m + b.write_1h * write_1h for b in wrote) / 1e6
        self.assertGreater(probe.estimate(MODEL, steps), billed)

    def test_a_dry_run_needs_no_key_and_sends_nothing(self):
        with mock.patch.dict(os.environ, clear=True), \
                mock.patch.object(probe, "sender", side_effect=AssertionError), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(probe.main(["--dry-run"]), 0)
        self.assertIn("at most $", out.getvalue())

    def test_over_http_with_the_credentials_in_a_header(self):
        provider, seen = Provider(), []
        minute_s = 0.05

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                step = seen.append((self.path, self.headers["x-api-key"])) or steps[len(seen) - 1]
                reply = json.dumps({"usage": provider.answer(body, step.minute * 60_000)}).encode()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *_args):
                pass

        steps = probe.timeline(MODEL, 1)
        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        out = io.StringIO()
        # Lateness is measured against a real clock here, which a busy machine
        # can miss by more than a scaled-down 45 seconds.
        with mock.patch.dict(os.environ, {"ANTHROPIC_API_KEY": "test-key"}, clear=True), \
                mock.patch.object(probe, "LATE_S", 1e9), contextlib.redirect_stdout(out):
            code = probe.main([f"http://127.0.0.1:{server.server_port}", "--repeat", "1",
                               "--minute-seconds", str(minute_s)])
        self.assertEqual(code, 0, out.getvalue())
        self.assertEqual(set(seen), {("/v1/messages", "test-key")})
        self.assertEqual(len(seen), len(steps))
        self.assertNotIn("test-key", out.getvalue())


if __name__ == "__main__":
    unittest.main()
