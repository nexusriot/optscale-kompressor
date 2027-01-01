//! `KOMPRESSOR__PROXY__*` for what the proxy remembers between requests, and
//! what it does with it.

use super::super::Config;
use super::super::policy::{GuardMode, SiblingGate};
use super::{parse_bool_setting, set_duration};

impl Config {
    /// Apply `value` when `field` is one of these settings, and say whether it
    /// was. A value that does not parse leaves the setting as it stood.
    pub(super) fn apply_memory_field(&mut self, field: &str, value: &str) -> bool {
        let proxy = &mut self.proxy;
        match field {
            "state_path" => proxy.state_path = value.to_string(),
            "state_save_interval" => set_duration(&mut proxy.state_save_interval, field, value),
            // Reachable from the environment because it is the rollback.
            "state_load" => {
                proxy.state_load = parse_bool_setting("proxy.state_load", value, proxy.state_load);
            }
            "guard_thinking_prefix" => {
                proxy.guard_thinking_prefix =
                    GuardMode::parse(value).unwrap_or(proxy.guard_thinking_prefix);
            }
            "message_memo" => {
                proxy.message_memo =
                    parse_bool_setting("proxy.message_memo", value, proxy.message_memo);
            }
            "message_memo_bytes" => {
                if let Ok(bytes) = value.parse() {
                    proxy.message_memo_bytes = bytes;
                }
            }
            "sibling_gate" => {
                proxy.sibling_gate = SiblingGate::parse(value).unwrap_or(proxy.sibling_gate);
            }
            "sibling_gate_max_wait" => {
                set_duration(&mut proxy.sibling_gate_max_wait, field, value);
            }
            "record_tool_sizes" => {
                proxy.record_tool_sizes =
                    parse_bool_setting("proxy.record_tool_sizes", value, proxy.record_tool_sizes);
            }
            _ => return false,
        }
        true
    }
}
