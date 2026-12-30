"""Offline checks of the simulated prompt cache: python3 -m unittest discover -s scripts/bench -p 'test_*.py'."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import promptcache  # noqa: E402
from promptcache import PromptCache  # noqa: E402

VECTORS = Path(__file__).resolve().parents[2] / "fixtures" / "cachesim-vectors.json"


class Vectors(unittest.TestCase):
    def test_every_vector_the_rust_model_is_held_to(self):
        cases = json.loads(VECTORS.read_text(encoding="utf-8"))
        self.assertTrue(cases)
        for case in cases:
            cache = PromptCache(strict=True)
            for number, step in enumerate(case["steps"]):
                bill = cache.bill(step["body"], step["at_ms"], step.get("first_byte_ms", 0))
                got = {"status": bill.status}
                if bill.status == 200:
                    got.update(read_blocks=bill.read_blocks, written_to_block=bill.written_to_block)
                with self.subTest(case=case["name"], step=number):
                    self.assertEqual(got, step["expect"])


class Clock(unittest.TestCase):
    BODY = {"model": "claude-opus-5-6", "max_tokens": 1, "messages": [
        {"role": "user", "content": [{"type": "text", "text": "a" * 4000,
                                      "cache_control": {"type": "ephemeral"}}]}]}

    def test_without_a_time_nothing_expires_and_with_one_it_does(self):
        timeless, timed = PromptCache(), PromptCache()
        for cache, times in ((timeless, (None, None)), (timed, (0, 300_000))):
            cache.usage("/v1/messages", self.BODY, times[0])
            read = cache.usage("/v1/messages", self.BODY, times[1])[1]
            self.assertEqual(read > 0, cache is timeless)

    def test_every_token_is_billed_once(self):
        cache = PromptCache()
        for _ in range(2):
            bill = cache.bill(self.BODY)
            self.assertEqual(bill.prompt, bill.ends[-1])

    def test_only_a_strict_cache_refuses(self):
        body = json.loads(json.dumps(self.BODY))
        body["messages"] = body["messages"] * (promptcache.MAX_BREAKPOINTS + 1)
        self.assertEqual(PromptCache().bill(body).status, 200)
        self.assertEqual(PromptCache(strict=True).bill(body).status, 400)


if __name__ == "__main__":
    unittest.main()
