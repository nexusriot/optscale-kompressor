"""Offline checks of the price table: python3 -m unittest discover -s scripts/harbor -p 'test_*.py'."""
import unittest

import prices


class Prices(unittest.TestCase):
    def test_the_longest_id_wins_and_a_routed_id_is_the_same_model(self):
        self.assertEqual(prices.priced_as("claude-opus-5-6-20261101"), "claude-opus-5-6")
        self.assertEqual(prices.priced_as("claude-opus-5-20260601"), "claude-opus-5")
        self.assertEqual(prices.price("anthropic/claude-fable-5-2"),
                         prices.price("claude-fable-5-2"))

    def test_a_row_is_priced_from_its_multiples(self):
        for got, want in zip(prices.price("claude-opus-5-6"), (4.0, 0.20, 5.0, 8.0, 20.0)):
            self.assertAlmostEqual(got, want)
        self.assertAlmostEqual(prices.price("claude-sonnet-5-5")[1], 0.10)
        self.assertEqual(prices.read_rate("claude-fable-5-2"), 0.025)

    def test_an_unknown_model_has_no_price(self):
        self.assertIsNone(prices.price("gpt-5"))
        self.assertIsNone(prices.price(None))
        self.assertIsNone(prices.row_dollars(dict(model="gpt-5", prompt_tokens=1)))
        self.assertEqual(prices.read_rate("gpt-5"), 0.1)
        self.assertEqual(prices.min_cacheable("gpt-5"), 1024)

    def test_a_long_haiku_prompt_is_priced_whole_at_the_long_rate(self):
        row = dict(model="claude-haiku-5-5", prompt_tokens=1_000, cache_read_tokens=99_000)
        self.assertAlmostEqual(prices.row_dollars(row), (1_000 * 0.10 + 99_000 * 0.01) / 1e6)
        row["cache_write_tokens"] = 1
        self.assertAlmostEqual(prices.row_dollars(row),
                               (1_000 * 0.50 + 99_000 * 0.05 + 0.625) / 1e6)

    def test_the_minimum_prefix_is_the_models_own(self):
        self.assertEqual(prices.min_cacheable("claude-opus-5-6"), 512)
        self.assertEqual(prices.min_cacheable("claude-opus-4-8"), 1024)


if __name__ == "__main__":
    unittest.main()
