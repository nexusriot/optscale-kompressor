#!/usr/bin/env python3
"""What does reading a prompt cache entry renew? Two questions, one live run.

    python3 scripts/bench/probe-renewal.py --dry-run
    ANTHROPIC_API_KEY=…    python3 scripts/bench/probe-renewal.py
    ANTHROPIC_AUTH_TOKEN=… python3 scripts/bench/probe-renewal.py https://gateway.example

1. **prefix**: does reading a later entry renew an earlier one it contains?
   Write A and B at five minutes, read through B alone at minute 4, ask for A at
   minute 8. (S4.1 in docs/design/CACHE-SIMULATORS.md.)
2. **hour**: does an entry written at one hour keep its hour when a request reads
   it under a five-minute marker? Write at one hour, read at five minutes at
   minute 1, read again at minute 11. (F3, §13.3.)

Each question has controls, without which a hit or a miss would prove nothing:
an entry nobody read must be gone, one that was read must still be there. The
cache is best effort, so each series runs `--repeat` times on prefixes of its
own, and an answer counts only if every repeat gives it.

It uses the caller's own credentials and COSTS MONEY: `--dry-run` prints the
timeline and an upper estimate, and sends nothing. It takes a little over eleven
minutes. Nothing in CI runs it. Point it at the provider, not at Kompressor,
which chooses lifetimes and keeps entries warm itself.

Exits 0 when both questions are answered, whichever way; 1 when one is not; 2 on
wrong usage. Standard library only.

  MODEL=…   the model to ask (default claude-opus-5-5)
  BETA=…    an `anthropic-beta` header to send, as the client under test does
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "harbor"))
from prices import WRITE_1H, WRITE_5M, price  # noqa: E402

# Lines in one cached block. A line is 14 to 25 tokens, by words or by the bytes
# per token of `promptcache.py`: the least keeps a block over every model's
# minimum, the most is what the estimate uses.
RULES = 350
LEAST_PER_RULE, MOST_PER_RULE = 14, 25
# Seconds a request may be late before its answer stops meaning anything. The
# tightest gap is minute 4 to minute 8 against a five-minute lifetime.
LATE_S = 45
HIT, MISS = "hit", "miss"


@dataclass
class Step:
    minute: float
    series: str
    name: str
    body: dict
    # Cached tokens this may write, by lifetime, for the estimate.
    writes: str
    blocks: int
    # What it must show for the series to mean anything; None for the question.
    expect: str | None


def block(tag: str, ttl: str | None) -> dict:
    text = f"Probe {tag}.\n" + "\n".join(
        f"Rule {n}: answer the question that was asked and nothing else." for n in range(RULES))
    out = {"type": "text", "text": text}
    if ttl:
        out["cache_control"] = {"type": "ephemeral", "ttl": ttl}
    return out


def request(model: str, *blocks: dict) -> dict:
    return {"model": model, "max_tokens": 1, "stream": False, "system": list(blocks),
            "messages": [{"role": "user", "content": "Reply with the word ok."}]}


def timeline(model: str, repeat: int) -> list[Step]:
    steps = []

    def series(name: str, *rows) -> None:
        for minute, step, blocks, expect in rows:
            ttl = next(b["cache_control"]["ttl"] for b in blocks if "cache_control" in b)
            steps.append(Step(minute, name, step, request(model, *blocks), ttl, len(blocks), expect))

    for n in range(1, repeat + 1):
        a, b = f"A {uuid.uuid4()}", f"B {uuid.uuid4()}"
        both = [block(a, "5m"), block(b, "5m")]
        # A is asked for first at minute 8: reading B again might renew it.
        series(f"prefix/{n}",
               (0, "write A and B", both, MISS),
               (4, "read through B only", [block(a, None), block(b, "5m")], HIT),
               (8, "ask for A", [block(a, "5m")], None),
               (8, "ask for B", [block(a, None), block(b, "5m")], HIT))
        a, b = f"A {uuid.uuid4()}", f"B {uuid.uuid4()}"
        series(f"prefix-control/{n}",
               (0, "write A and B", [block(a, "5m"), block(b, "5m")], MISS),
               (8, "ask for A, never read", [block(a, "5m")], MISS))
        a = f"A {uuid.uuid4()}"
        series(f"hour/{n}",
               (0, "write at one hour", [block(a, "1h")], MISS),
               (1, "read at five minutes", [block(a, "5m")], HIT),
               (11, "read again", [block(a, "5m")], None))
        a = f"A {uuid.uuid4()}"
        series(f"hour-control/{n}",
               (0, "write at one hour", [block(a, "1h")], MISS),
               (11, "first read", [block(a, "5m")], HIT))
        a = f"A {uuid.uuid4()}"
        series(f"five-minute-control/{n}",
               (0, "write at five minutes", [block(a, "5m")], MISS),
               (1, "read at five minutes", [block(a, "5m")], HIT),
               (11, "read again", [block(a, "5m")], MISS))
    # Stable: within a minute, a series keeps its order.
    return sorted(steps, key=lambda step: step.minute)


def estimate(model: str, steps: list[Step]) -> float | None:
    """Dollars if every request wrote all it marks: nothing it can cost more."""
    rates = price(model)
    if rates is None:
        return None
    return sum(s.blocks * RULES * MOST_PER_RULE * rates[0]
               * (WRITE_1H if s.writes == "1h" else WRITE_5M) for s in steps) / 1e6


class Failed(Exception):
    pass


class SameHostOnly(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the credentials to wherever it points."""

    def redirect_request(self, *_args, **_kwargs):
        return None


