//! The pass itself.

mod promote;
mod protect;
mod recall;

use protect::protection_for;
pub use recall::{compress_messages_from, recall_messages};

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::memo::{Made, Remembered};
use super::outcome::{CompressStats, decline_reason};
use super::read::{READ_AGAIN_MAX_TOKENS, ReadLedger, read_key};
use super::{Message, MessageContent, PrefixCache, Protection, RequestOptions};
use crate::crossturn::SeenText;
use crate::markers::{stale_read_marker, superseded_read_marker};
use crate::options::EngineOptions;
use crate::pipeline::compress_content;
use crate::read_lifecycle::{
    LedgerMessage, ReadDecision, ReadMessage, ReadState, classify_reads, decide_reads,
    reports_failure,
};
use crate::refs::{Mark, RefCollector, RefId, refs_in};
use crate::text::chars_len;
use crate::tokens::estimate_tokens;
use crate::types::{Context, Kind};

/// Compress a conversation in place.
pub fn compress_messages(
    messages: &mut [Message],
    opts: &EngineOptions,
    req: &RequestOptions,
    refs: &mut RefCollector,
) -> CompressStats {
    run(Pass::new(messages, opts, req, refs), messages, 0).0
}

/// Go through the messages from `from` on. The ones ahead of it are in place.
fn run(
    mut pass: Pass<'_>,
    messages: &mut [Message],
    from: usize,
) -> (CompressStats, Vec<Remembered>) {
    let (opts, req) = (pass.opts, pass.req);
    // Only a later eligible text can consult the cross-turn index. Keep
    // every earlier ordinal (including opaque messages) when it can.
    let last_fold = if opts.enable_cross_turn_dedup {
        messages
            .iter()
            .enumerate()
            .rfind(|(i, m)| {
                *i >= req.effective_frozen()
                    && (matches!(m.content, MessageContent::Text(_)) || m.meta.one_text_block)
                    && protection_for(*i, m, opts, req).is_none()
            })
            .map_or(0, |(i, _)| i)
    } else {
        0
    };
    for message in &messages[..from.min(last_fold)] {
        pass.show(message);
    }
    for index in from..messages.len() {
        pass.message(index, messages, index < last_fold);
    }
    let results = pass.results.take().unwrap_or_default();
    (pass.finish(), results)
}

/// What the messages of one request share as they are gone through in order.
struct Pass<'a> {
    opts: &'a EngineOptions,
    req: &'a RequestOptions<'a>,
    refs: &'a mut RefCollector,
    stats: CompressStats,
    /// The message in hand's own share of `stats`, and what else a later run
    /// needs in order to take its result as it is.
    made: Made,
    /// Every message's result so far, when the caller wants them.
    results: Option<Vec<Remembered>>,
    /// What each message is known by, for `results`. Empty without them.
    keys: Vec<super::memo::Key>,
    /// A hash of what the caller wants inline, for `results`.
    wanted: u64,
    /// Fragments of messages that were recalled, and their bytes.
    recalled_refs: (u32, u64),
    // Every handle an earlier message of this request elided, or carries from
    // an earlier elision. Taken before any keep-inline rollback, so a message's
    // answer depends only on the messages ahead of it, and those are the
    // prefix: the same history decides it the same way on every later turn.
    elided_before: BTreeSet<RefId>,
    // With a ledger nothing is classified here: its decisions are replayed,
    // and added to only on a run allowed to decide.
    ledger: Option<ReadLedger<'a>>,
    // Taken before anything is rewritten: a key names the message as it arrived.
    read_keys: Vec<u64>,
    // The net-cost gate's pins are found by the same key. Empty without a gate.
    gate_keys: Vec<u64>,
    decisions: BTreeMap<usize, ReadDecision>,
    read_states: BTreeMap<usize, ReadState>,
    preceding_user_text: String,
    // Every message's *emitted* text, in order, for the cross-message fold.
    // Emitted rather than received: a pointer may only name bytes the model
    // will actually see.
    seen: SeenText,
}

