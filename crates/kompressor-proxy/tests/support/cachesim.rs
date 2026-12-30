//! A provider that caches the way Anthropic's prompt cache does, so a test can
//! ask what a conversation *would* have cost rather than what a mock was told
//! to report.
//!
//! Every other Anthropic test in this crate hands the proxy usage figures
//! written into the mock. That checks what the proxy does with an answer, and
//! says nothing about whether the bytes it sent would have been served from
//! cache. This computes the answer from the bytes:
//!
//! * The prompt is laid out in cache order — tools, then system, then messages
//!   — one block per tool, system block and content block, and each prefix is
//!   hashed. `cache_control` is left out of the hash, as it is not content.
//! * A block carrying `cache_control`, at any depth, is a breakpoint. One on the
//!   body itself is automatic caching: it marks the last block that can hold
//!   one. The lookup walks back over [`LOOKBACK`] positions from each breakpoint,
//!   itself the first, for an entry an earlier request wrote; a run of parallel
//!   `tool_use` or `tool_result` blocks is one position. The longest entry found
//!   is the cache read.
//! * Everything from there to the last breakpoint is written, each span at the
//!   lifetime of the breakpoint that closes it.
//! * An entry can be read once the response that wrote it has started
//!   ([`CacheSim::with_first_byte`]), so requests sent together each write it.
//! * A read restarts the lifetime an entry was written with, whatever the
//!   request asks for, both for the entry it found and for every live one
//!   inside it, marked by this request or not. `scripts/bench/probe-renewal.py`
//!   showed both on Opus 5.5 (2026-12-30).
//! * Prefixes shorter than the model's minimum are neither read nor written.
//! * Claude Code's billing header, a system block reading
//!   `x-anthropic-billing-header: cc_version=…`, is left out entirely. Its
//!   suffix changes from session to session, 81 values over the 917 requests
//!   of one 89-task run, yet every conversation's first request in that run
//!   read the same 13,658-token prefix of tools and system prompt from an
//!   entry another trial wrote. The provider does not key the cache on it.
//!   Counted as content, it kept conversations from sharing that prefix and
//!   tripled the simulated cache writes.
//! * A tool sent with `defer_loading: true` is not part of the tools section.
//!   Its definition is rendered where the conversation refers to it, in the
//!   block that carries the `tool_reference`, so loading one mid-conversation
//!   leaves everything before it cached. In 46 captured Harbor runs Claude Code
//!   loaded a deferred tool 99 times and no turn read back less for it; counted
//!   as a change to `tools`, each one was billed as a full rewrite. A toolset
//!   that defers through its `configs` is not modelled.
//!
//! `scripts/bench/promptcache.py` is this model in Python. Both are held to
//! `fixtures/cachesim-vectors.json`, one case per rule, and
//! `scripts/bench/cachesim-calibrate.py` holds the model to what the provider
//! billed for a captured run.
//!
//! Tokens are bytes of canonical JSON over a fitted rate. That is not Anthropic's
//! tokenizer, so the dollar figures are estimates; both arms of a comparison are
//! measured with the same ruler, which is what the comparison needs. The model
//! never answers anything but "ok", so output, retrieval rounds and extra agent
//! steps — the costs a model's *behaviour* adds — are outside what this measures.
//! Harbor runs remain the measure of those.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};
use wiremock::{Request, Respond, ResponseTemplate};

/// How many positions a lookup covers, the breakpoint's own being the first.
pub(crate) const LOOKBACK: usize = 20;
/// The most breakpoints a request may carry.
const MAX_BREAKPOINTS: usize = 4;
/// Bytes per thousand tokens of tools and system: what the provider read where
/// only they were cached, 2.80 bytes a token on three models of the saved runs.
const OPENING_BYTES_PER_KTOKEN: u64 = 2_800;
/// The same for messages, fitted so that whole prompts come to what the saved
/// runs were billed, within 5% on each model.
const MESSAGE_BYTES_PER_KTOKEN: u64 = 2_900;
/// What a client or a model wrote as data: a `cache_control` or a
/// `tool_reference` in there is not the API's.
const OPAQUE: [&str; 2] = ["input", "input_schema"];
/// Output tokens every answer reports. The same in every arm.
pub(crate) const OUTPUT_TOKENS: u64 = 1;

const FIVE_MINUTES_MS: u64 = 5 * 60 * 1000;
const ONE_HOUR_MS: u64 = 60 * 60 * 1000;

