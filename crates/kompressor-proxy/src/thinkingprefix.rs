//! Whether this proxy changed what a thinking block is bound to
//! (`proxy.guard_thinking_prefix`).
//!
//! On the models of [`BOUND`] a `thinking` block's signature covers the prompt
//! in front of it: `system`, `tools`, and every earlier message. Sent back
//! behind anything else, it is refused with a 400, or dropped, by what the
//! request's `thinking.block_binding` asks for. [`crate::guard`] compares the
//! outgoing body with the client's; this compares it with what the
//! conversation's *previous* request sent, because that is what the block was
//! signed behind. It reads the drift tracker, which holds that already.
//!
//! `observe` counts a trip and names its cause. `enforce` also keeps from
//! happening what this proxy chooses to do: a conversation with a bound block
//! is not recompacted when its cache lapses, and a fetched fragment is not put
//! back inline in history that went out behind a marker. The rest has no
//! better body to send than the one it sends, so it is counted either way.
//!
//! A restart is only a suspicion when the request goes out: what an earlier
//! process sent is not known, and most often the same bytes go out again. The
//! provider's answer settles it, and it is counted then ([`forgot`]).

use kompressor_stats::context::{DRIFT_BETA, DRIFT_HISTORY, DRIFT_SYSTEM, PrefixObservation};

use crate::drift::Compared;

/// Models that check the prompt in front of a thinking block. An id that
/// starts with one of these is that model.
const BOUND: [&str; 9] = [
    "claude-fable-5-1",
    "claude-fable-5-2",
    "claude-haiku-5-5",
    "claude-mythos-5-1",
    "claude-mythos-5-2",
    "claude-opus-5-5",
    "claude-opus-5-6",
    "claude-sonnet-5-5",
    "claude-sonnet-5-6",
];

/// Whether `model` checks the prompt in front of a thinking block. Reads past
/// the vendor prefixes gateways and cloud platforms put before the id. A
/// model that is not known does not: the guard would count what nobody
/// refuses.
pub(crate) fn binds(model: &str) -> bool {
    model
        .find("claude-")
        .map(|at| &model[at..])
        .is_some_and(|id| BOUND.iter().any(|known| id.starts_with(known)))
}

/// Why the prompt in front of a thinking block is not the one it was signed
/// behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// A turn that found the cache gone compressed the whole conversation.
    Recompaction,
    /// A fetched fragment went back inline in a message sent with a marker.
    Promotion,
    /// This request or the one before it went out as the client sent it,
    /// compression having run out of time or failed.
    Timeout,
    /// The conversation's first request since the proxy started, which no
    /// longer knows what it had sent for it.
    Restart,
    /// The answer was given behind a retrieve round the client never saw.
    RetrieveRound,
    Tools,
    System,
    Other,
}

impl Cause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Cause::Recompaction => "recompaction",
            Cause::Promotion => "promotion",
            Cause::Timeout => "timeout",
            Cause::Restart => "restart",
            Cause::RetrieveRound => "retrieve_round",
            Cause::Tools => "tools",
            Cause::System => "system",
            Cause::Other => "other",
        }
    }
}

/// What this request did that can change history, for [`check`] to name.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Did {
    pub(crate) recompacted: bool,
    pub(crate) promoted: bool,
    pub(crate) gave_up: bool,
    /// What an earlier process sent for this conversation may be unknown.
    pub(crate) may_have_forgotten: bool,
}

/// Whether a thinking block went out behind something else than it was signed
/// behind, by this proxy's doing. `last_thinking` is the last message of the
/// outgoing body that holds one: if any block follows a change, that one does.
pub(crate) fn check(compared: &Compared, last_thinking: Option<usize>, did: Did) -> Option<Cause> {
    let last = last_thinking?;
    if compared.first {
        return did.may_have_forgotten.then_some(Cause::Restart);
    }
    // The beta header is not part of what a block is bound to.
    let opening = compared.drift_out & !DRIFT_HISTORY & !DRIFT_BETA;
    if opening != 0 {
        return Some(if did.gave_up || compared.previous_gave_up {
            Cause::Timeout
        } else if opening & DRIFT_SYSTEM != 0 {
            Cause::System
        } else {
            Cause::Tools
        });
    }
    if compared.history_out_at.is_some_and(|at| last > at as usize) {
        return Some(if did.recompacted {
            Cause::Recompaction
        } else if did.gave_up || compared.previous_gave_up {
            Cause::Timeout
        } else if did.promoted {
            Cause::Promotion
        } else {
            Cause::Other
        });
    }
    // Nothing that was sent has changed, but the answer to it was given behind
    // more than was sent, and stands where that would have been.
    compared
        .hidden_behind
        .is_some_and(|sent| last >= sent)
        .then_some(Cause::RetrieveRound)
}

/// The least one token takes of a rendered message. Real prompts run at 2.8
/// bytes a token; erring low here calls more of a rewrite new.
const LEAST_BYTES_PER_TOKEN: u64 = 2;