/// What the steps have made of the message in hand so far.
struct Work {
    role: String,
    /// What the read ledger holds about it.
    decision: Option<ReadDecision>,
    compressed_here: bool,
    applied: Vec<Kind>,
    gated_before: usize,
    /// Where the collector stood before anything of this message was elided.
    inline_mark: Mark,
    /// The content as it arrived, when a step may have to put it back.
    before_compression: Option<MessageContent>,
    /// The handles [`Pass::refuse_re_elision`] will not have elided again.
    read_again: Vec<RefId>,
    kept_inline: bool,
    kept_reason: &'static str,
}

impl Work {
    fn matured(&self) -> bool {
        self.decision == Some(ReadDecision::Matured)
    }
}

impl<'a> Pass<'a> {
    /// Settle what was decided about every file read before any message is
    /// rewritten.
    fn new(
        messages: &[Message],
        opts: &'a EngineOptions,
        req: &'a RequestOptions<'a>,
        refs: &'a mut RefCollector,
    ) -> Self {
        let ledger = req.read_ledger.filter(|_| opts.enable_stale_read);
        let read_keys: Vec<u64> = if ledger.is_some() {
            messages
                .iter()
                .enumerate()
                .map(|(index, message)| read_key(index, message))
                .collect()
        } else {
            Vec::new()
        };
        // The net-cost gate's pins are found by the same key, taken at the same
        // moment: before anything is rewritten.
        let gate_keys: Vec<u64> = match (&opts.elision_gate, ledger.is_some()) {
            (None, _) => Vec::new(),
            (Some(_), true) => read_keys.clone(),
            (Some(_), false) => messages
                .iter()
                .enumerate()
                .map(|(index, message)| read_key(index, message))
                .collect(),
        };
        let mut decisions: BTreeMap<usize, ReadDecision> = BTreeMap::new();
        if let Some(ledger) = ledger {
            for (index, key) in read_keys.iter().enumerate() {
                if let Some(decision) = ledger.decided.get(key) {
                    decisions.insert(index, *decision);
                }
            }
            if let Some(policy) = ledger.decide {
                let view: Vec<LedgerMessage> = messages
                    .iter()
                    .map(|m| LedgerMessage {
                        tool_name: m.meta.tool_name.as_deref(),
                        path: m.meta.file_path.as_deref(),
                        protected: m.meta.cache_control || m.meta.protected,
                        failed: m.meta.tool_error
                            || (m.meta.file_path.is_some()
                                && reports_failure(&m.content.joined_text())),
                        range: m.meta.read_range,
                        assistant: m.role.eq_ignore_ascii_case("assistant"),
                        bytes: m.content.text_len(),
                    })
                    .collect();
                // A decision is never taken back, and only ever strengthened: a
                // read compressed as matured that an edit has since invalidated
                // becomes stale, on a turn where rewriting it again is free.
                for (index, decision) in decide_reads(&view, &policy) {
                    decisions
                        .entry(index)
                        .and_modify(|held| *held = (*held).max(decision))
                        .or_insert(decision);
                }
            }
        }
        let read_states = if opts.enable_stale_read && ledger.is_none() {
            let view: Vec<ReadMessage> = messages
                .iter()
                .map(|m| ReadMessage {
                    tool_name: m.meta.tool_name.as_deref(),
                    path: m.meta.file_path.as_deref(),
                    protected: m.meta.cache_control || m.meta.protected,
                    failed: m.meta.tool_error
                        || (m.meta.file_path.is_some()
                            && reports_failure(&m.content.joined_text())),
                })
                .collect();
            classify_reads(&view, req.effective_frozen())
        } else {
            BTreeMap::new()
        };

        Pass {
            opts,
            req,
            refs,
            stats: CompressStats::default(),
            made: Made::default(),
            results: None,
            keys: Vec::new(),
            wanted: 0,
            recalled_refs: (0, 0),
            elided_before: BTreeSet::new(),
            ledger,
            read_keys,
            gate_keys,
            decisions,
            read_states,
            preceding_user_text: req.context.to_string(),
            seen: SeenText::default(),
        }
    }

