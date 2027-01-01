//! What an earlier run made of a conversation's messages, so that a later one
//! compresses only what is new.
//!
//! A message's output depends on the messages up to it and on what was decided
//! about them, so for the same history it is the same (the test
//! `a_message_compresses_the_same_however_much_follows_it`). Nothing is kept
//! that a run could not make again: a result is taken only where every input
//! it was made from is the same now, and the first one that is not ends the
//! run of results taken.
//!
//! Most inputs go into a [`Key`], which chains over the messages. The three
//! that cannot are checked beside it, because they move on every turn and
//! nearly always without effect: the net-cost gate's current price, the
//! fragments the model has asked for, and what bringing one of them back
//! inline would cost.

use std::sync::Arc;

use blake2::{Blake2b, Digest, digest::consts::U16};

use super::outcome::CompressStats;
use super::{Message, MessageContent, MessageMeta, PrefixCache, Protection, RequestOptions};
use crate::gate::GatePin;
use crate::options::EngineOptions;
use crate::read_lifecycle::{ReadDecision, ReadState};
use crate::refs::RefId;

/// What a message's result is known by: a 128-bit hash over the caller's
/// scope, the options, and every message up to and including it.
pub(super) type Key = [u8; 16];

/// What is remembered of a conversation, for one run.
#[derive(Clone, Copy, Debug)]
pub struct Memo<'a> {
    /// Whatever separates this conversation from others that may hold the same
    /// text: tenant, upstream, model.
    pub scope: &'a str,
    /// The results of an earlier run, in order.
    pub remembered: &'a [Remembered],
}

/// What a run made of one message. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Remembered(pub(super) Arc<Result>);

/// The inside of a [`Remembered`].
#[derive(Debug)]
pub(super) struct Result {
    pub(super) key: Key,
    /// The content that shipped, where it is not the content that arrived.
    pub(super) content: Option<MessageContent>,
    /// The fragments it was the first to elide, with their bytes.
    pub(super) minted: Vec<(RefId, u64)>,
    pub(super) refused: usize,
    pub(super) made: Made,
}

/// What a run notes about the message in hand.
#[derive(Clone, Debug, Default)]
pub(super) struct Made {
    /// This message's share of the run's figures.
    pub(super) stats: CompressStats,
    /// The handles a later message may find elided already.
    pub(super) elided: Vec<RefId>,
    /// The inputs the net-cost gate decided it on, where it was asked.
    pub(super) gate: Option<GatePin>,
    /// The fragments it elided before any was brought back, with their tokens.
    pub(super) stashed: Vec<(RefId, u32)>,
    /// The ones an earlier message had elided: see `Pass::refuse_re_elision`.
    pub(super) read_again: Vec<RefId>,
    /// How a demand for some of them was weighed, if there was one.
    pub(super) weighed: Option<Weighed>,
    /// A hash of the fragments the caller wanted inline, where `weighed`.
    pub(super) wanted: u64,
    /// Whether what shipped is not what arrived.
    pub(super) changed: bool,
}

/// How a message's demanded fragments were weighed.
#[derive(Clone, Debug)]
pub(super) struct Weighed {
    /// Brought back before, or read again: not weighed any more.
    pub(super) pinned: Vec<RefId>,
    pub(super) unpinned: Vec<RefId>,
    /// They were brought back inline.
    pub(super) kept: bool,
    /// They were not, because of what shipping them whole would add.
    pub(super) too_large: bool,
}

impl Made {
    pub(super) fn remember(
        self,
        key: Key,
        message: &Message,
        minted: Vec<(RefId, u64)>,
        refused: usize,
    ) -> Remembered {
        Remembered(Arc::new(Result {
            key,
            content: self.changed.then(|| message.content.clone()),
            minted,
            refused,
            made: self,
        }))
    }
}

