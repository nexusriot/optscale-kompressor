"""`cache-ledger.py` against a database small enough to add up by hand."""

import contextlib
import importlib.util
import io
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("cache-ledger.py")
spec = importlib.util.spec_from_file_location("cache_ledger", SCRIPT)
ledger = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ledger)

MINUTE = 60_000


class LedgerTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.path = str(Path(self.dir.name) / "stats.db")
        self.db = sqlite3.connect(self.path)
        self.db.executescript("""
            CREATE TABLE proxy_requests (id INTEGER PRIMARY KEY, time_ms, tenant, request_id,
              api_family, conversation, model, keep_warm, retrieve_rounds, prompt_tokens,
              cache_read_tokens, cache_write_tokens, cache_write_1h_tokens, completion_tokens,
              prefix_json, status);
            CREATE TABLE optimization_events (id INTEGER PRIMARY KEY, tenant, request_id, outcome);
        """)
        self.count = 0

    def turn(self, minute, read, write, hour=0, event="compressed", continues=True, **other):
        self.count += 1
        row = {"time_ms": minute * MINUTE, "tenant": "", "request_id": f"r{self.count}",
               "api_family": "anthropic_messages", "conversation": "c",
               "model": "claude-opus-5-6", "keep_warm": 0, "retrieve_rounds": 0,
               "prompt_tokens": 0, "cache_read_tokens": read, "cache_write_tokens": write,
               "cache_write_1h_tokens": hour, "completion_tokens": 0,
               "prefix_json": json.dumps({"continues": continues}), "status": 200, **other}
        self.db.execute(f"INSERT INTO proxy_requests ({','.join(row)}) "
                        f"VALUES ({','.join('?' * len(row))})", list(row.values()))
        if event:
            self.db.execute("INSERT INTO optimization_events (tenant, request_id, outcome) "
                            "VALUES ('', ?, ?)", (row["request_id"], event))

    def report(self):
        self.db.commit()
        return ledger.ledger(ledger.load(self.path, 0, 10**15, ""))

    def test_each_loss_goes_to_its_cause(self):
        self.turn(0, 0, 100_000)
        self.turn(1, 100_000, 2_000)
        self.turn(2, 0, 104_000, event=None)            # an old build's timeout
        self.turn(3, 0, 104_000)                        # and the turn after it
        self.turn(4, 0, 104_000, event="timed_out")     # a new build's
        self.turn(5, 104_000, 500, event="compressed")
        self.turn(15, 0, 105_000)                       # idle ten minutes
        self.turn(115, 0, 105_000)                      # idle past the hour
        self.turn(116, 50_000, 55_000)                  # nothing known
        self.turn(117, 104_500, 700)                    # below the least loss
        report = self.report()
        self.assertEqual({name: entry["turns"] for name, entry in report["lost"].items()},
                         {"timed out": 2, "after a timeout": 1, "idle over an hour": 1,
                          "idle 5 to 60 minutes": 1, "under five minutes, other": 1})
        # 102,000 and 104,000 tokens written again at 1.25 x $4 per million.
        self.assertAlmostEqual(report["lost"]["timed out"]["dollars"], 206_000 * 5 / 1e6)

    def test_what_cannot_be_read_as_a_loss_is_left_out(self):
        self.turn(0, 0, 100_000)
        self.turn(1, 0, 101_000, keep_warm=1)           # a ping
        self.turn(2, 0, 90_000, continues=False)        # a side request
        self.turn(3, 0, 95_000, retrieve_rounds=1)      # several requests in one
        self.turn(4, 0, 96_000)                         # compared with that sum
        self.turn(5, 0, 96_000, model="claude-haiku-5-5")   # another cache
        self.turn(6, 0, 96_000, api_family="openai_chat")
        report = self.report()
        self.assertEqual(sum(entry["turns"] for entry in report["lost"].values()), 0)
        self.assertEqual(report["writes"]["a retrieve round, or the turn after"]["turns"], 2)
        self.assertEqual(report["writes"]["first request of a conversation"]["turns"], 2)

    def test_an_opening_missed_beside_a_sibling_is_priced(self):
        prefix = {"sibling": "would_hold", "sibling_opening": 20_000}
        self.turn(0, 0, 21_000, conversation="a", prefix_json=json.dumps(prefix))
        self.turn(0, 20_000, 1_000, conversation="b",
                  prefix_json=json.dumps({**prefix, "sibling": "held"}))
        found = self.report()["siblings"]
        self.assertEqual(found["held, read"], {"turns": 1, "dollars": 0.0})
        self.assertAlmostEqual(found["would_hold, missed"]["dollars"], 20_000 * 5 / 1e6)

    def test_a_dropped_block_counts_once(self):
        def turn(minute, conversation, dropped, **seen):
            seen = {"compared": True, "thinking_dropped": dropped, **seen}
            self.turn(minute, 0, 0, conversation=conversation, prefix_json=json.dumps(seen))
        turn(0, "a", 21, compared=False)
        turn(1, "a", 21)
        turn(2, "a", 23, thinking_prefix="retrieve_round")
        turn(3, "a", 24, drift_out=32)
        turn(4, "a", 25, drift_in=32)
        turn(5, "a", 26, drift_out=ledger.BETA)
        turn(6, "b", 9)                                 # under way before the window
        turn(7, "c", 16, compared=False, thinking_prefix="restart")
        found = {name: (entry["turns"], entry["blocks"])
                 for name, entry in self.report()["thinking"].items()}
        self.assertEqual(found, {
            "first seen with them": (1, 21), "restart": (1, 16), "retrieve round": (1, 2),
            "another change of the proxy's": (1, 1), "a change of the client's": (1, 1),
            "unexplained": (1, 1)})

    def test_the_bill_adds_up_and_an_hour_write_is_a_part_of_the_write(self):
        self.turn(0, 1_000_000, 100_000, hour=40_000, prompt_tokens=10, completion_tokens=1_000)
        report = self.report()
        self.assertAlmostEqual(report["bill"]["five-minute writes"], 60_000 * 5 / 1e6)
        self.assertAlmostEqual(report["bill"]["one-hour writes"], 40_000 * 8 / 1e6)
        self.assertAlmostEqual(report["bill"]["cache reads"], 0.2)
        self.assertAlmostEqual(report["total"], sum(report["bill"].values()))

    def test_the_command_reads_a_database_and_prints(self):
        self.turn(0, 0, 100_000)
        self.turn(1, 0, 100_000)
        self.db.commit()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            import sys
            argv, sys.argv = sys.argv, ["cache-ledger.py", self.path]
            try:
                self.assertEqual(ledger.main(), 0)
            finally:
                sys.argv = argv
        self.assertIn("under five minutes, other", out.getvalue())


if __name__ == "__main__":
    unittest.main()