    /// Take one message through every decision. The order of the steps is the
    /// contract: each reads what the ones before it left behind.
    fn message(&mut self, index: usize, messages: &mut [Message], remember: bool) {
        let mark = self.refs.mark();
        let refused_before = self.refs.oversized_refusals();
        self.process(index, messages);
        let made = std::mem::take(&mut self.made);
        self.stats.absorb(&made.stats);
        if let Some(results) = &mut self.results {
            let minted = self.refs.pairs()[mark.pairs..]
                .iter()
                .map(|(id, fragment)| (*id, fragment.len() as u64))
                .collect();
            let refused = self.refs.oversized_refusals() - refused_before;
            results.push(made.remember(self.keys[index], &messages[index], minted, refused));
        }
        if remember {
            self.show(&messages[index]);
        }
    }

    /// Let later messages point at what this one shipped.
    fn show(&mut self, message: &Message) {
        match &message.content {
            MessageContent::Text(text) => self.seen.push(text),
            MessageContent::Blocks(slots) if slots.len() == 1 => self.seen.push(&slots[0].text),
            other => self.seen.push(&other.joined_text()),
        }
    }

    fn process(&mut self, index: usize, messages: &mut [Message]) {
        // indexed rather than iterated: protection depends on the message's
        // position in the conversation, not just its contents
        let message = &mut messages[index];
        if message.content.is_opaque() {
            self.skip_opaque();
            return;
        }
        let before = self.count_arrival(message);
        if let Some(reason) = protection_for(index, message, self.opts, self.req) {
            self.leave_protected(message, reason, before);
            return;
        }

        let mut work = self.begin(index, message);
        self.replace_stale_read(index, message, &mut work);
        let opts_here = self.options_for(&work);
        let (opts_here, gate_pin) = self.gated_options(index, opts_here);
        let consulted_before = self.refs.gate_consulted();
        if !work.compressed_here {
            self.compress_content(index, message, &opts_here, &mut work);
        }
        if let Some(pin) = gate_pin
            && self.refs.gate_consulted() != consulted_before
        {
            self.made.stats.gate_pins.push(pin);
        }
        // A candidate for keeping a fragment inline is priced by the gate too,
        // and does not say so.
        if self.refs.gate_consulted() != consulted_before || !self.req.keep_inline.is_empty() {
            self.made.gate = opts_here.elision_gate.as_ref().map(|gate| gate.current);
        }
        self.fold_against_earlier(message, &mut work);
        // A compression that would re-elide something already fetched back is
        // thrown away whole. Placed after cross-turn and before `seen.push` on
        // purpose: `seen` must hold the bytes this message really ships, or a
        // later message folds against text that is not there.
        self.refuse_re_elision(&mut work);
        self.note_what_was_elided(&work);
        self.keep_inline_if_worth_it(index, messages, &opts_here, &mut work);

        let message = &messages[index];
        self.record_matured_read(index, &mut work);
        self.count_departure(message, work, before);
    }

    fn finish(mut self) -> CompressStats {
        self.stats.absorb(&self.made.stats);
        for ids in [
            &mut self.stats.protected_refs,
            &mut self.stats.kept_inline_refs,
        ] {
            ids.sort_unstable();
            ids.dedup();
        }
        let mut stats = self.stats.finish(self.opts.mode, self.refs);
        stats.refs_emitted += self.recalled_refs.0;
        stats.ref_bytes_emitted += self.recalled_refs.1;
        stats
    }

    /// Keep the handles an earlier message now holds, for the later ones.
    fn note_elided(&mut self, ids: &[RefId]) {
        self.elided_before.extend(ids.iter().copied());
        if self.results.is_some() {
            self.made.elided.extend_from_slice(ids);
        }
    }

