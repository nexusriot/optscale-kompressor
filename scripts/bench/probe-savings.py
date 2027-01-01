#!/usr/bin/env python3
"""Three questions only the provider can answer, for docs/design/CACHE-SAVINGS.md.

    python3 scripts/bench/probe-savings.py additions --dry-run
    ANTHROPIC_API_KEY=…    python3 scripts/bench/probe-savings.py thinking
    ANTHROPIC_AUTH_TOKEN=… python3 scripts/bench/probe-savings.py siblings http://localhost:8080

* **additions** (step 1.7): does adding `diagnostics`, or the
  `thinking-binding-controls` beta header, to a request cost its cached prefix?
  For each: write a prefix, read it back unchanged, read it with the addition.
* **thinking** (step 2.1): what does the provider do with a thinking block when
  what came before it changes? (a) the same compressed history twice, (b) the
  compressed history, then the original, (c) a hidden retrieve round, then the
  next turn without it. Each under `prefix_mismatch_behavior: "error"`; (b) also
  with the setting left out, as a client that does not know it sends.
* **siblings** (step 5.5): four requests with one new opening. `together` sends
  them at once: against the provider every one writes, and against a Kompressor
  with `proxy.sibling_gate = "on"` one should. `at headers` sends three the
  moment the first one's response headers arrive, which is when the gate lets
  them go: against the provider, all three should read.

It uses the caller's own credentials and COSTS MONEY: `--dry-run` prints the
requests and an upper estimate, and sends nothing. Under a minute each. Nothing
in CI runs it. `additions` and `thinking` are meant for the provider itself, not
for Kompressor, which would rewrite what is being compared.

Exits 0 when the question is answered, whichever way; 1 when it is not; 2 on
wrong usage. Standard library only.

  MODEL=…   the model to ask (default claude-opus-5-6)
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import sys
import threading
import urllib.error
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "harbor"))
from prices import WRITE_5M, price  # noqa: E402

BINDING = "thinking-binding-controls-2026-08-01"
BOUND = "bound to a different conversation"
# About 5,000 tokens at the least a line can be, over every model's minimum.
RULES, MOST_PER_RULE = 350, 25
ANSWER_TOKENS = 3_000


@dataclass
class Reply:
    status: int
    body: dict = field(default_factory=dict)

    @property
    def usage(self) -> dict:
        return self.body.get("usage") or {}

    @property
    def read(self) -> int:
        return self.usage.get("cache_read_input_tokens") or 0

    @property
    def wrote(self) -> int:
        return self.usage.get("cache_creation_input_tokens") or 0

    @property
    def bound(self) -> bool:
        return self.status == 400 and BOUND in json.dumps(self.body)


class SameHostOnly(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the credentials to wherever it points."""

    def redirect_request(self, *_args, **_kwargs):
        return None


class Client:
    def __init__(self, base: str, headers: dict):
        self.url, self.headers = f"{base.rstrip('/')}/v1/messages", headers
        self.opener = urllib.request.build_opener(SameHostOnly)

    def send(self, body: dict, beta: str | None = None, on_headers=None) -> Reply:
        headers = {**self.headers, **({"anthropic-beta": beta} if beta else {})}
        ask = urllib.request.Request(self.url, data=json.dumps(body).encode(), headers=headers)
        try:
            with self.opener.open(ask, timeout=180) as reply:
                if on_headers:
                    on_headers()
                raw = reply.read()
                return Reply(reply.status, opening_of(raw) if body.get("stream") else json.loads(raw))
        except urllib.error.HTTPError as e:
            raw = e.read(4_000)
            try:
                return Reply(e.code, json.loads(raw))
            except ValueError:
                return Reply(e.code, {"error": raw.decode(errors="replace")})


def opening_of(raw: bytes) -> dict:
    """The message a stream's `message_start` carries."""
    for line in raw.splitlines():
        if line.startswith(b"data:"):
            event = json.loads(line[5:])
            if event.get("type") == "message_start":
                return event["message"]
    return {}


