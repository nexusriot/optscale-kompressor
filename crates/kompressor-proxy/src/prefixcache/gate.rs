//! What the net-cost gate (`proxy.elision_gate`) keeps per conversation: the
//! prompt it prices a fetch against, and the decisions it has pinned.

use std::collections::BTreeMap;
use std::time::Instant;

use kompressor_engine::gate::GatePin;

use super::PrefixTracker;
use super::retrieved::RETRIEVED_CONVERSATIONS;

/// One conversation's net-cost gate pins, with when it last pinned anything.
pub(super) type PinnedGate = (Instant, BTreeMap<u64, GatePin>);

/// Most messages one conversation may hold a net-cost gate pin for. Past it a
/// new message is decided against the current prompt on every turn, which can
/// move its bytes; a conversation with this many handle-bearing tool results
/// has not been seen.
pub(super) const GATE_PINS_PER_CONVERSATION: usize = 4_096;

impl PrefixTracker {
    /// File the whole billed prompt of a conversation's answered request.
    ///
    /// A retrieve turn reports usage summed over its rounds, so the figure is
    /// divided by the upstream calls it took: what one round re-read, which is
    /// what the next fetch will cost again.
    pub fn record_prompt(&self, conversation: u64, prompt_tokens: u32, rounds: u32) {
        let Ok(mut prompts) = self.prompts.lock() else {
            return;
        };
        if prompts.len() >= RETRIEVED_CONVERSATIONS
            && !prompts.contains_key(&conversation)
            && let Some(evict) = prompts.keys().next().copied()
        {
            prompts.remove(&evict);
        }
        prompts.insert(conversation, prompt_tokens / rounds.saturating_add(1));
    }

    /// The prompt [`Self::record_prompt`] last filed for `conversation`.
    pub fn last_prompt(&self, conversation: u64) -> Option<u32> {
        self.prompts.lock().ok()?.get(&conversation).copied()
    }

    /// The net-cost gate's pins for `conversation`, to hand back to the engine.
    pub fn gate_pins(&self, conversation: Option<u64>) -> BTreeMap<u64, GatePin> {
        conversation
            .and_then(|key| {
                let pins = self.gate_pins.lock().ok()?;
                pins.get(&key).map(|(_, held)| held.clone())
            })
            .unwrap_or_default()
    }

    /// Pin what the gate decided for the first time. A pin already held is
    /// never replaced: the first decision is the one whose bytes went out.
    pub fn record_gate_pins(&self, conversation: Option<u64>, pins: &[(u64, GatePin)]) {
        let (Some(conversation), false) = (conversation, pins.is_empty()) else {
            return;
        };
        let now = self.now();
        let Ok(mut map) = self.gate_pins.lock() else {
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
            .or_insert_with(|| (now, BTreeMap::new()));
        *at = now;
        for (key, pin) in pins {
            if held.len() >= GATE_PINS_PER_CONVERSATION {
                break;
            }
            held.entry(*key).or_insert(*pin);
        }
    }
}
