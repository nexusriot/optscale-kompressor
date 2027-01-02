//! `KOMPRESSOR__HOOKS__*`, and `KOMPRESSOR__STATS__INGEST__*` for the other end
//! of `hooks.forward`.

use super::super::Config;
use super::super::hooks::ForwardToolNames;
use super::{parse_bool_setting, parse_duration};

impl Config {
    pub(super) fn apply_ingest_field(&mut self, field: &str, value: &str) {
        match field {
            "ingest__enabled" => {
                self.stats.ingest.enabled =
                    parse_bool_setting("stats.ingest.enabled", value, self.stats.ingest.enabled)
            }
            "ingest__max_rows_per_day" => match value.parse() {
                Ok(rows) => self.stats.ingest.max_rows_per_day = rows,
                Err(_) => self.refused_env.push(format!(
                    "stats.ingest.max_rows_per_day cannot be {value:?}: not a number"
                )),
            },
            _ => {}
        }
    }

    fn apply_forward_field(&mut self, field: &str, value: &str) {
        let forward = &mut self.hooks.forward;
        match field {
            "url" => forward.url = value.to_string(),
            "key" => forward.key = value.to_string(),
            "label" => forward.label = value.to_string(),
            "interval" => match parse_duration(value) {
                Some(d) => forward.interval = d,
                None => self.refused_env.push(format!(
                    "hooks.forward.interval cannot be {value:?}: not a duration"
                )),
            },
            // Refused, not ignored: ignoring `kinds` would send the names.
            "tool_names" => match value {
                "full" => forward.tool_names = ForwardToolNames::Full,
                "kind" => forward.tool_names = ForwardToolNames::Kind,
                _ => self.refused_env.push(format!(
                    "hooks.forward.tool_names cannot be {value:?}: full or kind"
                )),
            },
            _ => {}
        }
    }

    /// `KOMPRESSOR__HOOKS__CURSOR__*`.
    pub(super) fn apply_hooks_field(&mut self, field: &str, value: &str) {
        if let Some(field) = field.strip_prefix("forward__") {
            return self.apply_forward_field(field, value);
        }
        let Some(field) = field.strip_prefix("cursor__") else {
            return;
        };
        let cursor = &mut self.hooks.cursor;
        let list = |value: &str| -> Vec<String> {
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(String::from)
                .collect()
        };
        match field {
            "enabled" => {
                cursor.enabled = parse_bool_setting("hooks.cursor.enabled", value, cursor.enabled)
            }
            "shadow" => {
                cursor.shadow = parse_bool_setting("hooks.cursor.shadow", value, cursor.shadow)
            }
            "deadline" => {
                if let Some(d) = parse_duration(value) {
                    cursor.deadline = d;
                }
            }
            "mcp__enabled" => {
                cursor.mcp.enabled =
                    parse_bool_setting("hooks.cursor.mcp.enabled", value, cursor.mcp.enabled)
            }
            "mcp__skip_tools" => cursor.mcp.skip_tools = list(value),
            "shell__enabled" => {
                cursor.shell.enabled =
                    parse_bool_setting("hooks.cursor.shell.enabled", value, cursor.shell.enabled)
            }
            "shell__only_when_approved" => {
                cursor.shell.only_when_approved = parse_bool_setting(
                    "hooks.cursor.shell.only_when_approved",
                    value,
                    cursor.shell.only_when_approved,
                )
            }
            "shell__skip" => cursor.shell.skip = list(value),
            "shell__max_capture_bytes" => {
                if let Ok(bytes) = value.parse() {
                    cursor.shell.max_capture_bytes = bytes;
                }
            }
            _ => {}
        }
    }
}
