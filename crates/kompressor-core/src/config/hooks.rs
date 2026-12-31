//! `[hooks]`: the agents that call Kompressor from their own hook events.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Hook mode: `kompressor hook <agent>`, called by the agent itself with one
/// JSON event per tool call. See docs/design/CURSOR.md.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    pub cursor: CursorHooksConfig,
    pub forward: ForwardConfig,
}

/// `[hooks.forward]`: send what the hooks recorded to a service on this
/// machine, so its dashboard shows it (docs/DESIGN.md §14.1b).
///
/// Sent are counts, times, tool and model names. Never what a tool printed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForwardConfig {
    /// The service's statistics listener, `http://127.0.0.1:8818`. Empty is
    /// off. Only a loopback address is accepted.
    pub url: String,
    /// The API key, when the service has `auth.mode = "api_keys"`.
    pub key: String,
    /// What the service's page calls this account; empty shows a short id.
    pub label: String,
    /// How often `mcp serve` sends what is new.
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    pub tool_names: ForwardToolNames,
}

/// How much of a tool's name is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardToolNames {
    #[default]
    Full,
    /// `MCP:<name>` is sent as `MCP`.
    Kind,
}

impl Default for ForwardConfig {
    fn default() -> Self {
        ForwardConfig {
            url: String::new(),
            key: String::new(),
            label: String::new(),
            interval: Duration::from_secs(30),
            tool_names: ForwardToolNames::Full,
        }
    }
}

impl ForwardConfig {
    /// What is wrong with it, if anything.
    pub(super) fn problem(&self) -> Option<String> {
        if self.interval < Duration::from_secs(1) {
            return Some("hooks.forward.interval must be at least 1s".into());
        }
        if self.label.chars().count() > 64 || self.label.chars().any(char::is_control) {
            return Some(
                "hooks.forward.label may hold 64 characters and no control characters".into(),
            );
        }
        if self.url.is_empty() {
            return None;
        }
        // Loopback only: the request is not encrypted, and what it carries is
        // about a person's work.
        let ok = url::Url::parse(&self.url).is_ok_and(|url| {
            url.scheme() == "http"
                && super::validate::is_loopback(&url)
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none()
        });
        (!ok).then(|| {
            "hooks.forward.url must be a loopback address with nothing after the port, like \
             http://127.0.0.1:8818"
                .into()
        })
    }
}

/// `[hooks.cursor]`: what `kompressor hook cursor` does with Cursor's events.
///
/// Read by every hook process, so a change here takes effect at the next tool
/// call without touching a file Cursor owns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CursorHooksConfig {
    /// Master switch. Installed hooks answer `{}` when this is false.
    pub enabled: bool,
    /// Give up and answer `{}` after this long. Must stay below the `timeout`
    /// the installer writes into `hooks.json` (5 s), so the handler stops
    /// cleanly before Cursor kills it.
    #[serde(with = "humantime_serde")]
    pub deadline: Duration,
    /// Record what every tool returned and what the engine would have
    /// removed, without changing anything the model sees.
    pub shadow: bool,
    pub mcp: CursorMcpHooksConfig,
    pub shell: CursorShellHooksConfig,
}

impl Default for CursorHooksConfig {
    fn default() -> Self {
        CursorHooksConfig {
            enabled: true,
            deadline: Duration::from_secs(2),
            shadow: false,
            mcp: CursorMcpHooksConfig::default(),
            shell: CursorShellHooksConfig::default(),
        }
    }
}

/// `[hooks.cursor.mcp]`: MCP tool results, replaced through
/// `updated_mcp_tool_output`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CursorMcpHooksConfig {
    pub enabled: bool,
    /// Tools whose results are forwarded untouched. Matched against the name
    /// after `MCP:`; the hook is not told which server a tool belongs to.
    pub skip_tools: Vec<String>,
}

impl Default for CursorMcpHooksConfig {
    fn default() -> Self {
        CursorMcpHooksConfig {
            enabled: true,
            skip_tools: Vec::new(),
        }
    }
}

/// `[hooks.cursor.shell]`: shell output, compressed by rewriting the command
/// before it runs. Off by default until a measurement says otherwise.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CursorShellHooksConfig {
    pub enabled: bool,
    /// Rewrite only when the Cursor CLI would run the rewritten command:
    /// its `approvalMode` is `unrestricted`, or its allow-list
    /// (`~/.cursor/cli-config.json`, a workspace's `.cursor/cli.json`)
    /// approves this binary as the rewrite names it — `Shell(kompressor)`, or
    /// `Shell(<absolute path>)` when `PATH` does not find it. Without that,
    /// every rewritten command would be refused, including the ones the user
    /// approved. The desktop's approval settings cannot be read, so in the
    /// editor this has to be switched off for the rewrite to run.
    pub only_when_approved: bool,
    /// Commands never rewritten, matched on the first word (two for `git`).
    pub skip: Vec<String>,
    /// Captured output above this is printed uncompressed rather than read
    /// into memory. The engine is not streaming.
    pub max_capture_bytes: u64,
}

impl Default for CursorShellHooksConfig {
    fn default() -> Self {
        CursorShellHooksConfig {
            enabled: false,
            only_when_approved: true,
            skip: [
                "cd",
                "pwd",
                "echo",
                "export",
                "mkdir",
                "touch",
                "rm",
                "mv",
                "cp",
                "chmod",
                "which",
                "git add",
                "git commit",
                "git checkout",
                "git switch",
                "git push",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            max_capture_bytes: 64 * 1024 * 1024,
        }
    }
}
