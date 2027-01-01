//! The tracker as the state file keeps it (`crate::persist`), and back.

use std::collections::HashMap;

use kompressor_engine::gate::GatePin;
use kompressor_engine::refs::RefId;

use super::gate::GATE_PINS_PER_CONVERSATION;
use super::identity::{IDENTITY_DEPTH, Identities, Identity, fingerprint};
use super::leftwhole::LEFT_WHOLE_PER_CONVERSATION;
use super::retrieved::{
    DEMAND_WINDOW, Fetched, RETRIEVED_CONVERSATIONS, RETRIEVED_PER_CONVERSATION,
};
use super::{Lineage, PrefixTracker, REMEMBER, Seen};

/// Everything a [`PrefixTracker`] holds that a restart should not forget, in
/// the state file's terms (`crate::persist`): ages in place of instants,
/// lists in place of maps, and no message text.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct TrackerRecord {
    /// Cache reads, billed prompt and cache writes, summed: the measured
    /// blend a promotion is priced against.
    billed: [u64; 3],
    conversations: Vec<SeenRecord>,
    openings: Vec<OpeningRecord>,
    histories: Vec<HistoryRecord>,
    reopened: u64,
    lineages: Vec<LineageRecord>,
    retrieved: Vec<RetrievedRecord>,
    /// `[conversation, client requests seen]`.
    turns: Vec<[u64; 2]>,
    /// The net-cost gate's pins. Without them a restart re-decides every
    /// message against the prompt as it is now, and a message whose decision
    /// flips changes bytes the provider has cached.
    gate_pins: Vec<GatePinsRecord>,
    /// Messages to go on leaving whole. Defaulted so a file written before the
    /// field existed still loads.
    #[serde(default)]
    left_whole: Vec<LeftWholeRecord>,
    /// `[conversation, prompt tokens]`: what the gate prices a new message's
    /// fetch against until the conversation's next response is filed.
    prompts: Vec<[u64; 2]>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct GatePinsRecord {
    conversation: u64,
    age_ms: u64,
    /// `(read key, pin)`, read keys being hashes of the message, not its text.
    pins: Vec<(u64, GatePin)>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct LeftWholeRecord {
    conversation: u64,
    age_ms: u64,
    /// Read keys, as in [`GatePinsRecord`].
    messages: Vec<u64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct SeenRecord {
    conversation: u64,
    age_ms: u64,
    cache_read: Option<u32>,
    was_warm: bool,
    floor: Option<usize>,
    rounds: u32,
    idled_past_ttl: bool,
    most_messages: usize,
    rewritten: bool,
    opened_with: Option<u32>,
    /// Defaulted so a file written before the field existed still loads.
    #[serde(default)]
    compressed: bool,
}

/// One registered opening: the chain hash over its first `len` messages.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct OpeningRecord {
    len: usize,
    hash: u64,
    conversation: u64,
    age_ms: u64,
}

/// A conversation's longest history, as identity-chain hashes.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct HistoryRecord {
    conversation: u64,
    chain: Vec<u64>,
    age_ms: u64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct LineageRecord {
    key: u64,
    conversation: u64,
    model: String,
    age_ms: u64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct RetrievedRecord {
    conversation: u64,
    handles: Vec<FetchedRecord>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct FetchedRecord {
    /// The handle's twelve characters, without `k_`.
    handle: String,
    first_request: String,
    promoted: bool,
    fetches: u32,
    inlined: bool,
    recent: Vec<u64>,
}

/// Keep the `cap` newest of `items`, by `age`.
pub(crate) fn newest<T>(mut items: Vec<T>, cap: usize, age: impl Fn(&T) -> u64) -> Vec<T> {
    if items.len() > cap {
        items.sort_by_key(|item| age(item));
        items.truncate(cap);
    }
    items
}

impl PrefixTracker {
    /// What this tracker holds, for the state file. Conversations in `skip`
    /// are left out of the per-conversation cache evidence and watermark, so
    /// the next process treats them as new.
    pub(crate) fn snapshot(
        &self,
        clock: &crate::persist::Clock,
        skip: &std::collections::HashSet<u64>,
    ) -> TrackerRecord {
        let billed = self
            .billed
            .lock()
            .map(|billed| [billed.0, billed.1, billed.2])
            .unwrap_or_default();
        let conversations = self
            .seen
            .lock()
            .map(|seen| {
                seen.iter()
                    .filter(|(key, _)| !skip.contains(key))
                    .map(|(key, entry)| SeenRecord {
                        conversation: *key,
                        age_ms: clock.age(entry.at),
                        cache_read: entry.cache_read,
                        was_warm: entry.was_warm,
                        floor: entry.floor,
                        rounds: entry.rounds,
                        idled_past_ttl: entry.idled_past_ttl,
                        most_messages: entry.most_messages,
                        rewritten: entry.rewritten,
                        opened_with: entry.opened_with,
                        compressed: entry.compressed,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (openings, histories, reopened) = self
            .ids
            .lock()
            .map(|ids| {
                (
                    ids.by_prefix
                        .iter()
                        .map(|(&(len, hash), entry)| OpeningRecord {
                            len,
                            hash,
                            conversation: entry.id,
                            age_ms: clock.age(entry.at),
                        })
                        .collect(),
                    ids.history
                        .iter()
                        .map(|(&conversation, (chain, at))| HistoryRecord {
                            conversation,
                            chain: chain.clone(),
                            age_ms: clock.age(*at),
                        })
                        .collect(),
                    ids.reopened,
                )
            })
            .unwrap_or_default();
        let lineages = self
            .lineages
            .lock()
            .map(|lineages| {
                lineages
                    .iter()
                    .filter(|(_, lineage)| lineage.model.len() <= crate::persist::MAX_TEXT_BYTES)
                    .map(|(&key, lineage)| LineageRecord {
                        key,
                        conversation: lineage.fingerprint,
                        model: lineage.model.clone(),
                        age_ms: clock.age(lineage.at),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let retrieved = self
            .retrieved
            .lock()
            .map(|map| {
                map.iter()
                    .map(|(&conversation, held)| RetrievedRecord {
                        conversation,
                        handles: held
                            .iter()
                            .map(|(id, fetched)| FetchedRecord {
                                handle: id.body().to_string(),
                                first_request: shortened(&fetched.first_request),
                                promoted: fetched.promoted,
                                fetches: fetched.fetches,
                                inlined: fetched.inlined,
                                recent: fetched.recent.clone(),
                            })
                            .collect(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let turns = self
            .turns
            .lock()
            .map(|turns| turns.iter().map(|(&key, &turn)| [key, turn]).collect())
            .unwrap_or_default();
        let gate_pins = self
            .gate_pins
            .lock()
            .map(|map| {
                map.iter()
                    .map(|(&conversation, (at, held))| GatePinsRecord {
                        conversation,
                        age_ms: clock.age(*at),
                        pins: held.iter().map(|(&key, &pin)| (key, pin)).collect(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let prompts = self
            .prompts
            .lock()
            .map(|prompts| {
                prompts
                    .iter()
                    .map(|(&key, &tokens)| [key, u64::from(tokens)])
                    .collect()
            })
            .unwrap_or_default();
        TrackerRecord {
            billed,
            conversations,
            openings,
            histories,
            reopened,
            lineages,
            retrieved,
            turns,
            gate_pins,
            left_whole: self.left_whole_record(clock),
            prompts,
        }
    }

    fn left_whole_record(&self, clock: &crate::persist::Clock) -> Vec<LeftWholeRecord> {
        let Ok(map) = self.left_whole.lock() else {
            return Vec::new();
        };
        map.iter()
            .map(|(&conversation, (at, held))| LeftWholeRecord {
                conversation,
                age_ms: clock.age(*at),
                messages: held.iter().copied().collect(),
            })
            .collect()
    }

    fn restore_left_whole(&self, records: Vec<LeftWholeRecord>, clock: &crate::persist::Clock) {
        let Ok(mut map) = self.left_whole.lock() else {
            return;
        };
        *map = newest(records, RETRIEVED_CONVERSATIONS, |left| left.age_ms)
            .into_iter()
            .map(|left| {
                let held = left
                    .messages
                    .into_iter()
                    .take(LEFT_WHOLE_PER_CONVERSATION)
                    .collect();
                (left.conversation, (clock.at(left.age_ms), held))
            })
            .collect();
    }

    /// Replace what this tracker holds with `record`, each table cut to its
    /// cap, newest first. Returns how many conversations it now remembers.
    pub(crate) fn restore(&self, record: TrackerRecord, clock: &crate::persist::Clock) -> usize {
        if let Ok(mut billed) = self.billed.lock() {
            *billed = (record.billed[0], record.billed[1], record.billed[2]);
        }
        let conversations = newest(record.conversations, REMEMBER, |entry| entry.age_ms);
        let remembered = conversations.len();
        if let Ok(mut seen) = self.seen.lock() {
            *seen = conversations
                .into_iter()
                .map(|entry| {
                    (
                        entry.conversation,
                        Seen {
                            at: clock.at(entry.age_ms),
                            cache_read: entry.cache_read,
                            was_warm: entry.was_warm,
                            floor: entry.floor,
                            rounds: entry.rounds,
                            idled_past_ttl: entry.idled_past_ttl,
                            most_messages: entry.most_messages,
                            rewritten: entry.rewritten,
                            opened_with: entry.opened_with,
                            compressed: entry.compressed,
                        },
                    )
                })
                .collect();
        }
        if let Ok(mut ids) = self.ids.lock() {
            let mut restored = Identities {
                reopened: record.reopened,
                ..Identities::default()
            };
            let openings = record
                .openings
                .into_iter()
                .filter(|opening| (1..=IDENTITY_DEPTH).contains(&opening.len))
                .collect();
            for opening in newest(openings, REMEMBER, |opening| opening.age_ms) {
                let fresh = restored
                    .by_prefix
                    .insert(
                        (opening.len, opening.hash),
                        Identity {
                            id: opening.conversation,
                            at: clock.at(opening.age_ms),
                        },
                    )
                    .is_none();
                if fresh {
                    *restored.lengths.entry(opening.len).or_insert(0) += 1;
                }
            }
            for mut history in newest(record.histories, REMEMBER, |history| history.age_ms) {
                history.chain.truncate(IDENTITY_DEPTH);
                restored.history.insert(
                    history.conversation,
                    (history.chain, clock.at(history.age_ms)),
                );
            }
            *ids = restored;
        }
        if let Ok(mut lineages) = self.lineages.lock() {
            *lineages = newest(record.lineages, REMEMBER, |lineage| lineage.age_ms)
                .into_iter()
                .filter(|lineage| lineage.model.len() <= crate::persist::MAX_TEXT_BYTES)
                .map(|lineage| {
                    (
                        lineage.key,
                        Lineage {
                            fingerprint: lineage.conversation,
                            model: lineage.model,
                            at: clock.at(lineage.age_ms),
                        },
                    )
                })
                .collect();
        }
        if let Ok(mut map) = self.retrieved.lock() {
            map.clear();
            for conversation in record.retrieved.into_iter().take(RETRIEVED_CONVERSATIONS) {
                let held: HashMap<RefId, Fetched> = conversation
                    .handles
                    .into_iter()
                    .filter_map(|fetched| {
                        let id = RefId::parse(&fetched.handle)?;
                        let mut recent = fetched.recent;
                        let surplus = recent.len().saturating_sub(DEMAND_WINDOW as usize);
                        recent.drain(..surplus);
                        Some((
                            id,
                            Fetched {
                                first_request: shortened(&fetched.first_request),
                                promoted: fetched.promoted,
                                fetches: fetched.fetches,
                                inlined: fetched.inlined,
                                recent,
                            },
                        ))
                    })
                    .take(RETRIEVED_PER_CONVERSATION)
                    .collect();
                map.insert(conversation.conversation, held);
            }
        }
        if let Ok(mut turns) = self.turns.lock() {
            *turns = record
                .turns
                .into_iter()
                .take(RETRIEVED_CONVERSATIONS)
                .map(|[key, turn]| (key, turn))
                .collect();
        }
        if let Ok(mut map) = self.gate_pins.lock() {
            *map = newest(record.gate_pins, RETRIEVED_CONVERSATIONS, |pins| {
                pins.age_ms
            })
            .into_iter()
            .map(|pins| {
                let held = pins
                    .pins
                    .into_iter()
                    .take(GATE_PINS_PER_CONVERSATION)
                    .collect();
                (pins.conversation, (clock.at(pins.age_ms), held))
            })
            .collect();
        }
        self.restore_left_whole(record.left_whole, clock);
        if let Ok(mut prompts) = self.prompts.lock() {
            *prompts = record
                .prompts
                .into_iter()
                .take(RETRIEVED_CONVERSATIONS)
                .map(|[key, tokens]| (key, u32::try_from(tokens).unwrap_or(u32::MAX)))
                .collect();
        }
        remembered
    }
}

/// A request id as the state file keeps it: as it is when short, else a
/// hash of it. Only ever compared for equality with another request's id,
/// and after a restart every request is another one.
fn shortened(request_id: &str) -> String {
    if request_id.len() <= crate::persist::MAX_TEXT_BYTES {
        request_id.to_string()
    } else {
        format!(
            "fnv:{:016x}",
            fingerprint(&[request_id]).unwrap_or_default()
        )
    }
}

#[cfg(test)]
#[path = "persisted_tests.rs"]
mod tests;
