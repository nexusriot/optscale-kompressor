//! The hook-mode rows: what agent tools returned, and the Cursor dashboard's data.

/// One agent tool's hook-mode results: [`crate::StatsReader::by_tool`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolRow {
    pub tool: String,
    /// Results the hooks saw.
    pub results: i64,
    /// Of those, the ones compressed for real (not shadow).
    pub compressed_results: i64,
    pub chars_in: i64,
    pub tokens_in: i64,
    /// Estimated tokens removed from what the model received.
    pub tokens_removed: i64,
    /// Estimated tokens shadow mode says would have been removed.
    pub shadow_would_remove: i64,
    /// MCP results Cursor had already written to a file: unreachable to a
    /// hook, and the list of servers worth fronting.
    pub spilled: i64,
    pub conversations: i64,
    /// Results over Cursor's spill threshold that reached the model inline,
    /// compressed, instead of as a file it would have had to open (or, for
    /// shadow rows, would have). No tokens are claimed for these: without
    /// compression the model would not have received them inline at all, so
    /// what they save is the follow-up reads, which a hook cannot see.
    #[serde(default)]
    pub kept_inline: i64,
}

/// Cursor's spill threshold, in characters as `chars_in` counts them: a tool
/// result over 40,000 bytes is written to a file instead of being inlined.
pub const SPILL_CHARS: i64 = 40_000;

/// The Cursor dashboard's data: [`crate::StatsReader::cursor`].
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct CursorReport {
    pub tools: Vec<ToolRow>,
    /// Usage per conversation, from the desktop's `stop` events. Empty for
    /// CLI sessions, which do not fire `stop` under `--print`.
    pub conversations: Vec<CursorConversation>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CursorConversation {
    pub conversation: String,
    pub turns: i64,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub last_ms: i64,
}