/// The most tokens after the last thinking block that count as new without
/// asking further: encoded images make the byte count mean nothing.
const MOST_NEW_TOKENS: u64 = 20_000;

/// Whether the first request after a restart did go out behind something else
/// than the provider had, by its answer. `not_read` is what it did not serve
/// from its cache, `since_thinking_bytes` the size of the conversation from its
/// last thinking block on.
///
/// It did not where the provider says so, by finding the prompt the one before
/// it or every block in place, or shows it, by having read everything in front
/// of the last block. Failing that it did: an entry that merely expired looks
/// the same, and is counted.
pub(crate) fn forgot(
    seen: &PrefixObservation,
    not_read: Option<u64>,
    since_thinking_bytes: u64,
) -> bool {
    let same = seen.provider_diff.as_deref() == Some("match");
    let in_place = seen.thinking_dropped == Some(0) && seen.thinking_mismatched == Some(0);
    let new = (since_thinking_bytes / LEAST_BYTES_PER_TOKEN).min(MOST_NEW_TOKENS);
    !(same || in_place || not_read.is_some_and(|tokens| tokens <= new))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Priced models that carry no such check. A model added to the price
    /// table has to be put here or in [`BOUND`].
    const UNBOUND: [&str; 10] = [
        "claude-fable-5",
        "claude-haiku-4-5",
        "claude-mythos-5",
        "claude-opus-4-5",
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-sonnet-4-6",
        "claude-sonnet-5",
    ];

    #[test]
    fn every_priced_model_is_classified() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../../fixtures/anthropic-prices.json")).unwrap();
        for model in table["models"].as_object().unwrap().keys() {
            assert!(
                binds(model) != UNBOUND.iter().any(|known| model == known),
                "{model}: does it bind thinking blocks to their prefix?"
            );
        }
    }

    #[test]
    fn a_model_is_known_behind_a_vendor_prefix_and_with_a_date() {
        for bound in [
            "claude-opus-5-6",
            "claude-opus-5-5-20260901",
            "anthropic/claude-haiku-5-5",
            "us.anthropic.claude-sonnet-5-6-v1:0",
        ] {
            assert!(binds(bound), "{bound}");
        }
        for not in ["claude-opus-5", "claude-opus-4-8", "gpt-5.5", ""] {
            assert!(!binds(not), "{not}");
        }
    }

    fn history_at(at: u32) -> Compared {
        Compared {
            compared: true,
            drift_out: DRIFT_HISTORY,
            history_out_at: Some(at),
            ..Compared::default()
        }
    }

    #[test]
    fn only_a_block_behind_the_change_counts() {
        let did = Did::default();
        assert_eq!(check(&history_at(2), Some(3), did), Some(Cause::Other));
        assert_eq!(check(&history_at(3), Some(3), did), None);
        assert_eq!(check(&history_at(2), None, did), None);
        let still = Compared {
            compared: true,
            ..Compared::default()
        };
        assert_eq!(check(&still, Some(9), did), None);
        let beta = Compared {
            drift_out: DRIFT_BETA,
            ..still
        };
        assert_eq!(check(&beta, Some(9), did), None);
    }

    #[test]
    fn a_hidden_round_counts_for_the_answer_given_behind_it() {
        let hidden = Compared {
            compared: true,
            hidden_behind: Some(4),
            ..Compared::default()
        };
        let did = Did::default();
        assert_eq!(check(&hidden, Some(4), did), Some(Cause::RetrieveRound));
        // The answer carried no thinking: earlier blocks are where they were.
        assert_eq!(check(&hidden, Some(3), did), None);
    }

    /// The three first requests after the restart of 2026-12-30, as filed.
    #[test]
    fn the_answer_settles_whether_a_restart_forgot_anything() {
        let said = |diff: &str, dropped| PrefixObservation {
            provider_diff: Some(diff.into()),
            thinking_dropped: dropped,
            thinking_mismatched: dropped.map(|_| 0),
            ..PrefixObservation::default()
        };
        // 21 blocks dropped, and all of them before the restart.
        assert!(!forgot(&said("match", Some(21)), Some(615), 1_500));
        assert!(forgot(&said("not_found", Some(16)), Some(222_950), 9_000));
        assert!(!forgot(&said("not_found", Some(0)), Some(222_950), 9_000));
        // A client that asks for neither leaves the cache to go by.
        let silent = PrefixObservation::default();
        assert!(!forgot(&silent, Some(700), 2_000));
        assert!(forgot(&silent, Some(1_100), 2_000));
        assert!(forgot(&silent, None, 2_000));
        assert!(forgot(&silent, Some(100_000), 5_000_000));
    }

    #[test]
    fn the_first_request_counts_only_where_something_may_be_forgotten() {
        let first = Compared {
            first: true,
            ..Compared::default()
        };
        let forgot = Did {
            may_have_forgotten: true,
            ..Did::default()
        };
        assert_eq!(check(&first, Some(1), forgot), Some(Cause::Restart));
        assert_eq!(check(&first, Some(1), Did::default()), None);
        assert_eq!(check(&first, None, forgot), None);
    }
}
