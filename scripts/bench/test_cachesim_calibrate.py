"""Offline checks of the calibration: python3 -m unittest discover -s scripts/bench -p 'test_*.py'.

Three synthetic runs, each with one thing in it the model has to get right: a
hit, an expiry a ping bridged, and a parallel start. No provider.
"""
import importlib.util
import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("cachesim-calibrate.py")
spec = importlib.util.spec_from_file_location("cachesim_calibrate", SCRIPT)
calibrate = importlib.util.module_from_spec(spec)
# Its dataclasses look their module up by name.
sys.modules["cachesim_calibrate"] = calibrate
spec.loader.exec_module(calibrate)

T0 = 1_790_000_000_000
MODEL = "claude-opus-5-5"


def body(*texts, session="s"):
    messages = [{"role": "user" if i % 2 == 0 else "assistant",
                 "content": [{"type": "text", "text": text}]} for i, text in enumerate(texts)]
    messages[-1]["content"][0]["cache_control"] = {"type": "ephemeral"}
    return {"model": MODEL, "max_tokens": 16, "metadata": {"user_id": session},
            "system": [{"type": "text", "text": "s" * 8000,
                        "cache_control": {"type": "ephemeral"}}],
            "messages": messages}


class Run:
    """A run's directory: the bodies captured, and what was billed for them."""

    def __init__(self, directory):
        self.path = Path(directory)
        self.lines, self.rows, self.rounds = [], [], []

    def request(self, request_id, at_s, sent, read, write, head_ms=100, retrieve_rounds=0):
        at = T0 + int(at_s * 1000)
        self.lines.append(dict(at_ms=at, request_id=request_id, dir="proxy->upstream",
                               body=json.dumps(sent)))
        self.rows.append((at, request_id, 200, 2, read, write, retrieve_rounds, 0, head_ms + 50.0,
                          json.dumps(dict(first_head_ms=head_ms))))

    def ping(self, request_id, at_s, read, captured=False):
        at = T0 + int(at_s * 1000)
        self.rows.append((at, request_id, 200, 2, read, 0, 0, 1, 500.0, None))
        if captured:
            self.lines.append(dict(at_ms=at + 500, request_id=request_id, dir="keep-warm",
                                   status=200, read=read))

    def write(self):
        with (self.path / calibrate.BODIES).open("w") as out:
            out.writelines(json.dumps(line) + "\n" for line in self.lines)
        db = sqlite3.connect(self.path / calibrate.STATS)
        db.execute("""CREATE TABLE proxy_requests (id INTEGER PRIMARY KEY, time_ms INTEGER,
            request_id TEXT, status INTEGER, prompt_tokens INTEGER, cache_read_tokens INTEGER,
            cache_write_tokens INTEGER, retrieve_rounds INTEGER, keep_warm INTEGER, total_ms REAL,
            timing_json TEXT, api_family TEXT DEFAULT 'anthropic_messages')""")
        db.executemany("""INSERT INTO proxy_requests (time_ms, request_id, status, prompt_tokens,
            cache_read_tokens, cache_write_tokens, retrieve_rounds, keep_warm, total_ms, timing_json)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""", self.rows)
        if self.rounds:
            db.execute("""CREATE TABLE retrieve_round_usage (request_id TEXT, round INTEGER,
                input_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER)""")
            db.executemany("INSERT INTO retrieve_round_usage VALUES (?, ?, ?, ?, ?)", self.rounds)
        db.commit()
        db.close()
        return self.path


class Calibrate(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.run_ = Run(scratch.name)

    def result(self, explain=0):
        tally = calibrate.calibrate(self.run_.write(), explain)
        return calibrate.report(tally), tally

    def test_a_hit_agrees(self):
        self.run_.request("a", 0, body("one"), 0, 2900)
        self.run_.request("b", 10, body("one", "ok", "two"), 2900, 20)
        report, _ = self.result()
        self.assertEqual(report["groups"]["first"]["real/simulated"]["miss/miss"], 1)
        self.assertEqual(report["groups"]["continuing"]["real/simulated"]["hit/hit"], 1)
        self.assertEqual(report["groups"]["continuing"]["agreement"], 100.0)

    def test_a_ping_bridges_a_pause_whether_or_not_the_capture_holds_it(self):
        for captured in (False, True):
            with self.subTest(captured=captured), tempfile.TemporaryDirectory() as scratch:
                run = Run(scratch)
                run.request("a", 0, body("one"), 0, 2900)
                run.ping("a.keepwarm1", 270, 2900, captured)
                run.request("b", 500, body("one", "ok", "two"), 2900, 20)
                report = calibrate.report(calibrate.calibrate(run.write()))
                self.assertEqual(report["groups"]["continuing"]["real/simulated"]["hit/hit"], 1)
                self.assertEqual(sum(report["pings"].values()), 1)

    def test_a_miss_the_provider_did_not_have_is_put_down_to_its_cause(self):
        self.run_.request("a", 0, body("one"), 0, 2900)
        self.run_.request("b", 500, body("one", "ok", "two"), 2900, 20)
        report, tally = self.result(explain=5)
        self.assertEqual(report["groups"]["continuing"]["wrong_misses"],
                         {"expired, 5m entry, under an hour": 1})
        self.assertIn("used 500 s before", tally.explained[0])

    def test_a_parallel_start_misses_until_the_first_has_answered(self):
        self.run_.request("a", 0, body("one", session="a"), 0, 2900, head_ms=1000)
        self.run_.request("b", 0.5, body("two", session="b"), 0, 2900, head_ms=1000)
        self.run_.request("c", 5, body("three", session="c"), 2850, 50, head_ms=1000)
        report, _ = self.result()
        self.assertEqual(report["groups"]["first"]["real/simulated"],
                         {"hit/hit": 1, "hit/miss": 0, "miss/hit": 0, "miss/miss": 2})

    def test_a_request_with_a_round_is_compared_only_round_by_round(self):
        def fill(run):
            run.request("a", 0, body("one"), 0, 2900, retrieve_rounds=1)
            run.lines.append(dict(at_ms=T0 + 3000, request_id="a", dir="retrieve-round", round=1,
                                  body=json.dumps(body("one", "ask", "answer"))))
        fill(self.run_)
        report, _ = self.result()
        self.assertEqual(sum(g["turns"] for g in report["groups"].values()), 0)
        with tempfile.TemporaryDirectory() as scratch:
            run = Run(scratch)
            fill(run)
            run.rounds = [("a", 0, 2, 0, 2900), ("a", 1, 2, 2900, 20)]
            report = calibrate.report(calibrate.calibrate(run.write()))
            self.assertEqual(report["groups"]["first"]["real/simulated"]["miss/miss"], 1)
            self.assertEqual(report["groups"]["continuing"]["real/simulated"]["hit/hit"], 1)

    def test_the_command_reads_several_runs_at_once_and_changes_none(self):
        self.run_.request("a", 0, body("one"), 0, 2900)
        path = self.run_.write()

        def held():
            return {p.name: (p.read_bytes(), p.stat().st_mtime_ns) for p in path.iterdir()}

        before = held()
        # As a command: a worker process that is not forked (the default from
        # Python 3.14) finds the script by its path, and not a module loaded here.
        ran = subprocess.run(
            [sys.executable, str(SCRIPT), "--run", str(path), "--run", str(path),
             "--json", "--jobs", "2"],
            capture_output=True, text=True, timeout=60)
        self.assertEqual((ran.returncode, held()), (0, before), ran.stderr)
        self.assertEqual(json.loads(ran.stdout)["total"]["groups"]["first"]["turns"], 2)


if __name__ == "__main__":
    unittest.main()
