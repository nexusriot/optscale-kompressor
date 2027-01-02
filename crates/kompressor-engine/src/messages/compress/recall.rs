//! Taking an earlier run's results as they are. See [`super::super::memo`].

use super::super::memo::{Chain, Key, Memo, Remembered, Result, Settled, wanted};
use super::super::pricing::{
    billed_tokens, keeping_it_inline_is_worth_it, tokens_a_rewrite_rereads,
};
use super::super::read::read_key;
use super::super::{CompressStats, Message, MessageContent, RequestOptions};
use super::{Pass, run};
use crate::options::EngineOptions;
use crate::refs::{RefCollector, RefId};

/// [`compress_messages`](super::compress_messages), taking what an earlier run made of the leading
/// messages from `memo` instead of making it again. The output is the same.
///
/// Also returns every message's result, to remember for the next run, and how
/// many of them were taken from `memo`.
pub fn compress_messages_from(
    messages: &mut [Message],
    opts: &EngineOptions,
    req: &RequestOptions,
    refs: &mut RefCollector,
    memo: &Memo<'_>,
) -> (CompressStats, Vec<Remembered>, usize) {
    let mut pass = Pass::new(messages, opts, req, refs);
    let recalled = pass.recall(messages, memo);
    let mut results = Vec::with_capacity(messages.len());
    results.extend(memo.remembered[..recalled].iter().cloned());
    pass.results = Some(results);
    let (stats, results) = run(pass, messages, recalled);
    (stats, results, recalled)
}

/// The leading messages an earlier run compressed, put in place as it sent
/// them, and the rest left as they arrived: what a request that ran out of
/// time can still send. Returns what that comes to, and how many there were.
pub fn recall_messages(
    messages: &mut [Message],
    opts: &EngineOptions,
    req: &RequestOptions,
    memo: &Memo<'_>,
) -> (CompressStats, usize) {
    let mut refs = opts.collector();
    let mut pass = Pass::new(messages, opts, req, &mut refs);
    let recalled = pass.recall(messages, memo);
    pass.stats
        .absorb(&CompressStats::timed_out(&messages[recalled..], opts.mode));
    (pass.finish(), recalled)
}

impl Pass<'_> {
    /// Put the leading messages `memo` still holds good for in place, and
    /// leave the run as going through them would have. Returns how many.
    pub(super) fn recall(&mut self, messages: &mut [Message], memo: &Memo<'_>) -> usize {
        self.keys = self.keys_of(messages, memo.scope);
        let wanted = wanted(self.req.keep_inline);
        self.wanted = wanted;
        let mut recalled = 0;
        for remembered in memo.remembered.iter().take(messages.len()) {
            if remembered.0.key != self.keys[recalled]
                || !self.take(recalled, messages, remembered, wanted)
            {
                break;
            }
            recalled += 1;
        }
        recalled
    }

    fn keys_of(&self, messages: &[Message], scope: &str) -> Vec<Key> {
        let mut chain = Chain::new(scope, self.opts, self.req);
        messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let settled = Settled {
                    frozen: index < self.req.effective_frozen(),
                    left_whole: !self.req.left_whole.is_empty()
                        && self.req.left_whole.contains(&read_key(index, message)),
                    decision: self.decisions.get(&index).copied(),
                    state: self.read_states.get(&index).copied(),
                };
                chain.next(message, settled)
            })
            .collect()
    }

    /// Take one result, unless something beside its key has changed.
    fn take(
        &mut self,
        index: usize,
        messages: &mut [Message],
        remembered: &Remembered,
        wanted: u64,
    ) -> bool {
        let result: &Result = &remembered.0;
        let made = &result.made;
        let gate = self.opts.elision_gate.as_ref();
        let held_pin = gate.and_then(|gate| gate.pinned.get(self.gate_keys.get(index)?));
        if let (Some(decided_on), Some(gate)) = (made.gate, gate)
            && decided_on != *held_pin.unwrap_or(&gate.current)
        {
            return false;
        }
        // In place first: what a promotion would cost is read off the messages
        // as they ship.
        let arrived = result
            .content
            .as_ref()
            .map(|content| std::mem::replace(&mut messages[index].content, content.clone()));
        if !self.demand_is_met(index, messages, result, wanted) {
            if let Some(arrived) = arrived {
                messages[index].content = arrived;
            }
            return false;
        }

        let message = &messages[index];
        if message.role.eq_ignore_ascii_case("user")
            && let MessageContent::Text(text) = arrived.as_ref().unwrap_or(&message.content)
        {
            self.preceding_user_text.clone_from(text);
        }
        self.stats.absorb(&made.stats);
        if held_pin.is_some() {
            // Reported once, by the run that first decided it.
            let reported = self.stats.gate_pins.len() - made.stats.gate_pins.len();
            self.stats.gate_pins.truncate(reported);
        }
        self.elided_before.extend(made.elided.iter().copied());
        self.refs.note_refusals(result.refused);
        for (id, bytes) in &result.minted {
            self.refs.carry(*id);
            self.recalled_refs.0 += 1;
            self.recalled_refs.1 += bytes;
        }
        true
    }

    /// Whether the fragments in demand now would leave the message as it is.
    ///
    /// The conditions of `keep_inline_if_worth_it`, read the other way. In
    /// doubt it says no, and the message is compressed again.
    fn demand_is_met(
        &self,
        index: usize,
        messages: &[Message],
        result: &Result,
        wanted: u64,
    ) -> bool {
        let made = &result.made;
        let demand = |id: &RefId| {
            self.req
                .fetches
                .iter()
                .find(|(other, _)| other == id)
                .map_or(1, |(_, n)| *n)
        };
        let mut pinned = Vec::new();
        let mut unpinned = Vec::new();
        for (id, tokens) in &made.stashed {
            if made.read_again.contains(id) || !self.req.keep_inline.contains(id) {
                continue;
            }
            match demand(id) {
                u32::MAX => pinned.push(*id),
                fetches => unpinned.push((*id, *tokens, fetches)),
            }
        }
        pinned.extend_from_slice(&made.read_again);
        let before = made.weighed.as_ref();
        if before.is_some_and(|before| before.kept && !before.unpinned.is_empty()) {
            // Brought back on that run. On this one it is pinned.
            return false;
        }
        if before.map_or(&[][..], |before| &before.pinned) != pinned {
            return false;
        }
        if !pinned.is_empty() {
            // The shape that keeps them is built around everything wanted.
            return unpinned.is_empty()
                && before.is_some_and(|before| before.unpinned.is_empty())
                && made.wanted == wanted;
        }
        if unpinned.is_empty() {
            return true;
        }
        if before.is_some_and(|before| {
            before.too_large
                && made.wanted == wanted
                && before
                    .unpinned
                    .iter()
                    .eq(unpinned.iter().map(|(id, ..)| id))
        }) {
            return true;
        }
        let protected = unpinned.iter().map(|(_, tokens, _)| *tokens).sum();
        let fetches = unpinned.iter().map(|(.., n)| *n).max().unwrap_or(0);
        let (break_cost, _) = tokens_a_rewrite_rereads(messages, index);
        let whole = messages
            .iter()
            .map(billed_tokens)
            .sum::<u32>()
            .saturating_add(self.req.outside_tokens);
        !keeping_it_inline_is_worth_it(0, protected, break_cost, whole, fetches, self.req.pricing())
    }
}
