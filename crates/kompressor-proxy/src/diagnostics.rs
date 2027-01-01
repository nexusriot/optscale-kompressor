//! What Anthropic says about a request's cached prefix and its thinking
//! blocks, read out of the answer.
//!
//! Two fields of a Messages response, both there only when the client asked:
//!
//! - `diagnostics` names the first place the request differed from the one the
//!   client pointed it at with `diagnostics.previous_message_id`. It compares
//!   requests as they went upstream, so it covers this proxy's own rewrites.
//! - `input_transformations` lists thinking blocks the provider dropped, or let
//!   through although what came before them had changed.
//!
//! Read only. Nothing is added to a request and nothing is taken out of an
//! answer, and a field in a shape this does not know is left unread: the
//! client's bytes never depend on it.

use std::collections::BTreeMap;

use kompressor_stats::context::PrefixObservation;
use serde_json::Value;

/// What the request asked about, from the client's own body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Asked {
    /// It named an earlier message to be compared with. Without one a null
    /// answer means only that nothing was compared.
    comparison: bool,
    /// What it wants done with a thinking block that fails the prefix check.
    mismatch_policy: Option<&'static str>,
}

impl Asked {
    pub(crate) fn of(body: &Value) -> Asked {
        let policy = body.get("thinking").filter(|value| value.is_object());
        Asked {
            comparison: body
                .pointer("/diagnostics/previous_message_id")
                .is_some_and(Value::is_string),
            // A closed set: what a client puts here is its own text otherwise.
            mismatch_policy: policy.map(|thinking| {
                match thinking.pointer("/block_binding/prefix_mismatch_behavior") {
                    None | Some(Value::Null) => "unset",
                    Some(Value::String(text)) if text == "error" => "error",
                    Some(Value::String(text)) if text == "drop_block" => "drop_block",
                    Some(_) => "other",
                }
            }),
        }
    }

    pub(crate) fn note(&self, seen: &mut PrefixObservation) {
        seen.provider_asked = self.comparison;
        seen.mismatch_policy = self.mismatch_policy.map(str::to_string);
    }
}

/// What one answer said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    diff: Option<&'static str>,
    missed: Option<u32>,
    dropped: Option<u32>,
    reasons: BTreeMap<String, u32>,
    mismatched: Option<u32>,
}

impl Answer {
    /// Read the message of a buffered response, or the one a `message_start`
    /// carries.
    pub(crate) fn of(message: &Value) -> Answer {
        let mut answer = Answer::default();
        if let Some(diagnostics) = message.get("diagnostics") {
            answer.read_diff(diagnostics);
        }
        answer.read_transformations(message);
        answer
    }

