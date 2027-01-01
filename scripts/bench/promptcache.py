"""A provider's prompt cache, computed from the bodies it is sent.

The Python half of one model with two implementations. The other is the Rust
test support, `crates/kompressor-proxy/tests/support/cachesim.rs`, whose module
docs give the evidence for each rule; both are held to
`fixtures/cachesim-vectors.json`, so a rule changed in one alone fails the
other's tests. In short, for an Anthropic Messages body:

* The prompt is one block per resident tool, system block and content block, in
  that order. `cache_control` is not content, Claude Code's billing header is
  not in the prompt, and a deferred tool is rendered in the block whose
  `tool_reference` loads it.
* A `cache_control` on a block, at any depth, makes it a breakpoint; one on the
  body marks the last block that can hold one. Every breakpoint past the hit
  writes an entry, from the model's minimum length up.
* A lookup walks back from each breakpoint over `LOOKBACK` positions, a run of
  parallel `tool_use` or `tool_result` blocks being one.
* An entry can be read once the response that wrote it has started, and until
  its own lifetime has passed since a request last wrote or read it. A read
  renews the entry it found and every live one inside it.

OpenAI caches automatically: every prefix is written, and reads are reported
from `OPENAI_MIN_CACHED` tokens in steps of `OPENAI_STEP`.

Tokens are estimated from bytes. Standard library only.
"""

from __future__ import annotations

import hashlib
import json
import sys
from dataclasses import dataclass, field
from pathlib import Path

# The model table is the Harbor scripts', and lives beside them.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "harbor"))
from prices import min_cacheable  # noqa: E402

FIVE_MINUTES_MS, ONE_HOUR_MS = 300_000, 3_600_000
# Positions a lookup covers, the breakpoint's own block being the first.
LOOKBACK = 20
MAX_BREAKPOINTS = 4
# OpenAI caches nothing below this many prompt tokens, then in steps of this.
OPENAI_MIN_CACHED, OPENAI_STEP = 1024, 128
OPENAI_CHARS_PER_TOKEN = 4
# Bytes per thousand tokens. Tools and system: what the provider read where only
# they were cached, 2.80 bytes a token on Opus 4.8, 5 and 5.5 in the saved runs
# and 2.77 to 2.94 on five models in a live log. Messages: fitted by
# `cachesim-calibrate.py` so that whole prompts come to what the saved runs were
# billed, within 5% on each model.
OPENING_BYTES_PER_KTOKEN = 2_800
MESSAGE_BYTES_PER_KTOKEN = 2_900
# What a client or a model wrote as data: a `cache_control` or a
# `tool_reference` in there is not the API's.
OPAQUE = ("input", "input_schema")