    /// Keep what a demand for a fragment would be weighed against, so that a
    /// later run can tell whether one arrived.
    fn note_what_was_elided(&mut self, work: &Work) {
        self.made.read_again.clone_from(&work.read_again);
        self.made.wanted = self.wanted;
        if self.results.is_some() && work.compressed_here {
            self.made.stashed = self.refs.pairs()[work.inline_mark.pairs..]
                .iter()
                .map(|(id, fragment)| (*id, estimate_tokens(fragment, &work.role)))
                .collect();
        }
    }

    /// Nothing in it can be read, and nothing later can point at it.
    fn skip_opaque(&mut self) {
        self.made.stats.skipped_messages += 1;
        self.made.stats.skip("opaque", 0);
    }

    /// Count the message as it arrived, and note the latest user text.
    fn count_arrival(&mut self, message: &Message) -> (u64, u32) {
        let role = &message.role;
        let chars_before = message.content.text_len() as u64;
        self.made.stats.chars_in += chars_before;
        let tokens = count_tokens(&message.content, role);
        self.made.stats.tokens_in += tokens;

        if role.eq_ignore_ascii_case("user")
            && let MessageContent::Text(text) = &message.content
        {
            self.preceding_user_text = text.clone();
        }
        (chars_before, tokens)
    }

    /// Ship the message as it is, noting the handles it carries.
    fn leave_protected(
        &mut self,
        message: &Message,
        reason: String,
        (chars_before, tokens): (u64, u32),
    ) {
        // Taken before `reason` is moved into `protected_ref_reasons`.
        let skipped_as = format!("protected:{reason}");
        if reason == "frozen" {
            self.made.stats.frozen_messages += 1;
        }
        *self
            .made
            .stats
            .protected_by_reason
            .entry(reason.clone())
            .or_insert(0) += 1;
        let mut carried = false;
        for text in texts_of(&message.content) {
            let found = refs_in(text);
            if !found.is_empty() {
                carried = true;
                self.note_elided(&found);
                self.made.stats.protected_refs.extend(found);
            }
        }
        if carried {
            self.made.stats.protected_ref_reasons.insert(reason);
            self.made.stats.protected_ref_messages += 1;
        }
        self.made.stats.skipped_messages += 1;
        self.made.stats.skip(&skipped_as, tokens);
        self.made.stats.tokens_out += tokens;
        self.made.stats.chars_out += chars_before;
    }

    /// Note what later steps compare against, before any of them changes it.
    fn begin(&self, index: usize, message: &Message) -> Work {
        // Only cloned when there is something to check against: a fetched
        // fragment, or one an earlier message elided and this one may repeat.
        let inline_mark = self.refs.mark();
        let before_compression = (!self.req.keep_inline.is_empty()
            || !self.elided_before.is_empty())
        .then(|| message.content.clone());
        Work {
            role: message.role.clone(),
            decision: self.decisions.get(&index).copied(),
            compressed_here: false,
            applied: Vec::new(),
            gated_before: self.refs.gated(),
            inline_mark,
            before_compression,
            read_again: Vec::new(),
            kept_inline: false,
            kept_reason: "retrieved_before",
        }
    }

