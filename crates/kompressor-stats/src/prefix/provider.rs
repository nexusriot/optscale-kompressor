//! The provider's own account of the prefix, beside the proxy's.
//!
//! Anthropic answers a client that asks it to compare a request with an earlier
//! one, and lists the thinking blocks it dropped. The proxy records both as they
//! pass. Here they are counted, and held against what the drift comparison saw
//! on the same request: where both speak and disagree, one of them is wrong,
//! and the request is listed so that it can be looked at.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use super::Observed;
use crate::context::{DRIFT_BETA, drift_names};

/// Disagreements listed; past it they are only counted.
const LISTED: usize = 50;

/// Tools listed, largest first.
const TOOLS_LISTED: usize = 100;

/// How many requests share one label.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labelled {
    pub label: String,
    pub requests: u64,
}

/// One request on which the provider and the proxy tell different stories.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disagreement {
    pub request_id: String,
    pub model: String,
    pub provider: String,
    /// The segments the proxy saw reach the provider changed; empty for none.
    pub proxy: Vec<String>,
}

/// Thinking blocks newly dropped, by what happened on the request that lost
/// them. A dropped block is reported again on every later turn that carries
/// it; here it counts once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDrops {
    /// The guard's cause where it tripped, else `proxy` for another change of
    /// the proxy's, `client` for one the client made, `first_seen` for a
    /// conversation that arrived with them (after a compaction, most often),
    /// or `unexplained`.
    pub cause: String,
    /// The provider's reason for most of them.
    pub reason: String,
    pub requests: u64,
    pub blocks: u64,
}

/// One rendered tool, over the recorded tool lists that carry it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReport {
    pub name: String,
    /// Its largest rendering.
    pub bytes: u32,
    pub lists: u64,
}

/// What the provider said, for one tenant and one window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReport {
    /// Requests of Anthropic's that continue an earlier one.
    pub continuing: u64,
    /// Of those, the ones whose client asked for a comparison.
    pub asked: u64,
    /// Of those, the ones the provider gave a verdict on: not `pending`,
    /// `not_found` or `unavailable`.
    pub told: u64,
    /// Every answer, by what it was.
    pub answers: Vec<Labelled>,
    /// Same prompt, and the prefix was lost all the same: an expiry.
    pub lapsed: u64,
    /// Requests on which the provider and the proxy both speak about the
    /// prompt, and those on which they agree whether it changed.
    pub comparable: u64,
    pub agreed: u64,
    pub disagreements: Vec<Disagreement>,
    /// Requests on which the provider reported on thinking blocks at all.
    pub thinking_reported: u64,
    /// Dropped blocks, each counted on every request that carried it.
    pub thinking_dropped: u64,
    /// The same, each counted once, and by cause.
    pub thinking_lost: u64,
    pub new_drops: Vec<NewDrops>,
    pub thinking_mismatched: u64,
    /// Requests that went out with something this proxy had changed since the
    /// turn before, and of those the ones that lost or bent a thinking block.
    pub rewritten: u64,
    pub rewritten_affected: u64,
    /// What clients ask for when a thinking block fails the prefix check.
    pub policies: Vec<Labelled>,
    /// Requests on which `proxy.guard_thinking_prefix` tripped, by cause.
    pub prefix_trips: Vec<Labelled>,
    /// The recorded tools (`proxy.record_tool_sizes`), largest first.
    pub tools: Vec<ToolReport>,
}

/// The counts a [`ProviderReport`] is finished from.
#[derive(Default)]
pub(super) struct Provider {
    report: ProviderReport,
    answers: BTreeMap<String, u64>,
    policies: BTreeMap<String, u64>,
    trips: BTreeMap<String, u64>,
    tools: BTreeMap<String, (u32, u64)>,
    /// How many each conversation had on its latest request that said.
    dropped: HashMap<String, u32>,
    new_drops: BTreeMap<(String, String), (u64, u64)>,
}

impl Provider {
    /// How many more blocks `row` lost than its conversation's request before
    /// it. A conversation already under way when the window opens has no
    /// request before it here, and what it had lost by then is not new.
    fn newly_dropped(&mut self, row: &Observed) -> u32 {
        let seen = &row.observation;
        let (Some(now), Some(conversation)) = (seen.thinking_dropped, &row.conversation) else {
            return 0;
        };
        let before = self.dropped.insert(conversation.clone(), now);
        let new = match before {
            Some(before) => now.saturating_sub(before),
            None if seen.compared => 0,
            None => now,
        };
        if new > 0 {
            let cause = match &seen.thinking_prefix {
                Some(cause) => cause,
                None if seen.drift_out & !DRIFT_BETA != 0 => "proxy",
                None if seen.drift_in & !DRIFT_BETA != 0 => "client",
                None if !seen.compared => "first_seen",
                None => "unexplained",
            };
            let reason = seen
                .thinking_drop_reasons
                .iter()
                .max_by_key(|(_, count)| **count)
                .map_or("", |(reason, _)| reason);
            let entry = self
                .new_drops
                .entry((cause.to_string(), reason.to_string()))
                .or_default();
            entry.0 += 1;
            entry.1 += u64::from(new);
        }
        new
    }

