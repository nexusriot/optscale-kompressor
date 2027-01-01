#!/usr/bin/env python3
"""Where the money of a `stats.db`'s Anthropic traffic went, and which part of
it was a cached prefix written twice.

    scripts/bench/cache-ledger.py <stats.db> [--days N] [--to-ms T] [--tenant T] [--json]

Five tables, as in `docs/design/CACHE-SAVINGS.md` (its Appendix A has the
reasoning):

* **the bill**: list prices of cache reads, both lengths of cache write, output
  and uncached input. A subscription does not pay these; they are weights.
* **where writes come from**: first requests, new turns by lifetime, turns with
  a retrieve round, requests with a shorter history, and the prefix written
  again.
* **the prefix written again**, by cause. Within one conversation and model, in
  time order and without pings, a turn lost `min(previous prompt - this read,
  this write)` tokens, counted from 1,000 up. Only a request that continues the
  one before it (`prefix_json.continues`) can lose anything. A turn with a
  retrieve round sums several requests in one row, so it and the turn after it
  are left out.

* **openings a sibling was writing**: first requests that `proxy.sibling_gate`
  held, or would have, and what the ones that missed the opening wrote of it.
  Empty for a log from before the setting.
* **thinking blocks lost**: each dropped block once, on the request where the
  number its conversation reports went up, by what happened there. The causes
  are those of `/prefix`; "first seen" is a conversation that arrived with them,
  as one does after its client compacted it. Counted in blocks, not dollars, and
  empty where the client does not ask for `input_transformations`.

A timeout is a request with no `optimization_events` row, or one whose row says
`timed_out`. The first is all an older build leaves.

The database is opened read-only. Standard library only, no network.
"""

from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "harbor"))
import prices  # noqa: E402

DAY_MS = 86_400_000
LEAST_LOSS = 1_000
FIVE_MINUTES_MS, HOUR_MS = 300_000, 3_600_000

BILL = ("cache reads", "one-hour writes", "output", "five-minute writes", "uncached input")
BETA = 16  # the bit of `drift_in` and `drift_out` for the beta header
CAUSES = ("timed out", "after a timeout", "idle over an hour", "idle 5 to 60 minutes",
          "under five minutes, other")

ROWS = """
SELECT p.time_ms, p.request_id, p.conversation, p.model, p.keep_warm, p.retrieve_rounds,
       p.prompt_tokens, p.cache_read_tokens, p.cache_write_tokens, p.cache_write_1h_tokens,
       p.completion_tokens, p.prefix_json, p.status, o.request_id AS event, {outcome} AS outcome
FROM proxy_requests p
LEFT JOIN optimization_events o ON o.id = (
    SELECT MAX(id) FROM optimization_events WHERE request_id = p.request_id AND tenant = p.tenant)
WHERE p.api_family = 'anthropic_messages' AND p.tenant = :tenant
  AND p.time_ms >= :start AND p.time_ms < :end
ORDER BY p.time_ms, p.id
"""


def split(row: dict) -> dict[str, float] | None:
    """The row's cost by part of the bill, or None for a model with no price."""
    fresh, read, wrote = (row[field] or 0 for field in
                          ("prompt_tokens", "cache_read_tokens", "cache_write_tokens"))
    rates = prices.price(row["model"], fresh + read + wrote)
    if rates is None:
        return None
    hour = min(row["cache_write_1h_tokens"] or 0, wrote)
    return {
        "uncached input": fresh * rates[0] / 1e6,
        "cache reads": read * rates[1] / 1e6,
        "five-minute writes": (wrote - hour) * rates[2] / 1e6,
        "one-hour writes": hour * rates[3] / 1e6,
        "output": (row["completion_tokens"] or 0) * rates[4] / 1e6,
    }


