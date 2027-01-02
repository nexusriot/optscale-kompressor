//! `proxy.message_memo`: what the engine made of each conversation's messages,
//! so that a turn compresses only what is new in it.
//!
//! The engine decides whether a result still holds
//! ([`kompressor_engine::messages::Memo`]); this is where the results are kept
//! between turns, within a bound. They hold message text, so they stay in
//! memory: nothing here is written to `proxy.state_path`.
//!
//! A result may be filed before its request is sent, and even when it never
//! is. It is what the engine makes of those messages under those decisions,
//! whoever asks, and a message that went out some other way is known by that:
//! see [`crate::prefixcache::PrefixTracker::leave_whole`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use kompressor_engine::messages::{Memo, Remembered};

/// One turn in this many that took results from the memo is also compressed in
/// full, after it has been sent, and compared.
const SHADOW_EVERY: u64 = 100;

/// The cost of a conversation in the table beside its results.
const SLOT_BYTES: usize = 256;

/// The results held, for every conversation.
#[derive(Default)]
pub struct Memos {
    table: Mutex<Table>,
    /// Counts turns, to tell an older one's results from a newer one's and the
    /// least recently used conversation from the others.
    clock: AtomicU64,
    taken_turns: AtomicU64,
    taken: AtomicU64,
    compressed: AtomicU64,
    rescued: AtomicU64,
    checked: AtomicU64,
    different: AtomicU64,
}

#[derive(Default)]
struct Table {
    conversations: HashMap<u64, Slot>,
    bytes: usize,
}

struct Slot {
    results: Arc<Vec<Remembered>>,
    bytes: usize,
    /// The turn that filed them, and the last one that asked for them.
    filed: u64,
    used: u64,
}

/// What the memo has done since start, and what it holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub conversations: usize,
    pub bytes: usize,
    /// Turns that took any result, the messages they took, and the messages
    /// compressed with the memo on.
    pub taken_turns: u64,
    pub taken: u64,
    pub compressed: u64,
    /// Requests out of time that still sent the remembered part.
    pub rescued: u64,
    /// Turns compressed twice to compare, and those that came out different.
    pub checked: u64,
    pub different: u64,
}

/// One turn's use of the memo.
#[derive(Clone)]
pub(crate) struct Turn {
    memos: Arc<Memos>,
    conversation: u64,
    scope: String,
    limit: usize,
    number: u64,
    remembered: Arc<Vec<Remembered>>,
}

impl Memos {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Begin a turn of `conversation`. `scope` separates it from another that
    /// may hold the same text; `limit` is `proxy.message_memo_bytes`.
    pub(crate) fn turn(self: &Arc<Self>, conversation: u64, scope: String, limit: usize) -> Turn {
        let number = self.clock.fetch_add(1, Relaxed) + 1;
        let remembered = self
            .table()
            .conversations
            .get_mut(&conversation)
            .map(|slot| {
                slot.used = number;
                slot.results.clone()
            })
            .unwrap_or_default();
        Turn {
            memos: self.clone(),
            conversation,
            scope,
            limit,
            number,
            remembered,
        }
    }

    pub fn counts(&self) -> Counts {
        let table = self.table();
        Counts {
            conversations: table.conversations.len(),
            bytes: table.bytes,
            taken_turns: self.taken_turns.load(Relaxed),
            taken: self.taken.load(Relaxed),
            compressed: self.compressed.load(Relaxed),
            rescued: self.rescued.load(Relaxed),
            checked: self.checked.load(Relaxed),
            different: self.different.load(Relaxed),
        }
    }
}

impl Table {
    fn remove(&mut self, conversation: u64) {
        if let Some(slot) = self.conversations.remove(&conversation) {
            self.bytes -= slot.bytes;
        }
    }
}

impl Turn {
    pub(crate) fn conversation(&self) -> u64 {
        self.conversation
    }

    /// The results of the turn before, to compress this one from.
    pub(crate) fn remembered(&self) -> &[Remembered] {
        &self.remembered
    }

    /// The first `held` of them, for the engine.
    pub(crate) fn memo(&self, held: usize) -> Memo<'_> {
        Memo {
            scope: &self.scope,
            remembered: &self.remembered[..held],
        }
    }

    /// Keep what this turn's messages became, `taken` of them from the memo.
    pub(crate) fn file(&self, results: Vec<Remembered>, taken: usize) {
        let memos = &self.memos;
        memos.compressed.fetch_add(results.len() as u64, Relaxed);
        memos.taken.fetch_add(taken as u64, Relaxed);
        memos.taken_turns.fetch_add(u64::from(taken > 0), Relaxed);
        let bytes = SLOT_BYTES + results.iter().map(Remembered::bytes).sum::<usize>();

        let mut table = memos.table();
        let used = match table.conversations.get(&self.conversation) {
            // Compressed for a request that was given up on, and finished
            // after the next one.
            Some(slot) if slot.filed > self.number => return,
            Some(slot) => slot.used.max(self.number),
            None => self.number,
        };
        table.remove(self.conversation);
        if bytes > self.limit {
            return;
        }
        while table.bytes + bytes > self.limit {
            let oldest = table
                .conversations
                .iter()
                .min_by_key(|(_, slot)| slot.used)
                .map(|(conversation, _)| *conversation);
            match oldest {
                Some(conversation) => table.remove(conversation),
                None => break,
            }
        }
        table.bytes += bytes;
        table.conversations.insert(
            self.conversation,
            Slot {
                results: Arc::new(results),
                bytes,
                filed: self.number,
                used,
            },
        );
    }

    /// Count a request out of time that sent the remembered part.
    pub(crate) fn rescued(&self) {
        self.memos.rescued.fetch_add(1, Relaxed);
    }

    /// Whether this turn, which took results, is one to compare in full.
    pub(crate) fn is_to_be_checked(&self) -> bool {
        self.memos.taken_turns.load(Relaxed) % SHADOW_EVERY == 1
    }

    /// File a comparison: the first message that came out different, if any.
    pub(crate) fn checked(&self, request_id: &str, different_at: Option<usize>) {
        self.memos.checked.fetch_add(1, Relaxed);
        if let Some(message) = different_at {
            self.memos.different.fetch_add(1, Relaxed);
            tracing::error!(
                request_id,
                message,
                "a remembered message is not what compressing it again gives; \
                 turn proxy.message_memo off and report this"
            );
        }
    }
}

#[cfg(test)]
#[path = "memo_tests.rs"]
mod tests;