def opening(tag: str) -> list[dict]:
    text = f"Probe {tag}.\n" + "\n".join(
        f"Rule {n}: answer the question that was asked and nothing else." for n in range(RULES))
    return [{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]


def small(model: str, tag: str, **more) -> dict:
    return {"model": model, "max_tokens": 1, "system": opening(tag),
            "messages": [{"role": "user", "content": "Reply with the word ok."}], **more}


# --- additions

ADDITIONS = {
    "diagnostics": ({"diagnostics": {"previous_message_id": None}}, None),
    "the thinking header": ({}, BINDING),
}


def additions(client: Client, model: str, say) -> bool:
    answered = True
    for name, (extra, beta) in ADDITIONS.items():
        body = small(model, str(uuid.uuid4()))
        first, again = client.send(body), client.send(body)
        added = client.send({**body, **extra}, beta)
        say(f"  {name}: wrote {first.wrote}, read back {again.read}, "
            f"read with the addition {added.read} (HTTP {added.status})")
        if not first.wrote or not again.read or added.status != 200:
            say(f"{name}: no answer: a control failed")
            answered = False
        elif added.read >= again.read:
            say(f"{name}: free. Adding it keeps the cached prefix.")
        else:
            say(f"{name}: costs the cache. Never add it to a conversation under way.")
    return answered


# --- thinking

ORIGINAL = "\n".join(f"12:00:{n % 60:02} worker {n % 7} finished job {n * 31 % 97}" for n in range(60))
COMPRESSED = ORIGINAL[:400] + "\n[... 52 lines omitted; retrieve: ref:k_AAAAAAAAAAAA]"
RETRIEVE = {"name": "optscale_kompressor_retrieve", "description": "Fetch omitted lines by ref.",
            "input_schema": {"type": "object", "properties": {"ref": {"type": "string"}},
                             "required": ["ref"]}}
PUZZLE = ("Think it through step by step before answering: which worker finished the job with "
          "the highest number in the lines you can see, and is that number prime?")


def thinking_request(model: str, messages: list, policy: str | None) -> dict:
    thinking = {"type": "adaptive"}
    if policy:
        thinking["block_binding"] = {"prefix_mismatch_behavior": policy}
    return {"model": model, "max_tokens": ANSWER_TOKENS, "thinking": thinking,
            "tools": [RETRIEVE], "messages": messages}


def thinks(reply: Reply) -> bool:
    return any(block.get("type") in ("thinking", "redacted_thinking")
               for block in reply.body.get("content") or [])


def outcome(reply: Reply) -> str:
    if reply.bound:
        return "400, bound to a different conversation"
    if reply.status != 200:
        return f"HTTP {reply.status}: {json.dumps(reply.body)[:200]}"
    kinds = [entry.get("type") for entry in reply.body.get("input_transformations") or []]
    return "200" + (f", {', '.join(sorted(map(str, kinds)))}" if kinds else ", nothing dropped")


def thinking(client: Client, model: str, say) -> bool:
    def ask(messages, policy="error"):
        return client.send(thinking_request(model, messages, policy), BINDING if policy else None)

    say_more = {"role": "user", "content": "Thanks. Reply with the word ok."}
    opened = [{"role": "user", "content": f"{PUZZLE}\n\n{COMPRESSED}"}]
    first = ask(opened)
    if first.status != 200 or not thinks(first):
        say(f"no answer: the first turn gave no thinking block ({outcome(first)})")
        return False
    turn = {"role": "assistant", "content": first.body["content"]}
    calls = [block for block in first.body["content"] if block.get("type") == "tool_use"]
    results = [{"type": "tool_result", "tool_use_id": call["id"], "content": ORIGINAL}
               for call in calls]
    follow = {"role": "user", "content": [*results, {"type": "text", "text": say_more["content"]}]}
    original = copy.deepcopy(opened)
    original[0]["content"] = f"{PUZZLE}\n\n{ORIGINAL}"
    same = ask([*opened, turn, follow])
    changed = ask([*original, turn, follow])
    unset = ask([*original, turn, follow], None)
    say(f"(a) the same compressed bytes twice: {outcome(same)}")
    say(f"(b) compressed, then the original:   {outcome(changed)}")
    say(f"(b) the same, setting left out:      {outcome(unset)}")

    asked = [{"role": "user", "content": f"Call the retrieve tool with the ref in this output "
                                         f"first, then: {PUZZLE}\n\n{COMPRESSED}"}]
    called = ask(asked)
    calls = [block for block in called.body.get("content") or [] if block.get("type") == "tool_use"]
    if not calls:
        say("(c) no answer: the model did not call the tool; run it again")
        return False
    hidden = [{"role": "assistant", "content": called.body["content"]},
              {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call["id"],
                                            "content": ORIGINAL} for call in calls]}]
    final = ask([*asked, *hidden])
    if final.status != 200 or not thinks(final) or any(
            block.get("type") == "tool_use" for block in final.body["content"]):
        say("(c) no answer: the answer after the round held no thinking block; run it again")
        return False
    last = {"role": "assistant", "content": final.body["content"]}
    kept = ask([*asked, *hidden, last, say_more])
    vanished = ask([*asked, last, say_more])
    say(f"(c) a retrieve round, kept:          {outcome(kept)}")
    say(f"(c) a retrieve round, vanished:      {outcome(vanished)}")
    # With the bytes unchanged nothing may fail, or the rest proves nothing.
    return same.status == 200 and kept.status == 200


