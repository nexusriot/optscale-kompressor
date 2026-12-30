//! Which tools a client's requests carry, and how large each is, under
//! `proxy.record_tool_sizes`.
//!
//! A tool list is the same on every turn of a conversation and on most
//! conversations of a client, so each distinct one is recorded once. Names and
//! sizes only: never a description or a schema.

use std::collections::HashSet;
use std::sync::Mutex;

use kompressor_stats::context::ToolSize;
use serde_json::Value;

use crate::drift::{is_deferred, message_hash, size_of, tool_name};

/// Distinct lists remembered. Past it the memory starts over, which costs a
/// repeated record and nothing else.
const REMEMBER: usize = 4_096;

/// The most tools recorded from one list.
const MOST_TOOLS: usize = 512;

/// The tool lists already recorded.
#[derive(Default)]
pub(crate) struct ToolLists(Mutex<HashSet<(String, u64)>>);

impl ToolLists {
    /// The rendered tools of `body`, when `tenant` has not sent this list
    /// before. Empty otherwise.
    pub(crate) fn news(&self, tenant: &str, body: &Value) -> Vec<ToolSize> {
        let sizes: Vec<ToolSize> = body
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|tool| !is_deferred(tool))
            .take(MOST_TOOLS)
            .map(|tool| ToolSize {
                name: tool_name(tool).to_string(),
                bytes: u32::try_from(size_of(tool)).unwrap_or(u32::MAX),
            })
            .collect();
        if sizes.is_empty() {
            return sizes;
        }
        let key = serde_json::to_value(&sizes).map_or(0, |list| message_hash(&list));
        let Ok(mut seen) = self.0.lock() else {
            return Vec::new();
        };
        if seen.len() >= REMEMBER {
            seen.clear();
        }
        if seen.insert((tenant.to_string(), key)) {
            sizes
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_list_is_recorded_once_for_each_tenant_and_each_change() {
        let lists = ToolLists::default();
        let one = json!({"tools": [
            {"name": "Read", "description": "secret words", "input_schema": {}},
            {"name": "Later", "defer_loading": true, "input_schema": {}}
        ]});
        let first = lists.news("a", &one);
        assert_eq!(first.len(), 1, "a deferred tool is not rendered");
        assert_eq!(first[0].name, "Read");
        assert_eq!(u64::from(first[0].bytes), size_of(&one["tools"][0]));
        assert!(!serde_json::to_string(&first).unwrap().contains("secret"));
        assert!(lists.news("a", &one).is_empty());
        assert_eq!(lists.news("b", &one).len(), 1);
        let mut grown = one.clone();
        grown["tools"][0]["description"] = json!("longer secret words");
        assert_eq!(lists.news("a", &grown).len(), 1);
        assert!(lists.news("a", &json!({})).is_empty());
    }
}
