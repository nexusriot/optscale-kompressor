#!/usr/bin/env python3
"""How far the simulated prompt cache is from the real one, on captured runs.

    scripts/bench/cachesim-calibrate.py --run runs/<job> [--run …] [--json] [--explain N]

A run made with `KOMPRESSOR_BODY_CAPTURE` holds every body the proxy sent
(`kompressor-bodies.jsonl`) and what the provider reported for each
(`kompressor-stats.db`). This bills the bodies through `PromptCache`, on the
run's own clock, and compares: did each request read the cache where the
provider says it did, and if not, which rule of the model is responsible.

* Every `proxy->upstream` body, retrieve round and keep-warm ping is billed, in
  time order, one cache per run. A ping is taken from its `proxy_requests` row,
  which holds when it was sent; the capture's own line is stamped when it was
  answered, and captures made before those lines existed have none. It is billed
  as the body of the request it re-sends.
* A response starts `first_head_ms` after its request (`timing_json`), or where
  that was not recorded, when it ended.
* A request with a retrieve round is billed and not compared, because its row
  sums several rounds, unless `retrieve_round_usage` holds each one.
* A conversation is its metadata, model and first message; its first request in
  a run is reported apart, because the real cache also holds what ran before.
* A hit is a read of at least half the prompt.

A miss the provider did not have is put down to the entry having `expired`, not
having `started` answering yet, being `out of lookback`, or `never written`; a
hit it did not have, to a `sibling in flight` when another request with the same
opening had been sent and was not finished, or `other`.

The runs are only read: the database and its write-ahead log are copied to a
temporary directory first, because opening one in place can write beside it.
Standard library only.
"""

from __future__ import annotations

import argparse
import json
import shutil
import sqlite3
import sys
import tempfile
from collections import Counter, defaultdict
from concurrent.futures import ProcessPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import promptcache  # noqa: E402
from promptcache import PromptCache, canonical, unmarked  # noqa: E402

BODIES, STATS = "kompressor-bodies.jsonl", "kompressor-stats.db"
GROUPS = ("continuing", "first")


@dataclass
class Request:
    """One body sent upstream."""

    request_id: str
    at_ms: float
    body: dict
    first_byte_ms: float = 0.0
    done_ms: float = 0.0
    # (fresh, read, written) tokens the provider reported, where comparable.
    real: tuple[int, int, int] | None = None
    ping: bool = False


@dataclass
class Tally:
    """What a run, or several, came to."""

    # group -> [real read, real prompt, simulated read, simulated prompt]
    tokens: dict = field(default_factory=lambda: {g: [0, 0, 0, 0] for g in GROUPS})
    # (group, real hit, simulated hit) -> requests
    cells: Counter = field(default_factory=Counter)
    misses: Counter = field(default_factory=Counter)
    hits: Counter = field(default_factory=Counter)
    # model -> [real tokens, simulated tokens, opening bytes, message bytes]
    sizes: dict = field(default_factory=dict)
    pings: Counter = field(default_factory=Counter)
    explained: list = field(default_factory=list)

    def add(self, other: Tally) -> None:
        for group in GROUPS:
            self.tokens[group] = [a + b for a, b in zip(self.tokens[group], other.tokens[group])]
        for name in ("cells", "misses", "hits", "pings"):
            getattr(self, name).update(getattr(other, name))
        for model, sizes in other.sizes.items():
            self.sizes[model] = [a + b for a, b in zip(self.sizes.get(model, [0] * 4), sizes)]
        self.explained += other.explained


def rows_of(run: Path) -> tuple[dict[str, dict], dict[str, list[dict]]]:
    """`proxy_requests` by request id, and `retrieve_round_usage` where kept."""
    with tempfile.TemporaryDirectory() as scratch:
        for suffix in ("", "-wal"):
            source = run / (STATS + suffix)
            if source.exists():
                shutil.copyfile(source, Path(scratch) / (STATS + suffix))
        db = sqlite3.connect(Path(scratch) / STATS)
        db.row_factory = sqlite3.Row
        rows = {row["request_id"]: dict(row) for row in db.execute(
            "SELECT * FROM proxy_requests WHERE api_family = 'anthropic_messages' ORDER BY id")}
        rounds: dict[str, list[dict]] = defaultdict(list)
        if db.execute("SELECT 1 FROM sqlite_master WHERE name = 'retrieve_round_usage'").fetchone():
            for row in db.execute("SELECT * FROM retrieve_round_usage ORDER BY request_id, round"):
                rounds[row["request_id"]].append(dict(row))
        db.close()
    return rows, rounds


def ok(row: dict) -> bool:
    return row.get("status") is not None and 200 <= row["status"] < 300


def usage_of(row: dict, fresh: str) -> tuple[int, int, int] | None:
    usage = tuple(row.get(name) or 0 for name in (fresh, "cache_read_tokens", "cache_write_tokens"))
    return usage if sum(usage) else None