def sender(base: str, headers: dict):
    opener = urllib.request.build_opener(SameHostOnly)

    def send(body: dict) -> dict:
        ask = urllib.request.Request(f"{base.rstrip('/')}/v1/messages",
                                     data=json.dumps(body).encode(), headers=headers)
        try:
            with opener.open(ask, timeout=120) as reply:
                return json.load(reply).get("usage") or {}
        except urllib.error.HTTPError as e:
            raise Failed(f"HTTP {e.code}: {e.read(300).decode(errors='replace')}") from e
        except (OSError, ValueError) as e:
            raise Failed(str(e)) from e

    return send


def run(steps: list[Step], send, now=time.time, sleep=time.sleep, minute_s: float = 60,
        say=print) -> tuple[dict[str, str], list[str]]:
    """Send every step at its minute. Returns what each question's step showed,
    by series, and what went wrong with a control."""
    answers, wrong = {}, []
    start = now()
    for step in steps:
        due = start + step.minute * minute_s
        # Wall clock and in short naps: a suspended laptop must show as late.
        while (left := due - now()) > 0:
            sleep(min(left, 10))
        late = now() - due
        usage = send(step.body)
        read = usage.get("cache_read_input_tokens") or 0
        wrote = usage.get("cache_creation") or {}
        saw = HIT if read else MISS
        say(f"  {step.minute:>4} min  {step.series:<22} {step.name:<24} {saw:<4} "
            f"read {read}, wrote {wrote.get('ephemeral_5m_input_tokens', 0)} at 5m, "
            f"{wrote.get('ephemeral_1h_input_tokens', 0)} at 1h")
        where = f"{step.series}, {step.name}"
        if late > LATE_S / 60 * minute_s:
            wrong.append(f"{where}: sent {late:.0f} s late")
        if step.expect is None:
            answers[step.series] = saw
        elif saw != step.expect:
            wrong.append(f"{where}: a {saw}, where only a {step.expect} makes sense")
        if step.minute == 0 and not wrote.get(f"ephemeral_{step.writes}_input_tokens"):
            wrong.append(f"{where}: nothing was written at {step.writes}")
    return answers, wrong


QUESTIONS = {
    "prefix": {
        HIT: "reading a later entry renews the earlier one it contains.\n"
             "  The model does the same.",
        MISS: "reading a later entry leaves the earlier one to expire.\n"
              "  The model does NOT do this: renew only the entry read and those at the\n"
              "  request's own breakpoints (§8.1).",
    },
    "hour": {
        HIT: "a one-hour entry keeps its hour when read at five minutes.\n"
             "  The model does the same.",
        MISS: "a one-hour entry read at five minutes lives five minutes more.\n"
              "  The model does NOT do this: restore the old rule for that case, and drop the\n"
              "  saving of §13.3.",
    },
}


def verdicts(answers: dict[str, str], wrong: list[str]) -> dict[str, str | None]:
    """What each question's repeats agree on; None where they or a control do not."""
    out = {}
    for question in QUESTIONS:
        seen = {saw for series, saw in answers.items() if series.split("/")[0] == question}
        controls = (question, "five-minute") if question == "hour" else (question,)
        spoilt = any(line.startswith(controls) for line in wrong)
        out[question] = seen.pop() if len(seen) == 1 and not spoilt else None
    return out


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("base", nargs="?", default="https://api.anthropic.com")
    ap.add_argument("--repeat", type=int, default=2, help="times to run each series (default 2)")
    ap.add_argument("--dry-run", action="store_true", help="print the timeline; send nothing")
    ap.add_argument("--minute-seconds", type=float, default=60, help=argparse.SUPPRESS)
    args = ap.parse_args(argv)
    if args.repeat < 1:
        ap.error("--repeat must be at least 1")
    model = os.environ.get("MODEL") or "claude-opus-5-5"
    steps = timeline(model, args.repeat)
    most = estimate(model, steps)
    print(f"{len(steps)} requests to {model} over {steps[-1].minute} minutes, at most "
          + (f"${most:.2f}" if most is not None else "an unknown price"))
    if args.dry_run:
        for step in steps:
            print(f"  {step.minute:>4} min  {step.series:<22} {step.name:<24} "
                  f"{'the question' if step.expect is None else 'expect a ' + step.expect}")
        return 0

    headers = {"content-type": "application/json", "anthropic-version": "2023-06-01",
               "user-agent": "cache-probe"}
    if key := os.environ.get("ANTHROPIC_API_KEY"):
        headers["x-api-key"] = key
    elif token := os.environ.get("ANTHROPIC_AUTH_TOKEN"):
        headers["authorization"] = f"Bearer {token}"
    else:
        print("set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN", file=sys.stderr)
        return 2
    if beta := os.environ.get("BETA"):
        headers["anthropic-beta"] = beta
    try:
        answers, wrong = run(steps, sender(args.base, headers), minute_s=args.minute_seconds)
    except Failed as e:
        print(f"FAIL: {e}")
        return 1
    for line in wrong:
        print(f"FAIL: {line}")
    found = verdicts(answers, wrong)
    for question, saw in found.items():
        print(f"{question}: " + (QUESTIONS[question][saw] if saw else
                                 "no answer: the repeats disagree or a control failed"))
    return 0 if all(found.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