/// What the provider billed one request for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// Input neither read from nor written to the cache.
    pub fresh: u64,
    pub read: u64,
    pub write_5m: u64,
    pub write_1h: u64,
    /// Tokens up to the request's last breakpoint: what the *next* request of
    /// the same conversation should be able to read, if nothing it repeats has
    /// changed and the entry has not expired.
    pub frontier: u64,
    /// Leading blocks served from cache.
    pub read_blocks: usize,
    /// Leading blocks the last entry written ends at, or zero when nothing was
    /// written. With `read_blocks`, what the shared vectors compare: neither
    /// depends on how tokens are estimated.
    pub written_to_block: usize,
}

impl Usage {
    pub(crate) fn prompt(&self) -> u64 {
        self.fresh + self.read + self.write_5m + self.write_1h
    }
}

/// `fixtures/anthropic-prices.json`, the table the scripts price from too.
fn price_table() -> &'static Value {
    static TABLE: OnceLock<Value> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("../../../../fixtures/anthropic-prices.json"))
            .expect("the price table is JSON")
    })
}

/// The table's row for `model`: the longest id that starts it, with
/// `anthropic/<id>` read as `<id>`.
fn price_row(model: &str) -> Option<&'static Value> {
    let model = model.strip_prefix("anthropic/").unwrap_or(model);
    let models = price_table()["models"].as_object()?;
    models
        .iter()
        .filter(|(id, _)| model.starts_with(id.as_str()))
        .max_by_key(|(id, _)| id.len())
        .map(|(_, row)| row)
}

/// The shortest prefix the provider caches for `model`, in tokens.
fn min_cacheable(model: &str) -> u64 {
    price_row(model)
        .and_then(|row| row["min_cacheable"].as_u64())
        .or_else(|| price_table()["unknown_min_cacheable"].as_u64())
        .expect("the table names a minimum")
}

/// Published per-million-token prices, in dollars.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Prices {
    pub fresh: f64,
    pub read: f64,
    pub write_5m: f64,
    pub write_1h: f64,
}

impl Prices {
    /// Anthropic's list prices for `model`. An unknown model is priced as the
    /// most expensive row, which keeps a saving from looking larger than it
    /// is. A row's price for long prompts is not modelled.
    pub(crate) fn for_model(model: &str) -> Prices {
        let number = |value: &Value| value.as_f64().expect("a price");
        let table = price_table();
        let of = |row: &Value| {
            let input = number(&row["input"]);
            Prices {
                fresh: input,
                read: input * number(&row["read"]),
                write_5m: input * number(&table["write_5m"]),
                write_1h: input * number(&table["write_1h"]),
            }
        };
        price_row(model).map(of).unwrap_or_else(|| {
            let rows = table["models"].as_object().expect("models").values();
            rows.map(of)
                .max_by(|a, b| (a.fresh, a.read).partial_cmp(&(b.fresh, b.read)).unwrap())
                .expect("the table has rows")
        })
    }

    /// Input-side dollars for `usage`.
    pub(crate) fn input_cost(&self, usage: &Usage) -> f64 {
        (usage.fresh as f64 * self.fresh
            + usage.read as f64 * self.read
            + usage.write_5m as f64 * self.write_5m
            + usage.write_1h as f64 * self.write_1h)
            / 1e6
    }
}

/// Usage summed over many requests, with what it cost.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Ledger {
    pub requests: u64,
    pub usage: Usage,
    pub dollars: f64,
}

impl Ledger {
    pub(crate) fn add(&mut self, model: &str, usage: &Usage) {
        self.requests += 1;
        self.usage.fresh += usage.fresh;
        self.usage.read += usage.read;
        self.usage.write_5m += usage.write_5m;
        self.usage.write_1h += usage.write_1h;
        self.dollars += Prices::for_model(model).input_cost(usage);
    }

    /// Cache reads as a share of the billed prompt.
    pub(crate) fn read_share(&self) -> f64 {
        self.usage.read as f64 / self.usage.prompt().max(1) as f64
    }

    pub(crate) fn row(&self, name: &str) -> String {
        format!(
            "{name:<10} {:>5} req  prompt {:>10}  fresh {:>9}  read {:>10}  write5m {:>9}  write1h {:>9}  read share {:>6.2}%  input ${:.4}",
            self.requests,
            self.usage.prompt(),
            self.usage.fresh,
            self.usage.read,
            self.usage.write_5m,
            self.usage.write_1h,
            self.read_share() * 100.0,
            self.dollars,
        )
    }
}

/// A cached prefix, on the simulated clock.
#[derive(Clone, Copy)]
struct Entry {
    expires: u64,
    /// The lifetime it was written with, which a read restarts.
    ttl: u64,
    /// When the response that wrote it started.
    available_at: u64,
}