def requests_of(run: Path) -> tuple[list[Request], Counter]:
    """Everything the provider was sent in this run, in the order it was."""
    rows, rounds = rows_of(run)
    requests: list[Request] = []
    sent: dict[str, dict] = {}
    pings = Counter()
    captured_pings = set()
    with (run / BODIES).open(encoding="utf-8") as lines:
        for line in lines:
            # Most of a capture is the answers. The direction follows the ids,
            # ahead of the body.
            if '"upstream->client"' in line[:400] or '"client->proxy"' in line[:400]:
                continue
            try:
                record = json.loads(line)
            except ValueError:
                continue
            request_id = record.get("request_id") or ""
            if record.get("dir") == "keep-warm":
                captured_pings.add(request_id)
                continue
            if record.get("dir") not in ("proxy->upstream", "retrieve-round"):
                continue
            try:
                body = json.loads(record.get("body") or "")
            except ValueError:
                continue
            if not isinstance(body, dict) or not isinstance(body.get("messages"), list) \
                    or "max_tokens" not in body:
                continue
            row = rows.get(request_id, {})
            at = float(record["at_ms"])
            request = Request(request_id, at, body, done_ms=at)
            number = record.get("round") or 0
            if number == 0:
                sent[request_id] = body
                if row:
                    timing = json.loads(row.get("timing_json") or "{}")
                    request.done_ms = max(at, row["time_ms"] + (row.get("total_ms") or 0.0))
                    head = timing.get("first_head_ms")
                    starts = request.done_ms if head is None else row["time_ms"] + head
                    request.first_byte_ms = max(0.0, starts - at)
            own = {usage["round"]: usage for usage in rounds.get(request_id, ())}
            if number in own:
                request.real = usage_of(own[number], "input_tokens")
            elif number == 0 and row and ok(row) and not row.get("retrieve_rounds"):
                request.real = usage_of(row, "prompt_tokens")
            requests.append(request)
    for request_id, row in rows.items():
        parent, found, _ = request_id.rpartition(".keepwarm")
        if not found:
            continue
        if parent not in sent or not ok(row):
            pings["not replayed"] += 1
            continue
        pings["in the capture" if request_id in captured_pings else "from stats.db alone"] += 1
        requests.append(Request(request_id, float(row["time_ms"]), sent[parent], ping=True,
                                first_byte_ms=row.get("total_ms") or 0.0))
    requests.sort(key=lambda request: request.at_ms)
    return requests, pings


def conversation_of(body: dict) -> str:
    first = body["messages"][0] if body["messages"] else None
    return canonical([body.get("metadata"), body.get("model"), unmarked(first)])


def cause_of_miss(before: dict, bill, now: float) -> tuple[str, str]:
    """Why the model read under half of a prompt the provider read most of:
    (cause, detail). `before` is the entries as the request found them."""
    longest = next((i for i in reversed(range(len(bill.hashes))) if bill.hashes[i] in before), None)
    if longest is None or bill.ends[longest] * 2 < bill.prompt:
        return "never written", "" if longest is None else f"longest entry ends at block {longest + 1}"
    expires, ttl, available = before[bill.hashes[longest]]
    used = expires - ttl
    age = f"block {longest + 1}, used {(now - used) / 1000:.0f} s before"
    if now >= expires:
        name = "1h" if ttl > promptcache.FIVE_MINUTES_MS else "5m"
        over = "over" if now - used > promptcache.ONE_HOUR_MS else "under"
        return f"expired, {name} entry, {over} an hour", age
    if available > now:
        return "not started", age
    return "out of lookback", age


def calibrate(run: Path, explain: int = 0) -> Tally:
    tally = Tally()
    requests, tally.pings = requests_of(run)
    cache = PromptCache()
    seen: set[str] = set()
    # Hash of an opening -> when requests carrying it were sent and finished.
    flights: dict[str, list[tuple[float, float]]] = defaultdict(list)
    for request in requests:
        now = request.at_ms
        blocks = promptcache.anthropic_blocks(request.body)
        # A look at the entries as they were: billing changes the ones it uses.
        before = {} if request.real is None else {
            key: (entry.expires, entry.ttl, entry.available_at)
            for key, entry in cache.entries.items()}
        bill = cache.bill(request.body, now, request.first_byte_ms)
        opening = next((bill.hashes[i] for i in reversed(range(len(blocks)))
                        if blocks[i].message is None), "")
        sibling = any(start <= now < end for start, end in flights[opening])
        if not request.ping:
            flights[opening].append((now, now + request.first_byte_ms))
        conversation = conversation_of(request.body)
        group = "first" if conversation not in seen else "continuing"
        if not request.ping:
            seen.add(conversation)
        if request.real is None:
            continue
        fresh, read, written = request.real
        prompt = fresh + read + written
        tokens = tally.tokens[group]
        for i, value in enumerate((read, prompt, bill.read, bill.prompt)):
            tokens[i] += value
        sizes = tally.sizes.setdefault(request.body.get("model"), [0] * 4)
        opening_bytes = sum(len(b.text.encode()) for b in blocks if b.message is None)
        message_bytes = sum(len(b.text.encode()) for b in blocks if b.message is not None)
        for i, value in enumerate((prompt, bill.prompt, opening_bytes, message_bytes)):
            sizes[i] += value
        real_hit, hit = read * 2 >= prompt, bill.read * 2 >= bill.prompt
        tally.cells[(group, real_hit, hit)] += 1
        if real_hit == hit:
            continue
        if real_hit:
            cause, detail = cause_of_miss(before, bill, now)
            tally.misses[(group, cause)] += 1
        else:
            cause, detail = ("sibling in flight" if sibling else "other"), ""
            tally.hits[(group, cause)] += 1
        if len(tally.explained) < explain:
            tally.explained.append(
                f"{run.name} {request.request_id} {group}: real {read}/{prompt}, "
                f"simulated {bill.read}/{bill.prompt} to block {bill.read_blocks} of "
                f"{len(blocks)}: {cause}" + (f" ({detail})" if detail else ""))
    return tally


