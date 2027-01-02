//! Messages that went out as the client sent them because a request ran out
//! of time.
//!
//! The provider then holds them that way. Compressing them on the next turn
//! would write everything from the first of them on a second time, so they
//! stay whole for as long as that cache lives.

use std::collections::BTreeSet;
use std::time::Instant;

use super::PrefixTracker;
use super::retrieved::RETRIEVED_CONVERSATIONS;

/// One conversation's messages, by `read_key`, and when one was last added.
pub(super) type LeftWhole = (Instant, BTreeSet<u64>);

/// Most messages kept per conversation. Past it a message is compressed again,
/// at the price of one rewrite.
pub(super) const LEFT_WHOLE_PER_CONVERSATION: usize = 4_096;

impl PrefixTracker {
    /// The messages of `conversation` that are to stay as the client sends
    /// them.
    pub fn left_whole(&self, conversation: Option<u64>) -> BTreeSet<u64> {
        conversation
            .and_then(|key| Some(self.left_whole.lock().ok()?.get(&key)?.1.clone()))
            .unwrap_or_default()
    }

    /// Keep `messages` as the client sends them from now on.
    pub fn leave_whole(&self, conversation: u64, messages: impl IntoIterator<Item = u64>) {
        let now = self.now();
        let Ok(mut map) = self.left_whole.lock() else {
            return;
        };
        if map.len() >= RETRIEVED_CONVERSATIONS
            && !map.contains_key(&conversation)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| *key)
        {
            map.remove(&oldest);
        }
        let (at, held) = map
            .entry(conversation)
            .or_insert_with(|| (now, BTreeSet::new()));
        *at = now;
        for message in messages {
            if held.len() >= LEFT_WHOLE_PER_CONVERSATION {
                break;
            }
            held.insert(message);
        }
    }

    /// The provider's cache is gone, and with it the reason to leave them.
    pub fn compress_again(&self, conversation: Option<u64>) {
        if let (Some(key), Ok(mut map)) = (conversation, self.left_whole.lock()) {
            map.remove(&key);
        }
    }
}