#[derive(Default)]
struct State {
    /// Entries by prefix hash.
    entries: HashMap<u64, Entry>,
    now_ms: u64,
    /// How long after a request its response starts. See
    /// [`CacheSim::with_first_byte`].
    first_byte_ms: u64,
    /// Refuse what the API refuses. See [`CacheSim::strict`].
    strict: bool,
    /// Every request answered, in order, with its model.
    log: Vec<(String, Usage)>,
}

/// The simulated provider. Clones share one cache.
#[derive(Clone, Default)]
pub(crate) struct CacheSim {
    state: Arc<Mutex<State>>,
}

impl CacheSim {
    pub(crate) fn new() -> CacheSim {
        CacheSim::default()
    }

    /// Start every response `ms` after its request, on the simulated clock and
    /// on the wire: until then what the request writes cannot be read. Zero,
    /// the default, makes an entry readable as soon as it is written.
    pub(crate) fn with_first_byte(self, ms: u64) -> CacheSim {
        self.state.lock().unwrap().first_byte_ms = ms;
        self
    }

    /// Answer breakpoints the API refuses — more than four, or a one-hour one
    /// after a five-minute one — with its 400 instead of billing them.
    pub(crate) fn strict(self) -> CacheSim {
        self.state.lock().unwrap().strict = true;
        self
    }

    /// Move the simulated clock forward.
    pub(crate) fn advance_ms(&self, ms: u64) {
        self.state.lock().unwrap().now_ms += ms;
    }

    /// Set the simulated clock, never backwards.
    pub(crate) fn at_ms(&self, ms: u64) {
        let mut state = self.state.lock().unwrap();
        state.now_ms = state.now_ms.max(ms);
    }

    /// Every request answered so far, in order.
    pub(crate) fn log(&self) -> Vec<(String, Usage)> {
        self.state.lock().unwrap().log.clone()
    }

    pub(crate) fn ledger(&self) -> Ledger {
        let mut ledger = Ledger::default();
        for (model, usage) in self.log() {
            ledger.add(&model, &usage);
        }
        ledger
    }

    /// Bill one Messages request against the cache and remember what it wrote.
    /// A body [`CacheSim::strict`] refuses is billed nothing and not logged.
    pub(crate) fn bill(&self, body: &Value) -> Usage {
        self.try_bill(body).unwrap_or_default()
    }

    /// [`CacheSim::bill`], or why the API would have answered 400.
    pub(crate) fn try_bill(&self, body: &Value) -> Result<Usage, String> {
        let blocks = blocks(body);
        let mut state = self.state.lock().unwrap();
        if state.strict
            && let Some(refusal) = refusal(body, &blocks)
        {
            return Err(refusal);
        }
        let model = body["model"].as_str().unwrap_or_default().to_string();
        let breakpoints = breakpoints(body, &blocks);
        let (hashes, cumulative) = prefixes(&model, &blocks);
        let total = cumulative.last().copied().unwrap_or(0);

        let now = state.now_ms;
        state.entries.retain(|_, entry| entry.expires > now);
        let readable = |state: &State, i: usize| {
            let entry = state.entries.get(&hashes[i]);
            entry.is_some_and(|entry| entry.available_at <= now)
        };
        // The longest live entry reachable from any breakpoint.
        let hit = breakpoints
            .iter()
            .filter_map(|&(at, _)| reach(&blocks, at).find(|&i| readable(&state, i)))
            .max();
        if let Some(hit) = hit {
            for hash in &hashes[..=hit] {
                if let Some(entry) = state.entries.get_mut(hash)
                    && entry.available_at <= now
                {
                    entry.expires = now + entry.ttl;
                }
            }
        }

        let read = hit.map_or(0, |i| cumulative[i]);
        let mut usage = Usage {
            read,
            read_blocks: hit.map_or(0, |i| i + 1),
            ..Usage::default()
        };
        let minimum = min_cacheable(&model);
        let mut written_to = read;
        for &(at, ttl) in &breakpoints {
            let end = cumulative[at];
            if hit.is_some_and(|hit| at <= hit) || end < minimum {
                continue;
            }
            let span = end - written_to;
            if ttl == ONE_HOUR_MS {
                usage.write_1h += span;
            } else {
                usage.write_5m += span;
            }
            // Written twice while neither could be read: the first to start
            // serves.
            let starts = now + state.first_byte_ms;
            let available_at = state
                .entries
                .get(&hashes[at])
                .map_or(starts, |entry| entry.available_at.min(starts));
            state.entries.insert(
                hashes[at],
                Entry {
                    expires: now + ttl,
                    ttl,
                    available_at,
                },
            );
            written_to = end;
            usage.written_to_block = at + 1;
        }
        usage.fresh = total - written_to;
        usage.frontier = breakpoints
            .last()
            .map_or(0, |&(at, _)| cumulative[at])
            .max(read);
        state.log.push((model, usage));
        Ok(usage)
    }
}