def rewrite_dollars(row: dict, lost: int) -> float:
    """What `lost` tokens of `row`'s write cost, at the row's own mix of
    lifetimes."""
    parts = split(row)
    wrote = row["cache_write_tokens"] or 0
    if parts is None or not wrote:
        return 0.0
    return (parts["five-minute writes"] + parts["one-hour writes"]) * lost / wrote


def timed_out(row: dict) -> bool:
    return row["event"] is None or row["outcome"] == "timed_out"


def cause(row: dict, previous: dict) -> str:
    idle = row["time_ms"] - previous["time_ms"]
    if timed_out(row):
        return CAUSES[0]
    if timed_out(previous):
        return CAUSES[1]
    if idle > HOUR_MS:
        return CAUSES[2]
    return CAUSES[3] if idle > FIVE_MINUTES_MS else CAUSES[4]


def newly_dropped(seen: dict, before: int | None) -> int:
    """Blocks this request lost that the one before it (`before`) had not."""
    now = seen["thinking_dropped"]
    if before is None:
        # Under way before the window opened: what it had lost is not new.
        return 0 if seen.get("compared") else now
    return max(now - before, 0)


def drop_cause(seen: dict) -> str:
    if seen.get("thinking_prefix"):
        return seen["thinking_prefix"].replace("_", " ")
    if (seen.get("drift_out") or 0) & ~BETA:
        return "another change of the proxy's"
    if (seen.get("drift_in") or 0) & ~BETA:
        return "a change of the client's"
    return "unexplained" if seen.get("compared") else "first seen with them"


def ledger(rows: list[dict]) -> dict:
    """The tables over `rows`, which are in time order."""
    bill: dict[str, float] = defaultdict(float)
    sources: dict[str, list[float]] = defaultdict(lambda: [0, 0.0])
    lost: dict[str, list[float]] = defaultdict(lambda: [0, 0.0])
    siblings: dict[str, list[float]] = defaultdict(lambda: [0, 0.0])
    by_model: dict[str, float] = defaultdict(float)
    thinking: dict[str, list[int]] = defaultdict(lambda: [0, 0])
    dropped: dict[str, int] = {}
    pings = unpriced = 0.0
    last: dict[tuple, dict] = {}

    def add(table: dict, key: str, dollars: float) -> None:
        table[key][0] += 1
        table[key][1] += dollars

    for row in rows:
        seen = json.loads(row["prefix_json"] or "{}")
        if (row["conversation"] and not row["keep_warm"]
                and seen.get("thinking_dropped") is not None):
            new = newly_dropped(seen, dropped.get(row["conversation"]))
            dropped[row["conversation"]] = seen["thinking_dropped"]
            if new:
                entry = thinking[drop_cause(seen)]
                entry[0] += 1
                entry[1] += new
        parts = split(row)
        if parts is None:
            unpriced += 1
            continue
        if seen.get("sibling"):
            opening = seen.get("sibling_opening") or 0
            if (row["cache_read_tokens"] or 0) * 2 < opening:
                missed = min(opening, row["cache_write_tokens"] or 0)
                add(siblings, f"{seen['sibling']}, missed", rewrite_dollars(row, missed))
            else:
                add(siblings, f"{seen['sibling']}, read", 0.0)
        for part, dollars in parts.items():
            bill[part] += dollars
        if row["keep_warm"]:
            pings += sum(parts.values())
            continue
        written = parts["five-minute writes"] + parts["one-hour writes"]
        key = (row["conversation"], prices.priced_as(row["model"]))
        previous = last.get(key) if row["conversation"] else None
        if row["prompt_tokens"] is None:
            continue
        last[key] = row
        if row["retrieve_rounds"] or (previous and previous["retrieve_rounds"]):
            add(sources, "a retrieve round, or the turn after", written)
            continue
        if previous is None:
            add(sources, "first request of a conversation", written)
            continue
        if not seen.get("continues"):
            add(sources, "requests with a shorter history", written)
            continue
        again = 0.0
        prompt = sum(previous[field] or 0 for field in
                     ("prompt_tokens", "cache_read_tokens", "cache_write_tokens"))
        tokens = min(prompt - (row["cache_read_tokens"] or 0), row["cache_write_tokens"] or 0)
        if tokens > LEAST_LOSS:
            again = rewrite_dollars(row, tokens)
            why = cause(row, previous)
            add(lost, why, again)
            add(sources, "prefix lost and written again", again)
            if why in CAUSES[:2]:
                by_model[prices.priced_as(row["model"])] += again
        hour = parts["one-hour writes"] > parts["five-minute writes"]
        add(sources, f"new turns, {'one-hour' if hour else 'five-minute'}", written - again)
    return {
        "requests": len(rows),
        "unpriced": int(unpriced),
        "total": sum(bill.values()),
        "pings": pings,
        "bill": {part: bill[part] for part in BILL},
        "writes": {name: {"turns": int(count), "dollars": dollars}
                   for name, (count, dollars) in
                   sorted(sources.items(), key=lambda item: -item[1][1])},
        "lost": {name: {"turns": int(lost[name][0]), "dollars": lost[name][1]} for name in CAUSES},
        "siblings": {name: {"turns": int(count), "dollars": dollars}
                     for name, (count, dollars) in sorted(siblings.items())},
        "thinking": {name: {"turns": turns, "blocks": blocks}
                     for name, (turns, blocks) in
                     sorted(thinking.items(), key=lambda item: -item[1][1])},
        "timeouts_by_model": dict(sorted(by_model.items(), key=lambda item: -item[1])),
    }