impl Remembered {
    /// Every handle the message shipped for the first time, with the size of
    /// its fragment in bytes. A caller that
    /// cannot vouch for one of them must not hand the result back.
    pub fn handles(&self) -> impl Iterator<Item = (RefId, u64)> + '_ {
        self.0.minted.iter().copied()
    }

    /// About how much memory it holds.
    pub fn bytes(&self) -> usize {
        // A map keyed by name is allocated a node of eleven entries at a time,
        // and is seldom left with fewer than six in one.
        const NODE: usize = 336;
        const NAME: usize = 24;
        let map = |entries: usize| entries.div_ceil(6) * NODE + entries * NAME;
        let each = &self.0;
        let stats = &each.made.stats;
        let counts = map(stats.by_type.len())
            + map(stats.protected_by_reason.len())
            + map(stats.skipped_by_reason.len())
            + map(stats.skipped_tokens_by_reason.len())
            + map(stats.protected_ref_reasons.len());
        let content = match &each.content {
            None | Some(MessageContent::Opaque) => 0,
            Some(MessageContent::Text(text)) => text.capacity(),
            Some(MessageContent::Blocks(slots)) => slots
                .iter()
                .map(|slot| size_of_val(slot) + slot.text.capacity())
                .sum(),
        };
        let ids = each.made.elided.capacity()
            + each.made.read_again.capacity()
            + stats.protected_refs.capacity()
            + stats.kept_inline_refs.capacity();
        size_of::<Remembered>()
            + size_of::<Result>()
            + content
            + counts
            + ids * size_of::<RefId>()
            + each.minted.capacity() * size_of::<(RefId, u64)>()
            + each.made.stashed.capacity() * size_of::<(RefId, u32)>()
    }
}

/// One hash of what the caller wants inline, whatever its order.
pub(super) fn wanted(keep_inline: &[RefId]) -> u64 {
    let mut ids: Vec<&RefId> = keep_inline.iter().collect();
    ids.sort_unstable();
    ids.dedup();
    let mut hash = Hash::default();
    for id in ids {
        hash.text(&id.to_string());
    }
    let key = hash.key();
    u64::from_le_bytes(key[..8].try_into().expect("a key is sixteen bytes"))
}

/// What was settled about one message before the run began.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Settled {
    pub(super) frozen: bool,
    pub(super) left_whole: bool,
    pub(super) decision: Option<ReadDecision>,
    pub(super) state: Option<ReadState>,
}

/// The chain of [`Key`]s over a conversation.
pub(super) struct Chain {
    last: Key,
    cache: PrefixCache,
}

impl Chain {
    pub(super) fn new(scope: &str, opts: &EngineOptions, req: &RequestOptions) -> Self {
        let mut hash = Hash::default();
        hash.text(scope);
        hash.text(req.context);
        // The gate's prices move every turn, and are checked where they were
        // used. Its model is a setting like the others.
        let gate = opts.elision_gate.as_ref().map(|gate| &gate.model);
        hash.text(&format!("{gate:?}"));
        hash.text(&format!(
            "{:?}",
            EngineOptions {
                elision_gate: None,
                ..opts.clone()
            }
        ));
        Chain {
            last: hash.key(),
            cache: req.prefix_cache,
        }
    }

    /// The key of the next message, as the client sent it.
    pub(super) fn next(&mut self, message: &Message, settled: Settled) -> Key {
        let mut hash = Hash::default();
        hash.0.update(self.last);
        let Settled {
            frozen,
            left_whole,
            decision,
            state,
        } = settled;
        // Named one by one, so that a new field has to be thought about here.
        let Message {
            role,
            content,
            meta:
                MessageMeta {
                    cache_control,
                    protected,
                    tool_name,
                    file_path,
                    one_text_block,
                    tool_error,
                    read_range,
                    // Only priced with, where a fragment is in demand, and the
                    // breakpoint moves every turn.
                    cache_blocks: _,
                    cache_breakpoint: _,
                    unseen_tokens: _,
                },
        } = message;
        hash.text(role);
        hash.text(&format!(
            "{cache_control}{protected}{tool_name:?}{file_path:?}{one_text_block}{tool_error}\
             {read_range:?}{frozen}{left_whole}{decision:?}{state:?}"
        ));
        let mut cached = *cache_control;
        match content {
            MessageContent::Text(text) => {
                hash.text("text");
                hash.text(text);
            }
            MessageContent::Blocks(slots) => {
                hash.text("blocks");
                for slot in slots {
                    cached |= slot.protected && slot.protection == Protection::WhileCached;
                    hash.text(&format!("{}{:?}", slot.protected, slot.protection));
                    hash.text(&slot.text);
                }
            }
            MessageContent::Opaque => hash.text("opaque"),
        }
        // Whether the provider still holds the prefix matters only to what a
        // breakpoint protects.
        if cached {
            hash.text(&format!("{:?}", self.cache));
        }
        self.last = hash.key();
        self.last
    }
}

/// BLAKE2b over fields that cannot run into each other.
#[derive(Default)]
struct Hash(Blake2b<U16>);

impl Hash {
    fn text(&mut self, text: &str) {
        self.0.update((text.len() as u64).to_le_bytes());
        self.0.update(text.as_bytes());
    }

    fn key(self) -> Key {
        self.0.finalize().into()
    }
}

#[cfg(test)]
#[path = "memo_tests.rs"]
mod tests;