# --- siblings

COPIES = 4


def siblings(client: Client, model: str, say) -> bool:
    def verdict(name: str, replies: list[Reply]) -> bool:
        writes = sum(1 for reply in replies if reply.wrote)
        reads = sum(1 for reply in replies if reply.read)
        say(f"{name}: {writes} wrote the opening, {reads} read it")
        return all(reply.status == 200 for reply in replies)

    body = small(model, str(uuid.uuid4()), stream=True)
    with ThreadPoolExecutor(COPIES) as pool:
        together = list(pool.map(client.send, [body] * COPIES))
        body = small(model, str(uuid.uuid4()), stream=True)
        begun = threading.Event()
        leader = pool.submit(client.send, body, None, begun.set)
        begun.wait(60)
        followers = list(pool.map(client.send, [body] * (COPIES - 1)))
        ok = verdict("together", together)
        return verdict("at headers", [leader.result(), *followers]) and ok


PROBES = {
    # What it sends, for the estimate: cached prefixes and answers.
    "additions": (additions, 3 * len(ADDITIONS), 0),
    "thinking": (thinking, 0, 8),
    "siblings": (siblings, 2 * COPIES, 0),
}


def estimate(model: str, name: str) -> float | None:
    """Dollars if every request wrote its whole prefix and every answer ran to
    its limit."""
    rates = price(model)
    if rates is None:
        return None
    _, prefixes, answers = PROBES[name]
    return (prefixes * RULES * MOST_PER_RULE * rates[0] * WRITE_5M
            + answers * (ANSWER_TOKENS * rates[4] + 3 * ANSWER_TOKENS * rates[0])) / 1e6


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("probe", choices=PROBES)
    ap.add_argument("base", nargs="?", default="https://api.anthropic.com")
    ap.add_argument("--dry-run", action="store_true", help="print the estimate; send nothing")
    args = ap.parse_args(argv)
    model = os.environ.get("MODEL") or "claude-opus-5-6"
    run, prefixes, answers = PROBES[args.probe]
    most = estimate(model, args.probe)
    print(f"{args.probe}: {prefixes + answers} requests to {model}, at most "
          + (f"${most:.2f}" if most is not None else "an unknown price"))
    if args.dry_run:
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
    try:
        return 0 if run(Client(args.base, headers), model, print) else 1
    except (OSError, ValueError, KeyError) as e:
        print(f"FAIL: {type(e).__name__}: {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