@dataclass
class Block:
    text: str
    # "tool", "system", or the message's role.
    role: str
    type: str | None = None
    # Which message it is in; None for tools and system.
    message: int | None = None
    # The lifetime each `cache_control` in it asks for.
    marks: list[int] = field(default_factory=list)

    @property
    def tokens(self) -> int:
        rate = OPENING_BYTES_PER_KTOKEN if self.message is None else MESSAGE_BYTES_PER_KTOKEN
        return -(-len(self.text.encode()) * 1000 // rate)

    @property
    def can_be_marked(self) -> bool:
        return self.type not in ("thinking", "redacted_thinking")


def canonical(value) -> str:
    # Keys in the order sent: the provider caches what it is sent, and an
    # object written in another order is another prompt.
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def unmarked(value):
    """The value as the provider caches it: the breakpoint is not content, and
    it moves to the newest turn on every request."""
    if isinstance(value, dict):
        return {k: v if k in OPAQUE else unmarked(v)
                for k, v in value.items() if k != "cache_control"}
    if isinstance(value, list):
        return [unmarked(v) for v in value]
    return value


def lifetime(control: dict) -> int:
    return ONE_HOUR_MS if control.get("ttl") == "1h" else FIVE_MINUTES_MS


def marks(value) -> list[int]:
    """The lifetimes asked for by every `cache_control` in `value`."""
    if isinstance(value, dict):
        own = value.get("cache_control")
        own = [lifetime(own)] if isinstance(own, dict) else []
        return [ttl for k, v in value.items()
                if k not in OPAQUE and k != "cache_control" for ttl in marks(v)] + own
    if isinstance(value, list):
        return [ttl for v in value for ttl in marks(v)]
    return []


def is_deferred(tool) -> bool:
    return isinstance(tool, dict) and tool.get("defer_loading") is True


def referenced(value) -> list[str]:
    """The tools named by the `tool_reference` blocks anywhere in `value`,
    except in a call's arguments, which the model wrote."""
    if isinstance(value, dict):
        if value.get("type") == "tool_reference":
            return [value.get("tool_name")]
        return [name for k, v in value.items() if k not in OPAQUE for name in referenced(v)]
    if isinstance(value, list):
        return [name for v in value for name in referenced(v)]
    return []


def is_billing_header(part) -> bool:
    text = part.get("text") if isinstance(part, dict) else None
    return isinstance(text, str) and text.startswith("x-anthropic-billing-header:")


def rendered(role: str, value, message: int | None = None) -> Block:
    text = canonical(value)
    found = []
    # Most blocks hold no marker, and this runs over whole histories.
    if '"cache_control"' in text:
        found = marks(value)
        text = canonical(unmarked(value))
    kind = value.get("type") if isinstance(value, dict) else None
    return Block(f"{role}:{text}", role, kind, message, found)


def listed(value) -> list:
    if value is None:
        return []
    return value if isinstance(value, list) else [value]


def as_blocks(content) -> list:
    return [{"type": "text", "text": content}] if isinstance(content, str) else listed(content)


def anthropic_blocks(body: dict) -> list[Block]:
    tools = listed(body.get("tools"))
    out = [rendered("tool", tool) for tool in tools if not is_deferred(tool)]
    out += [rendered("system", part) for part in as_blocks(body.get("system"))
            if not is_billing_header(part)]
    deferred = [tool for tool in tools if is_deferred(tool)]
    for index, message in enumerate(listed(body.get("messages"))):
        role = str(message.get("role") or "")
        for part in as_blocks(message.get("content")):
            block = rendered(role, part, index)
            if deferred and '"tool_reference"' in block.text:
                for name in referenced(part):
                    block.text += "".join(rendered("tool", tool).text for tool in deferred
                                          if tool.get("name") == name)
            out.append(block)
    return out


def automatic(body: dict, blocks: list[Block]) -> tuple[int, int] | None:
    """Where automatic caching, a `cache_control` on the body, puts its marker:
    the last block that can hold one, and the lifetime asked for."""
    control = body.get("cache_control")
    if not isinstance(control, dict):
        return None
    at = next((i for i in reversed(range(len(blocks))) if blocks[i].can_be_marked), None)
    return None if at is None else (at, lifetime(control))


def breakpoints_of(body: dict, blocks: list[Block]) -> list[tuple[int, int]]:
    """Every breakpoint in prompt order: its block and its lifetime."""
    out = [(i, max(block.marks)) for i, block in enumerate(blocks) if block.marks]
    auto = automatic(body, blocks)
    if auto and not blocks[auto[0]].marks:
        out = sorted([*out, auto])
    return out


def refusal(body: dict, blocks: list[Block]) -> str | None:
    """Why the API would answer this body's breakpoints with a 400, if it would."""
    asked = [ttl for block in blocks for ttl in block.marks]
    if auto := automatic(body, blocks):
        own = blocks[auto[0]].marks
        if own and own[-1] != auto[1]:
            return "automatic caching at another lifetime than the last block's own"
        if not own:
            asked.append(auto[1])
    if len(asked) > MAX_BREAKPOINTS:
        return f"{len(asked)} blocks with cache_control, of at most {MAX_BREAKPOINTS}"
    if any(a < b for a, b in zip(asked, asked[1:])):
        return "a ttl='1h' cache_control after a ttl='5m' one"
    return None


@dataclass
class Entry:
    expires: float
    ttl: int
    available_at: float


@dataclass
class Bill:
    """What the provider billed one request for."""

    fresh: int = 0
    read: int = 0
    write_5m: int = 0
    write_1h: int = 0
    # Leading blocks served from cache, and the leading blocks the last entry
    # written ends at: what the vectors compare, as neither depends on how
    # tokens are estimated.
    read_blocks: int = 0
    written_to_block: int = 0
    status: int = 200
    # The prefix hash at the end of each block, for telling misses apart.
    hashes: list[str] = field(default_factory=list, repr=False)
    ends: list[int] = field(default_factory=list, repr=False)

    @property
    def prompt(self) -> int:
        return self.fresh + self.read + self.write_5m + self.write_1h


class PromptCache:
    """The cache, across the requests of one replay.

    With `at_ms` on every call, entries expire and are readable as the
    provider's are. Without it nothing expires: `make replay-diff` has no
    elapsed time, and needs the same answer on every machine. The proxy decides
    some things from the reads it is told (`has_been_cached` keeps a rewrite
    that came out larger rather than break a prefix the provider holds), which
    is why that replay simulates a cache at all.
    """

    def __init__(self, strict: bool = False):
        # Never emptied: an entry that has expired says why a lookup missed.
        self.entries: dict[str, Entry] = {}
        self.strict = strict

    def usage(self, path: str, body: dict, at_ms: float | None = None) -> tuple[int, int, int]:
        """(uncached input, cache read, cache write) tokens for this request."""
        if path.endswith("/messages"):
            bill = self.bill(body, at_ms)
            return max(bill.fresh, 1), bill.read, bill.write_5m + bill.write_1h
        return self.openai(path, body)

    def bill(self, body: dict, at_ms: float | None = None, first_byte_ms: float = 0) -> Bill:
        """Bill one Messages request that arrives at `at_ms` and whose response
        starts `first_byte_ms` later, and remember what it wrote."""
        now = 0.0 if at_ms is None else at_ms
        blocks = anthropic_blocks(body)
        if self.strict and refusal(body, blocks):
            return Bill(status=400)
        breakpoints = breakpoints_of(body, blocks)
        # The model is the seed: caches are per model.
        digest = hashlib.sha256(str(body.get("model") or "").encode())
        bill = Bill()
        total = 0
        for block in blocks:
            digest.update(hashlib.sha256(block.text.encode()).digest())
            bill.hashes.append(digest.hexdigest())
            total += block.tokens
            bill.ends.append(total)

        def live(i: int) -> bool:
            entry = self.entries.get(bill.hashes[i])
            return entry is not None and entry.available_at <= now < entry.expires

        hit = max((i for at, _ in breakpoints
                   if (i := next(filter(live, reach(blocks, at)), None)) is not None), default=-1)
        if hit >= 0:
            bill.read, bill.read_blocks = bill.ends[hit], hit + 1
            # A read restarts an entry's own lifetime, whatever this request
            # asks for: the entry read, and every live one it contains, marked
            # by this request or not (`probe-renewal.py`, 2026-12-30).
            if at_ms is not None:
                for i in filter(live, range(hit + 1)):
                    entry = self.entries[bill.hashes[i]]
                    entry.expires = now + entry.ttl

        minimum = min_cacheable(body.get("model"))
        done = bill.read
        for at, ttl in breakpoints:
            end = bill.ends[at]
            if at <= hit or end < minimum:
                continue
            if ttl == ONE_HOUR_MS:
                bill.write_1h += end - done
            else:
                bill.write_5m += end - done
            self.write(bill.hashes[at], now, ttl, first_byte_ms, at_ms)
            done, bill.written_to_block = end, at + 1
        bill.fresh = total - done
        return bill

    def write(self, key: str, now: float, ttl: int, first_byte_ms: float,
              at_ms: float | None) -> None:
        available = now + first_byte_ms
        before = self.entries.get(key)
        # Written twice while neither could be read: the first to start serves.
        if before is not None and now < before.expires:
            available = min(available, before.available_at)
        self.entries[key] = Entry(float("inf") if at_ms is None else now + ttl, ttl, available)

    def openai(self, path: str, body: dict) -> tuple[int, int, int]:
        if path.endswith("/responses"):
            parts = listed(body.get("tools")) + listed(body.get("instructions")) + listed(body.get("input"))
        else:
            parts = listed(body.get("tools")) + listed(body.get("messages"))
        digest = hashlib.sha256(str(body.get("model")).encode())
        read_chars = total = 0
        for part in parts:
            text = json.dumps(unmarked(part), sort_keys=True, ensure_ascii=False)
            digest.update(text.encode())
            total += len(text)
            if digest.hexdigest() in self.entries:
                read_chars = total
            self.entries[digest.hexdigest()] = Entry(float("inf"), 0, 0)
        read = read_chars // OPENAI_CHARS_PER_TOKEN
        read = 0 if read < OPENAI_MIN_CACHED else read - read % OPENAI_STEP
        return max(total // OPENAI_CHARS_PER_TOKEN, 1) - read, read, 0


def reach(blocks: list[Block], at: int):
    """The blocks a lookup from the breakpoint at `at` checks, nearest first."""
    position = 1
    for i in range(at, -1, -1):
        if i < at:
            here, after = blocks[i], blocks[i + 1]
            together = (here.type == after.type and here.type in ("tool_use", "tool_result")
                        and here.message == after.message)
            position += not together
            if position > LOOKBACK:
                return
        yield i