    /// Rows come oldest first.
    pub(super) fn add(&mut self, row: &Observed, lost: bool) {
        let seen = &row.observation;
        for tool in &seen.tool_sizes {
            let entry = self.tools.entry(tool.name.clone()).or_default();
            entry.0 = entry.0.max(tool.bytes);
            entry.1 += 1;
        }
        if let Some(cause) = &seen.thinking_prefix {
            *self.trips.entry(cause.clone()).or_default() += 1;
        }
        if row.api_family != "anthropic_messages" {
            return;
        }
        let new = self.newly_dropped(row);
        let report = &mut self.report;
        report.thinking_lost += u64::from(new);
        if let Some(policy) = &seen.mismatch_policy {
            *self.policies.entry(policy.clone()).or_default() += 1;
        }
        let (dropped, mismatched) = (seen.thinking_dropped, seen.thinking_mismatched);
        let affected = new > 0 || mismatched.unwrap_or(0) > 0;
        report.thinking_reported += u64::from(dropped.is_some() || mismatched.is_some());
        report.thinking_dropped += u64::from(dropped.unwrap_or(0));
        report.thinking_mismatched += u64::from(mismatched.unwrap_or(0));
        if seen.drift_out != 0 {
            report.rewritten += 1;
            report.rewritten_affected += u64::from(affected);
        }
        report.continuing += u64::from(seen.compared);
        report.asked += u64::from(seen.compared && seen.provider_asked);
        let Some(diff) = seen.provider_diff.as_deref() else {
            return;
        };
        *self.answers.entry(diff.to_string()).or_default() += 1;
        if matches!(diff, "pending" | "not_found" | "unavailable") {
            return;
        }
        report.told += u64::from(seen.compared);
        report.lapsed += u64::from(diff == "match" && lost);
        // The proxy keeps a conversation per model, so a change of model is a
        // first request to it and there is nothing of its own to hold up.
        if !seen.compared || diff == "model_changed" {
            return;
        }
        // The provider calls a changed beta header `unavailable`, not a
        // changed prompt.
        let changed = ((seen.drift_in & !seen.repaired) | seen.drift_out) & !DRIFT_BETA;
        report.comparable += 1;
        if (changed != 0) == (diff != "match") {
            report.agreed += 1;
        } else {
            // The latest ones are kept.
            if report.disagreements.len() == LISTED {
                report.disagreements.remove(0);
            }
            report.disagreements.push(Disagreement {
                request_id: row.request_id.clone(),
                model: row.model.clone(),
                provider: diff.to_string(),
                proxy: drift_names(changed)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            });
        }
    }

    pub(super) fn finish(mut self) -> ProviderReport {
        self.report.disagreements.reverse();
        let mut tools: Vec<ToolReport> = self
            .tools
            .into_iter()
            .map(|(name, (bytes, lists))| ToolReport { name, bytes, lists })
            .collect();
        tools.sort_by_key(|tool| std::cmp::Reverse(tool.bytes));
        tools.truncate(TOOLS_LISTED);
        ProviderReport {
            answers: labelled(self.answers),
            policies: labelled(self.policies),
            prefix_trips: labelled(self.trips),
            tools,
            new_drops: self
                .new_drops
                .into_iter()
                .map(|((cause, reason), (requests, blocks))| NewDrops {
                    cause,
                    reason,
                    requests,
                    blocks,
                })
                .collect(),
            ..self.report
        }
    }
}