    /// Swap a read that is out of date, or on screen again, for its marker.
    fn replace_stale_read(&mut self, index: usize, message: &mut Message, work: &mut Work) {
        // A file read a later edit invalidated is factually wrong, and the model
        // cannot tell. Replacing it is worth more than compressing it.
        // Replaced outright, and by which marker: wrong content, or content
        // that is on screen again further down.
        let replace_as = if matches!(self.read_states.get(&index), Some(ReadState::Stale))
            || work.decision == Some(ReadDecision::Stale)
        {
            Some(Kind::StaleRead)
        } else if work.decision == Some(ReadDecision::Superseded) {
            Some(Kind::SupersededRead)
        } else {
            None
        };
        let stale = replace_as.is_some();

        // A tool result that arrives as one block is the same read as one
        // that arrives as a string, and is how Anthropic delivers nearly all
        // of them. Reached only with a ledger: without one the lifecycle keeps
        // the reach it always had. A block pinned for a reason no cache state
        // lifts — a citation, a signature — is left alone.
        let stale_text: Option<String> = match &message.content {
            // Nothing is copied for a message that is not being replaced.
            _ if !stale => None,
            MessageContent::Text(text) => Some(text.clone()),
            MessageContent::Blocks(slots) if self.ledger.is_some() && slots.len() == 1 => {
                let slot = &slots[0];
                let lifted = slot.protection == Protection::WhileCached
                    && self.req.prefix_cache == PrefixCache::Cold;
                (!slot.protected || lifted).then(|| slot.text.clone())
            }
            _ => None,
        };
        if stale
            && self.refs.is_enabled()
            && let Some(text) = stale_text.filter(|text| text.len() <= self.refs.max_ref_bytes())
        {
            let mark = self.refs.mark();
            let path = message
                .meta
                .file_path
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            let marker = if replace_as == Some(Kind::SupersededRead) {
                superseded_read_marker(&path, &text, self.refs)
            } else {
                stale_read_marker(&path, &text, self.refs)
            };
            if chars_len(&marker) < chars_len(&text) {
                match &mut message.content {
                    MessageContent::Blocks(slots) => slots[0].text = marker,
                    content => *content = MessageContent::Text(marker),
                }
                work.applied.extend(replace_as);
                work.compressed_here = true;
            } else {
                self.refs.rollback(mark);
            }
        }
    }