    /// Take what one streamed event adds. The final `message_delta` replaces
    /// the list of transformations after a fallback in mid-stream.
    pub(crate) fn event(&mut self, event: &Value) {
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(message) = event.get("message") {
                    *self = Answer::of(message);
                }
            }
            Some("message_delta") => {
                self.read_transformations(event);
                if let Some(delta) = event.get("delta") {
                    self.read_transformations(delta);
                }
            }
            _ => {}
        }
    }

    fn read_diff(&mut self, diagnostics: &Value) {
        if diagnostics.is_null() {
            self.diff = Some("match");
            return;
        }
        let Some(reason) = diagnostics.get("cache_miss_reason") else {
            return;
        };
        if reason.is_null() {
            self.diff = Some("pending");
            return;
        }
        self.diff = match reason.get("type").and_then(Value::as_str) {
            Some("model_changed") => Some("model_changed"),
            Some("system_changed") => Some("system_changed"),
            Some("tools_changed") => Some("tools_changed"),
            Some("messages_changed") => Some("messages_changed"),
            Some("previous_message_not_found") => Some("not_found"),
            Some("unavailable") => Some("unavailable"),
            // A reason added since: not one this can report on.
            _ => None,
        };
        if self.diff.is_some() {
            self.missed = reason
                .get("cache_missed_input_tokens")
                .and_then(Value::as_u64)
                .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX));
        }
    }

    fn read_transformations(&mut self, holder: &Value) {
        let Some(entries) = holder
            .get("input_transformations")
            .and_then(Value::as_array)
        else {
            return;
        };
        let count = |kind: &str| {
            let found = entries
                .iter()
                .filter(|entry| entry.get("type").and_then(Value::as_str) == Some(kind))
                .count();
            u32::try_from(found).unwrap_or(u32::MAX)
        };
        self.reasons.clear();
        for entry in entries {
            if entry.get("type").and_then(Value::as_str) == Some("thinking_dropped") {
                // A closed set, so that nothing but a known word is stored.
                let reason = match entry.get("reason").and_then(Value::as_str) {
                    Some("prefix_binding_mismatch") => "prefix",
                    Some("model_binding_mismatch") => "model",
                    Some("organization_binding_mismatch") => "organization",
                    _ => "other",
                };
                *self.reasons.entry(reason.to_string()).or_default() += 1;
            }
        }
        self.dropped = Some(count("thinking_dropped"));
        self.mismatched = Some(count("thinking_mismatch_allowed"));
    }

    /// Put the answer on the request's row. A null `diagnostics` is a match
    /// only where the request named a message to compare with.
    pub(crate) fn file(&self, seen: &mut PrefixObservation) {
        if self.diff != Some("match") || seen.provider_asked {
            seen.provider_diff = self.diff.map(str::to_string);
            seen.provider_missed = self.missed;
        }
        seen.thinking_dropped = self.dropped;
        seen.thinking_drop_reasons.clone_from(&self.reasons);
        seen.thinking_mismatched = self.mismatched;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn filed(answer: &Answer, asked: bool) -> PrefixObservation {
        let mut seen = PrefixObservation {
            provider_asked: asked,
            ..PrefixObservation::default()
        };
        answer.file(&mut seen);
        seen
    }

    /// Every shape the provider documents, read the same from a buffered body
    /// and from the event that opens a stream.
    #[test]
    fn every_documented_answer_is_filed_streamed_or_not() {
        let changed = |kind: &str| json!({"cache_miss_reason": {"type": kind, "cache_missed_input_tokens": 41_850}});
        let bare = |kind: &str| json!({"cache_miss_reason": {"type": kind}});
        let cases = [
            (json!(null), Some("match"), None),
            (
                changed("model_changed"),
                Some("model_changed"),
                Some(41_850),
            ),
            (
                changed("system_changed"),
                Some("system_changed"),
                Some(41_850),
            ),
            (
                changed("tools_changed"),
                Some("tools_changed"),
                Some(41_850),
            ),
            (
                changed("messages_changed"),
                Some("messages_changed"),
                Some(41_850),
            ),
            (json!({"cache_miss_reason": null}), Some("pending"), None),
            (bare("previous_message_not_found"), Some("not_found"), None),
            (bare("unavailable"), Some("unavailable"), None),
            // Shapes nobody documents say nothing.
            (bare("a_reason_added_since"), None, None),
            (json!({"cache_miss_reason": 7}), None, None),
            (json!("text"), None, None),
            (json!([1]), None, None),
        ];
        for (diagnostics, diff, missed) in cases {
            let message = json!({"id": "msg_1", "diagnostics": diagnostics});
            let buffered = Answer::of(&message);
            let mut streamed = Answer::default();
            streamed.event(&json!({"type": "message_start", "message": message}));
            streamed.event(&json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}));
            assert_eq!(buffered, streamed, "{diagnostics}");
            let seen = filed(&buffered, true);
            assert_eq!(seen.provider_diff.as_deref(), diff, "{diagnostics}");
            assert_eq!(seen.provider_missed, missed, "{diagnostics}");
        }
    }

    /// The provider also answers null when it was given nothing to compare.
    #[test]
    fn a_null_answer_to_a_request_that_named_no_message_is_not_a_match() {
        let answer = Answer::of(&json!({"diagnostics": null}));
        assert_eq!(filed(&answer, false).provider_diff, None);
        assert_eq!(filed(&answer, true).provider_diff.as_deref(), Some("match"));
        assert_eq!(filed(&Answer::of(&json!({})), true).provider_diff, None);
    }

    #[test]
    fn dropped_and_admitted_thinking_blocks_are_counted_apart() {
        let entry = |kind: &str| json!({"type": kind, "path": "messages.1.content.0", "reason": "prefix_binding_mismatch"});
        let message = json!({"input_transformations": [
            entry("thinking_dropped"), entry("thinking_dropped"),
            entry("thinking_mismatch_allowed"), entry("something_new"), 4
        ]});
        let mut answer = Answer::default();
        answer.event(&json!({"type": "message_start", "message": message}));
        let seen = filed(&answer, false);
        assert_eq!(
            (seen.thinking_dropped, seen.thinking_mismatched),
            (Some(2), Some(1))
        );
        // The list that closes a stream is the one that counts.
        answer.event(&json!({"type": "message_delta", "input_transformations": []}));
        let seen = filed(&answer, false);
        assert_eq!(
            (seen.thinking_dropped, seen.thinking_mismatched),
            (Some(0), Some(0))
        );
        // An empty list is a report of none; no list is no report.
        assert_eq!(filed(&Answer::of(&json!({})), false).thinking_dropped, None);
    }

    #[test]
    fn what_the_request_asked_is_a_closed_set() {
        let policy = |thinking: Value| Asked::of(&json!({"thinking": thinking})).mismatch_policy;
        let behaving = |value: Value| json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": value}});
        assert_eq!(policy(behaving(json!("error"))), Some("error"));
        assert_eq!(policy(behaving(json!("drop_block"))), Some("drop_block"));
        assert_eq!(policy(behaving(json!(null))), Some("unset"));
        assert_eq!(policy(behaving(json!("private words"))), Some("other"));
        assert_eq!(policy(json!({"type": "adaptive"})), Some("unset"));
        assert_eq!(Asked::of(&json!({})), Asked::default());
        let named =
            |id: Value| Asked::of(&json!({"diagnostics": {"previous_message_id": id}})).comparison;
        assert!(named(json!("msg_1")));
        assert!(!named(json!(null)));
    }
}