fn labelled(counts: BTreeMap<String, u64>) -> Vec<Labelled> {
    counts
        .into_iter()
        .map(|(label, requests)| Labelled { label, requests })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{DRIFT_SYSTEM, PrefixObservation, ToolSize};

    fn row(id: &str, observation: PrefixObservation) -> Observed {
        Observed {
            request_id: id.into(),
            api_family: "anthropic_messages".into(),
            model: "m".into(),
            conversation: None,
            read: Some(0),
            prompt: 0,
            rounds: 0,
            observation,
        }
    }

    fn told(diff: &str, drift_in: u8, drift_out: u8) -> PrefixObservation {
        PrefixObservation {
            compared: true,
            provider_asked: true,
            provider_diff: Some(diff.into()),
            drift_in,
            drift_out,
            ..PrefixObservation::default()
        }
    }

    #[test]
    fn the_two_accounts_are_held_against_each_other() {
        let mut provider = Provider::default();
        provider.add(&row("a", told("match", 0, 0)), false);
        provider.add(&row("b", told("match", 0, 0)), true);
        provider.add(&row("c", told("system_changed", DRIFT_SYSTEM, 0)), true);
        // A changed header is not a changed prompt.
        provider.add(&row("d", told("match", DRIFT_BETA, 0)), false);
        provider.add(&row("e", told("match", DRIFT_SYSTEM, 0)), false);
        provider.add(&row("f", told("messages_changed", 0, 0)), true);
        provider.add(&row("g", told("pending", 0, 0)), false);
        provider.add(&row("h", told("model_changed", 0, 0)), false);
        let report = provider.finish();
        assert_eq!((report.continuing, report.asked, report.told), (8, 8, 7));
        assert_eq!(report.lapsed, 1);
        assert_eq!((report.comparable, report.agreed), (6, 4));
        let listed: Vec<&str> = report
            .disagreements
            .iter()
            .map(|each| each.request_id.as_str())
            .collect();
        assert_eq!(listed, ["f", "e"], "newest first");
        assert_eq!(report.disagreements[1].proxy, ["system"]);
        assert!(report.disagreements[0].proxy.is_empty());
        assert_eq!(
            report.answers.iter().map(|each| each.requests).sum::<u64>(),
            8
        );
    }

    #[test]
    fn lost_thinking_is_counted_and_put_beside_the_proxys_rewrites() {
        let mut provider = Provider::default();
        let seen = |drift_out, dropped| PrefixObservation {
            drift_out,
            thinking_dropped: Some(dropped),
            thinking_mismatched: Some(0),
            mismatch_policy: Some("drop_block".into()),
            tool_sizes: vec![ToolSize {
                name: "Read".into(),
                bytes: 100 + dropped,
            }],
            ..PrefixObservation::default()
        };
        let mut add = |id, observation| {
            let mut row = row(id, observation);
            row.conversation = Some("c".into());
            provider.add(&row, false);
        };
        add("a", seen(0, 0));
        add("b", seen(DRIFT_SYSTEM, 3));
        add("c", seen(DRIFT_SYSTEM, 3));
        let report = provider.finish();
        assert_eq!((report.thinking_reported, report.thinking_dropped), (3, 6));
        assert_eq!(report.thinking_lost, 3, "the same three, seen twice");
        assert_eq!((report.rewritten, report.rewritten_affected), (2, 1));
        assert_eq!(report.policies[0].requests, 3);
        assert_eq!((report.tools[0].bytes, report.tools[0].lists), (103, 3));
    }

    #[test]
    fn a_dropped_block_counts_once_and_under_what_lost_it() {
        let mut provider = Provider::default();
        let mut add = |conversation: &str, compared, dropped, edit: fn(&mut PrefixObservation)| {
            let mut seen = PrefixObservation {
                compared,
                thinking_dropped: dropped,
                thinking_drop_reasons: [("prefix".to_string(), 1)].into(),
                ..PrefixObservation::default()
            };
            edit(&mut seen);
            let mut row = row("r", seen);
            row.conversation = Some(conversation.into());
            provider.add(&row, false);
        };
        let as_is: fn(&mut PrefixObservation) = |_| {};
        // Compacted by its client, then a promotion of ours, then an edit.
        add("a", false, Some(21), as_is);
        add("a", true, Some(21), as_is);
        add("a", true, None, as_is);
        add("a", true, Some(23), |seen| {
            seen.drift_out = DRIFT_SYSTEM;
            seen.thinking_prefix = Some("promotion".into());
        });
        add("a", true, Some(24), |seen| seen.drift_in = DRIFT_SYSTEM);
        // Fewer, because the client left some out, and then one more.
        add("a", true, Some(5), as_is);
        add("a", true, Some(6), as_is);
        // Under way before the window: what it had lost is not new.
        add("b", true, Some(9), as_is);
        add("b", true, Some(10), |seen| seen.drift_out = DRIFT_SYSTEM);
        let report = provider.finish();
        let found: Vec<_> = report
            .new_drops
            .iter()
            .map(|each| (each.cause.as_str(), each.requests, each.blocks))
            .collect();
        assert_eq!(
            found,
            [
                ("client", 1, 1),
                ("first_seen", 1, 21),
                ("promotion", 1, 2),
                ("proxy", 1, 1),
                ("unexplained", 1, 1)
            ]
        );
        assert_eq!(report.new_drops[0].reason, "prefix");
        assert_eq!(report.thinking_lost, 26);
    }
}
