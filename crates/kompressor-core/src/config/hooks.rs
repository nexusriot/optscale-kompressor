//! `[hooks]`: the agents that call Kompressor from their own hook events.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Hook mode: `kompressor hook <agent>`, called by the agent itself with one
/// JSON event per tool call. See docs/design/CURSOR.md.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    pub cursor: CursorHooksConfig,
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
