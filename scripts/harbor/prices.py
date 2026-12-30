"""List prices of the Anthropic models, and what one request cost.

One table for every script here and for the Rust cache simulator,
`fixtures/anthropic-prices.json`, so a price change lands in all of them. The
proxy's own tables stay in its code and are held to the same file by a test in
each crate. Standard library only.
"""

from __future__ import annotations

import json
from pathlib import Path

TABLE = json.loads((Path(__file__).resolve().parents[2] / "fixtures" / "anthropic-prices.json")
                   .read_text(encoding="utf-8"))
WRITE_5M, WRITE_1H = TABLE["write_5m"], TABLE["write_1h"]


def _row(entry: dict, read: float) -> tuple[float, ...]:
    inp = entry["input"]
    return (inp, inp * read, inp * WRITE_5M, inp * WRITE_1H, entry["output"])


# $/MTok: input, cache read, 5m write, 1h write, output
PRICE = {model: _row(entry, entry["read"]) for model, entry in TABLE["models"].items()}
# The same for a request whose prompt is longer than the first number.
OVER = {model: (entry["over"]["prompt_tokens"], _row(entry["over"], entry["read"]))
        for model, entry in TABLE["models"].items() if "over" in entry}

USAGE = ("prompt_tokens", "cache_read_tokens", "cache_write_tokens", "completion_tokens")


def priced_as(model: str | None) -> str | None:
    """The table's id for `model`: the longest that starts it, with
    `anthropic/<id>` read as `<id>`. None for a model it does not hold."""
    model = (model or "").removeprefix("anthropic/")
    return max((known for known in PRICE if model.startswith(known)), key=len, default=None)


def price(model: str | None, prompt_tokens: int = 0) -> tuple[float, ...] | None:
    """`PRICE`'s row for a request of `prompt_tokens`, cache reads and writes
    included, or None if the model has no price."""
    known = priced_as(model)
    if known is None:
        return None
    limit, over = OVER.get(known, (None, None))
    return over if limit is not None and prompt_tokens > limit else PRICE[known]


def read_rate(model: str | None) -> float:
    """A cache read as a multiple of the model's uncached input price. The
    usual tenth for a model the table does not hold, as in `CachePrices`."""
    known = priced_as(model)
    return TABLE["models"][known]["read"] if known else 0.1


def min_cacheable(model: str | None) -> int:
    """The shortest prefix, in tokens, the provider caches for `model`."""
    entry = TABLE["models"].get(priced_as(model), {})
    return entry.get("min_cacheable", TABLE["unknown_min_cacheable"])


def row_dollars(row, model=None):
    """What one `proxy_requests` row cost, or None if its model has no price.

    `model` stands in for a row that did not record its own. A row with no
    usage at all cost nothing whatever its model, so it is 0.0, not None.

    One-hour writes cost 2x input, five-minute ones 1.25x; the split is
    recorded from schema v11, and `cache_write_1h_tokens` is a share OF
    `cache_write_tokens`, not an addition to it. Without it every write is
    priced five-minute, which under-prices a run that asked for one-hour
    entries.
    """
    if not any(row.get(field) for field in USAGE):
        return 0.0
    fresh, read_tokens, written = (row.get(field) or 0 for field in USAGE[:3])
    rates = price(row.get("model") or model, fresh + read_tokens + written)
    if rates is None:
        return None
    inp, read, w5, w1h, out = rates
    hour = min(row.get("cache_write_1h_tokens") or 0, written)
    return (fresh * inp + read_tokens * read
            + (written - hour) * w5 + hour * w1h
            + (row.get("completion_tokens") or 0) * out) / 1e6