def share(part: float, whole: float) -> float:
    return 100.0 * part / whole if whole else 0.0


def report(tally: Tally) -> dict:
    out: dict = {"pings": dict(tally.pings), "groups": {}, "models": {}}
    for group in GROUPS:
        read, prompt, sim_read, sim_prompt = tally.tokens[group]
        cells = {f"{'hit' if real else 'miss'}/{'hit' if sim else 'miss'}":
                 tally.cells[(group, real, sim)] for real in (True, False) for sim in (True, False)}
        turns = sum(cells.values())
        out["groups"][group] = {
            "turns": turns,
            "read_share_real": round(share(read, prompt), 2),
            "read_share_simulated": round(share(sim_read, sim_prompt), 2),
            "real/simulated": cells,
            "agreement": round(share(cells["hit/hit"] + cells["miss/miss"], turns), 2),
            "wrong_misses": {cause: n for (g, cause), n in tally.misses.most_common() if g == group},
            "wrong_hits": {cause: n for (g, cause), n in tally.hits.most_common() if g == group},
        }
    for model, (real, simulated, opening, messages) in sorted(tally.sizes.items()):
        out["models"][model] = {
            "real_tokens": real, "simulated_tokens": simulated,
            "error_pct": round(share(simulated - real, real), 2),
            "opening_bytes": opening, "message_bytes": messages,
            "bytes_per_token": round((opening + messages) / real, 3),
            # What the messages come to once the opening is taken at its rate.
            "message_bytes_per_token": round(
                messages / max(real - opening * 1000 / promptcache.OPENING_BYTES_PER_KTOKEN, 1), 3),
        }
    return out


def render(name: str, result: dict) -> str:
    lines = [name, "  pings: " + (", ".join(f"{n} {k}" for k, n in result["pings"].items()) or "none")]
    for group, r in result["groups"].items():
        cells = r["real/simulated"]
        lines.append(
            f"  {group:<11}{r['turns']:>6} turns  read share {r['read_share_real']:.1f}% real, "
            f"{r['read_share_simulated']:.1f}% simulated  agree {r['agreement']:.1f}%  "
            f"(real/simulated: {', '.join(f'{k} {n}' for k, n in cells.items())})")
        for label, causes in (("wrong misses", r["wrong_misses"]), ("wrong hits", r["wrong_hits"])):
            if causes:
                lines.append(f"    {label}: " + ", ".join(f"{n} {c}" for c, n in causes.items()))
    for model, m in result["models"].items():
        lines.append(f"  {model}: {m['bytes_per_token']} bytes per real token "
                     f"({m['message_bytes_per_token']} in messages); simulated tokens "
                     f"{m['error_pct']:+.1f}%")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--run", action="append", required=True, type=Path, metavar="DIR",
                        help=f"a run's directory, holding {BODIES} and {STATS}; repeatable")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--explain", type=int, default=0, metavar="N",
                        help="print the first N disagreements of each run")
    parser.add_argument("--jobs", type=int, default=1, help="runs read at once")
    args = parser.parse_args(argv)
    for run in args.run:
        for name in (BODIES, STATS):
            if not (run / name).is_file():
                parser.error(f"{run} has no {name}")
    if args.jobs > 1:
        with ProcessPoolExecutor(args.jobs) as pool:
            tallies = list(pool.map(calibrate, args.run, [args.explain] * len(args.run)))
    else:
        tallies = [calibrate(run, args.explain) for run in args.run]
    total = Tally()
    for tally in tallies:
        total.add(tally)
    results = {str(run): report(tally) for run, tally in zip(args.run, tallies)}
    if args.json:
        print(json.dumps({"runs": results, "total": report(total),
                          "explained": total.explained}, indent=2))
        return 0
    if len(args.run) > 1:
        for name, result in results.items():
            print(render(name, result))
    print(render("total" if len(args.run) > 1 else str(args.run[0]), report(total)))
    for line in total.explained:
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