impl Respond for CacheSim {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let first_byte_ms = self.state.lock().unwrap().first_byte_ms;
        let usage = match self.try_bill(&body) {
            Ok(usage) => usage,
            Err(refusal) => {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "type": "error",
                    "error": {"type": "invalid_request_error", "message": refusal}
                }));
            }
        };
        let delay = std::time::Duration::from_millis(first_byte_ms);
        ResponseTemplate::new(200)
            .set_delay(delay)
            .set_body_json(json!({
                "id": "msg_sim",
                "type": "message",
                "role": "assistant",
                "model": body["model"],
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": usage.fresh,
                    "cache_read_input_tokens": usage.read,
                    "cache_creation_input_tokens": usage.write_5m + usage.write_1h,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": usage.write_5m,
                        "ephemeral_1h_input_tokens": usage.write_1h
                    },
                    "output_tokens": OUTPUT_TOKENS
                }
            }))
    }
}

/// One cacheable unit of the prompt.
struct Block {
    /// Canonical JSON, `cache_control` removed, with its role for messages.
    text: String,
    /// The block's own `type`.
    kind: String,
    /// Which message it is in; `None` for tools and system.
    message: Option<usize>,
    /// The lifetime each `cache_control` in it asks for.
    marks: Vec<u64>,
}

impl Block {
    fn new(role: &str, value: &Value, message: Option<usize>) -> Block {
        let mut marks = Vec::new();
        let value = unmarked(value, &mut marks);
        Block {
            text: format!("{role}:{value}"),
            kind: value["type"].as_str().unwrap_or_default().to_string(),
            message,
            marks,
        }
    }

    fn tokens(&self) -> u64 {
        let rate = match self.message {
            None => OPENING_BYTES_PER_KTOKEN,
            Some(_) => MESSAGE_BYTES_PER_KTOKEN,
        };
        (self.text.len() as u64 * 1000).div_ceil(rate)
    }

    /// Whether a `cache_control` may sit on it. Thinking is cached with what
    /// follows it and cannot be marked.
    fn can_be_marked(&self) -> bool {
        !matches!(self.kind.as_str(), "thinking" | "redacted_thinking")
    }
}

/// `value` without its `cache_control`s, whose lifetimes go to `marks`, the
/// innermost first.
fn unmarked(value: &Value, marks: &mut Vec<u64>) -> Value {
    match value {
        Value::Object(object) => {
            let kept = object
                .iter()
                .filter(|(key, _)| *key != "cache_control")
                .map(|(key, item)| {
                    let item = if OPAQUE.contains(&key.as_str()) {
                        item.clone()
                    } else {
                        unmarked(item, marks)
                    };
                    (key.clone(), item)
                })
                .collect();
            if let Some(control) = object.get("cache_control").filter(|c| c.is_object()) {
                marks.push(lifetime(control));
            }
            Value::Object(kept)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| unmarked(item, marks)).collect())
        }
        other => other.clone(),
    }
}

fn lifetime(control: &Value) -> u64 {
    if control["ttl"] == "1h" {
        ONE_HOUR_MS
    } else {
        FIVE_MINUTES_MS
    }
}

/// Where automatic caching, a `cache_control` on the body, puts its marker:
/// the last block that can hold one, and the lifetime asked for.
fn automatic(body: &Value, blocks: &[Block]) -> Option<(usize, u64)> {
    let control = body.get("cache_control").filter(|c| c.is_object())?;
    let at = blocks.iter().rposition(Block::can_be_marked)?;
    Some((at, lifetime(control)))
}

/// Every breakpoint in prompt order: its block and its lifetime.
fn breakpoints(body: &Value, blocks: &[Block]) -> Vec<(usize, u64)> {
    let marked = blocks.iter().enumerate();
    let mut out: Vec<(usize, u64)> = marked
        .filter_map(|(i, block)| Some((i, *block.marks.iter().max()?)))
        .collect();
    if let Some((at, ttl)) = automatic(body, blocks)
        && blocks[at].marks.is_empty()
    {
        out.push((at, ttl));
        out.sort_unstable();
    }
    out
}