    /// The options this message is compressed under.
    fn options_for(&self, work: &Work) -> Cow<'a, EngineOptions> {
        // A read nothing has touched for a while is compressed as source
        // whatever the profile says. A profile turns that off because a body
        // elided from a file in use is fetched straight back; a file the
        // conversation has finished with is the case where it is not.
        if work.matured() {
            Cow::Owned(EngineOptions {
                enable_code_aware: true,
                ..self.opts.clone()
            })
        } else {
            Cow::Borrowed(self.opts)
        }
    }

    /// The options with the net-cost gate's inputs as this message was first
    /// decided against them, and the pin to report when it is seen for the
    /// first time.
    fn gated_options(
        &self,
        index: usize,
        opts_here: Cow<'a, EngineOptions>,
    ) -> (Cow<'a, EngineOptions>, Option<(u64, crate::gate::GatePin)>) {
        // Under the net-cost gate a message is decided against the inputs it
        // was first decided against, whatever the conversation has grown to
        // since: that is what keeps its bytes the same on every later turn.
        // One seen for the first time is decided against today's, and they
        // are reported for the caller to pin if the gate was consulted.
        let (Some(gate), Some(key)) = (&opts_here.elision_gate, self.gate_keys.get(index)) else {
            return (opts_here, None);
        };
        let pinned = gate.pinned.get(key).copied();
        let pin = pinned.unwrap_or(gate.current);
        let gate_pin = pinned.is_none().then_some((*key, pin));
        if pin == gate.current {
            return (opts_here, gate_pin);
        }
        let gated = EngineOptions {
            elision_gate: Some(crate::gate::ElisionGate {
                current: pin,
                ..gate.clone()
            }),
            ..opts_here.as_ref().clone()
        };
        (Cow::Owned(gated), gate_pin)
    }

    /// Hand each text of the message to the compressors.
    fn compress_content(
        &mut self,
        index: usize,
        message: &mut Message,
        opts_here: &EngineOptions,
        work: &mut Work,
    ) {
        let ctx_index = index;
        match &mut message.content {
            MessageContent::Text(text) => {
                let ctx = Context {
                    role: &work.role,
                    message_index: Some(ctx_index),
                    preceding_user_text: &self.preceding_user_text,
                    source_tool: None,
                    file_path: None,
                };
                let (out, kind) = compress_content(
                    text,
                    &work.role,
                    opts_here,
                    None,
                    self.refs,
                    &ctx,
                    &mut work.applied,
                );
                if let Some(kind) = kind {
                    let out = out.into_owned();
                    *text = out;
                    if work.applied.is_empty() {
                        work.applied.push(kind);
                    }
                    work.compressed_here = true;
                }
            }
            MessageContent::Blocks(slots) => {
                for slot in slots.iter_mut() {
                    // A slot protected only by a cache breakpoint stops
                    // being protected when the cache it names is gone.
                    // Everything else stays untouchable: a signature a
                    // rewrite invalidates, a citation whose offsets point
                    // into these exact bytes.
                    //
                    // This is the second half of `PrefixCache::Cold`.
                    // Lifting `effective_frozen` alone changed nothing on
                    // Anthropic, because `cache_control` both puts a
                    // message in the frozen count *and* pins its block —
                    // so the message freeze lifted and the slot stayed
                    // shut.
                    let lifted = slot.protection == Protection::WhileCached
                        && self.req.prefix_cache == PrefixCache::Cold;
                    if slot.protected && !lifted {
                        continue;
                    }
                    let ctx = Context {
                        role: &work.role,
                        message_index: Some(ctx_index),
                        preceding_user_text: &self.preceding_user_text,
                        source_tool: None,
                        file_path: None,
                    };
                    let mut slot_applied = Vec::new();
                    let (out, kind) = compress_content(
                        &slot.text,
                        &work.role,
                        opts_here,
                        None,
                        self.refs,
                        &ctx,
                        &mut slot_applied,
                    );
                    if let Some(kind) = kind {
                        slot.text = out.into_owned();
                        if slot_applied.is_empty() {
                            slot_applied.push(kind);
                        }
                        work.applied.extend(slot_applied);
                        work.compressed_here = true;
                    }
                }
            }
            MessageContent::Opaque => {}
        }
    }

    /// Point at an earlier message for what it already shipped.
    fn fold_against_earlier(&mut self, message: &mut Message, work: &mut Work) {
        // Last, on what the message actually ships: the pointer has to name
        // bytes an earlier message emitted, not bytes it arrived with.
        //
        // A message that is one text block is folded as the string it is to
        // the provider. Folding strings only made the decision depend on the
        // form: a background-task notification arrives as a block, went out
        // whole, and was folded the turn after, when the client re-sent it as
        // a string — a rewrite of bytes just cached. Measured on the Sonnet
        // run of 2026-10-30 (`22-10-39`): three notifications in one
        // conversation, each holding the cache read at the turn before it;
        // on the Opus run before it, a chain of ten such turns re-wrote 49,938
        // tokens. Tool results stay out: they are blocks of another type, and
        // folding them is a change of what gets compressed, not of when.
        let one_block = message.meta.one_text_block;
        let foldable = match &mut message.content {
            MessageContent::Text(text) => Some(text),
            MessageContent::Blocks(slots) if one_block && slots.len() == 1 => {
                let slot = &mut slots[0];
                let lifted = slot.protection == Protection::WhileCached
                    && self.req.prefix_cache == PrefixCache::Cold;
                (!slot.protected || lifted).then_some(&mut slot.text)
            }
            _ => None,
        };
        if self.opts.enable_cross_turn_dedup
            && !self.seen.is_empty()
            && let Some(text) = foldable
            && !self.opts.above_max_bytes(text)
            && let Some(folded) = self.seen.fold(text, self.opts)
        {
            *text = folded;
            work.applied.push(Kind::CrossTurn);
            work.compressed_here = true;
        }
    }

    /// Find what an earlier message elided and this one would elide again.
    fn refuse_re_elision(&mut self, work: &mut Work) {
        // A body this message would elide under a handle an earlier message
        // already elided: the model asked for the same bytes again, through
        // its own tools. Measured on the `ret-24h` run of 2026-11-09: one
        // agent printed `split_recipient` three times, the last a 33-line
        // window that came back as nothing but the marker, said "that function
        // is still being compressed", then spent a retrieve round on it. Of
        // nine handles elided twice in that run, five were then fetched.
        //
        // Never a stale read's marker: that content is wrong, not wanted. And
        // only fragments of a size the evidence covers (75 to 885 tokens
        // there); a large one read twice is cheaper fetched narrowed than
        // shipped whole on every later turn.
        //
        // Read from every handle this message stashed, repeats included: a
        // fragment an earlier message already holds is not in `pairs` again.
        let stashed_here = self.refs.stashed_since(work.inline_mark);
        work.read_again = if work.applied.contains(&Kind::StaleRead)
            || work.applied.contains(&Kind::SupersededRead)
        {
            Vec::new()
        } else {
            stashed_here
                .iter()
                .copied()
                .filter(|id| {
                    self.elided_before.contains(id)
                        && self.fragment_tokens(id, &work.role) <= READ_AGAIN_MAX_TOKENS
                })
                .collect()
        };
        self.note_elided(&stashed_here);
    }

    fn fragment_tokens(&self, id: &RefId, role: &str) -> u32 {
        self.refs
            .fragment(*id)
            .map_or(0, |fragment| estimate_tokens(fragment, role))
    }

    /// Add what became of a file read to the ledger.
    fn record_matured_read(&mut self, index: usize, work: &mut Work) {
        // After the promotion above, which can put a fetched read back whole:
        // the ledger holds what was replaced, not what was once classified.
        //
        // A matured read is recorded whether or not the pass shrank it. What
        // matters is that it was compressed under other options than the
        // profile's: a later run has to use the same ones to arrive at the
        // same bytes, and "the two sets happen to agree when nothing shrinks"
        // is not something to rest a cached prefix on.
        if self.ledger.is_some() {
            let made = if work.compressed_here && work.applied.contains(&Kind::StaleRead) {
                Some(ReadDecision::Stale)
            } else if work.compressed_here && work.applied.contains(&Kind::SupersededRead) {
                Some(ReadDecision::Superseded)
            } else {
                work.matured().then_some(ReadDecision::Matured)
            };
            if let Some(made) = made {
                self.made
                    .stats
                    .read_decisions
                    .push((self.read_keys[index], made));
                if made == ReadDecision::Matured && work.compressed_here {
                    work.applied.push(Kind::MaturedRead);
                }
            }
        }
    }

    /// Count the message as it ships, and say why when nothing was taken.
    fn count_departure(&mut self, message: &Message, work: Work, before: (u64, u32)) {
        let role = &work.role;
        self.made.changed = work.compressed_here;
        if work.compressed_here {
            self.made.stats.tokens_out += count_tokens(&message.content, role);
            self.made.stats.chars_out += message.content.text_len() as u64;
            self.made.stats.compressed_messages += 1;
            let mut seen = BTreeSet::new();
            for kind in work.applied {
                if seen.insert(kind) {
                    *self
                        .made
                        .stats
                        .by_type
                        .entry(kind.as_str().to_string())
                        .or_insert(0) += 1;
                }
            }
        } else {
            self.made.stats.skipped_messages += 1;
            let reason = if work.kept_inline {
                work.kept_reason.to_string()
            } else if self.refs.gated() > work.gated_before {
                // The compressors succeeded and the gate shipped the result
                // whole; `declined:<type>` would say they had failed.
                "below_min_saving".to_string()
            } else {
                decline_reason(&message.content, role, self.opts)
            };
            let (chars, tokens) = before;
            self.made.stats.skip(&reason, tokens);
            self.made.stats.tokens_out += tokens;
            self.made.stats.chars_out += chars;
        }
    }
}

pub(super) fn texts_of(content: &MessageContent) -> Vec<&str> {
    match content {
        MessageContent::Text(t) => vec![t.as_str()],
        MessageContent::Blocks(slots) => slots.iter().map(|s| s.text.as_str()).collect(),
        MessageContent::Opaque => Vec::new(),
    }
}

pub(super) fn count_tokens(content: &MessageContent, role: &str) -> u32 {
    match content {
        MessageContent::Text(t) => estimate_tokens(t, role),
        MessageContent::Blocks(slots) => slots.iter().map(|s| estimate_tokens(&s.text, role)).sum(),
        MessageContent::Opaque => 0,
    }
}

#[cfg(test)]
#[path = "compress_tests.rs"]
mod tests;