def load(path: str, start: int, end: int, tenant: str) -> list[dict]:
    db = sqlite3.connect(f"file:{Path(path).resolve()}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    columns = {row[1] for row in db.execute("PRAGMA table_info(optimization_events)")}
    query = ROWS.format(outcome="o.outcome" if "outcome" in columns else "NULL")
    try:
        return [dict(row) for row in
                db.execute(query, {"start": start, "end": end, "tenant": tenant})]
    finally:
        db.close()


def show(report: dict) -> None:
    total = report["total"] or 1.0
    print(f"{report['requests']:,} requests, pings included; "
          f"{report['unpriced']:,} of a model with no price\n")
    print("The bill")
    for part, dollars in report["bill"].items():
        print(f"  {part:<38}{dollars:>10,.1f}{dollars / total:>8.1%}")
    print(f"  {'total':<38}{report['total']:>10,.1f}   (pings {report['pings']:,.1f})\n")
    for title, table in (("Where cache writes come from", report["writes"]),
                         ("Prefix lost and written again", report["lost"]),
                         ("Openings a sibling was writing", report["siblings"])):
        if not table:
            continue
        print(title)
        for name, entry in table.items():
            print(f"  {name:<38}{entry['turns']:>8,}{entry['dollars']:>10,.1f}")
        print()
    if report["thinking"]:
        print("Thinking blocks lost (turns, blocks)")
        for name, entry in report["thinking"].items():
            print(f"  {name:<38}{entry['turns']:>8,}{entry['blocks']:>10,}")
        print()
    for model, dollars in report["timeouts_by_model"].items():
        print(f"  timeouts and the turns after, {model}: {dollars:,.1f}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("database")
    parser.add_argument("--days", type=float, default=14)
    parser.add_argument("--to-ms", type=int, help="end of the window; the newest row by default")
    parser.add_argument("--tenant", default="")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    end = args.to_ms
    if end is None:
        db = sqlite3.connect(f"file:{Path(args.database).resolve()}?mode=ro", uri=True)
        end = (db.execute("SELECT MAX(time_ms) FROM proxy_requests").fetchone()[0] or 0) + 1
        db.close()
    report = ledger(load(args.database, int(end - args.days * DAY_MS), end, args.tenant))
    if args.json:
        json.dump(report, sys.stdout, indent=2)
        print()
    else:
        show(report)
    return 0


if __name__ == "__main__":
    sys.exit(main())