/// Why the API would answer this body's breakpoints with a 400, if it would.
fn refusal(body: &Value, blocks: &[Block]) -> Option<String> {
    let mut asked: Vec<u64> = blocks.iter().flat_map(|b| b.marks.clone()).collect();
    if let Some((at, ttl)) = automatic(body, blocks) {
        match blocks[at].marks.last() {
            Some(own) if *own != ttl => {
                return Some(
                    "automatic caching at another lifetime than the last block's own".to_string(),
                );
            }
            Some(_) => {}
            None => asked.push(ttl),
        }
    }
    if asked.len() > MAX_BREAKPOINTS {
        return Some(format!(
            "{} blocks with cache_control, of at most {MAX_BREAKPOINTS}",
            asked.len()
        ));
    }
    asked
        .windows(2)
        .any(|pair| pair[0] < pair[1])
        .then(|| "a ttl='1h' cache_control after a ttl='5m' one".to_string())
}

/// The running hash and token count at the end of each block. The model is the
/// seed: caches are per model.
fn prefixes(model: &str, blocks: &[Block]) -> (Vec<u64>, Vec<u64>) {
    let mut hasher = DefaultHasher::new();
    model.hash(&mut hasher);
    let mut seed = hasher.finish();
    let mut total = 0;
    blocks
        .iter()
        .map(|block| {
            let mut hasher = DefaultHasher::new();
            seed.hash(&mut hasher);
            block.text.hash(&mut hasher);
            seed = hasher.finish();
            total += block.tokens();
            (seed, total)
        })
        .unzip()
}

/// The blocks a lookup from the breakpoint at `at` checks, nearest first.
fn reach(blocks: &[Block], at: usize) -> impl Iterator<Item = usize> {
    let mut position = 1;
    (0..=at).rev().take_while(move |&i| {
        if i < at {
            let (here, after) = (&blocks[i], &blocks[i + 1]);
            let together = matches!(here.kind.as_str(), "tool_use" | "tool_result")
                && here.kind == after.kind
                && here.message == after.message;
            position += usize::from(!together);
        }
        position <= LOOKBACK
    })
}

/// Claude Code's per-session billing header, which the provider does not
/// cache on.
fn is_billing_header(part: &Value) -> bool {
    part["text"]
        .as_str()
        .is_some_and(|text| text.starts_with("x-anthropic-billing-header:"))
}

fn is_deferred(tool: &Value) -> bool {
    tool["defer_loading"] == true
}

/// The tools rendered ahead of the system prompt: all but the deferred ones.
pub(crate) fn resident_tools(body: &Value) -> Vec<&Value> {
    let tools = body["tools"].as_array().into_iter().flatten();
    tools.filter(|tool| !is_deferred(tool)).collect()
}

/// The deferred definitions the provider renders inside `part`, one for each
/// `tool_reference` in it, however deep: a client's own search answers with
/// them in a `tool_result`, the server's in a `tool_search_tool_result`.
pub(crate) fn referenced_tools<'a>(body: &'a Value, part: &Value) -> Vec<&'a Value> {
    match part {
        Value::Object(object) if part["type"] == "tool_reference" => body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tool| is_deferred(tool) && Some(&tool["name"]) == object.get("tool_name"))
            .collect(),
        // What the model wrote as a call's arguments is not a reference.
        Value::Object(object) => object
            .iter()
            .filter(|(key, _)| !OPAQUE.contains(&key.as_str()))
            .flat_map(|(_, item)| referenced_tools(body, item))
            .collect(),
        Value::Array(items) => items
            .iter()
            .flat_map(|item| referenced_tools(body, item))
            .collect(),
        _ => Vec::new(),
    }
}

fn blocks(body: &Value) -> Vec<Block> {
    let mut out = Vec::new();
    for tool in resident_tools(body) {
        out.push(Block::new("tool", tool, None));
    }
    let text = |text: &str| json!({"type": "text", "text": text});
    match &body["system"] {
        Value::String(system) => out.push(Block::new("system", &text(system), None)),
        Value::Array(parts) => out.extend(
            parts
                .iter()
                .filter(|part| !is_billing_header(part))
                .map(|part| Block::new("system", part, None)),
        ),
        _ => {}
    }
    for (index, message) in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let role = message["role"].as_str().unwrap_or_default();
        match &message["content"] {
            Value::String(content) => out.push(Block::new(role, &text(content), Some(index))),
            Value::Array(parts) => out.extend(parts.iter().map(|part| {
                let mut rendered = Block::new(role, part, Some(index));
                for tool in referenced_tools(body, part) {
                    rendered.text.push_str(&Block::new("tool", tool, None).text);
                }
                rendered
            })),
            _ => {}
        }
    }
    out
}
