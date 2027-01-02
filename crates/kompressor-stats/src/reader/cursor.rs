//! The hook-mode rows: what agent tools returned, and the Cursor dashboard's data.
//!
//! They are in two places. Hooks that write to this very database leave them
//! among the events, as `surface = 'hook'`; hooks of other accounts send
//! theirs, and those are in the `agent_*` tables ([`crate::agents`]). Every
//! query here reads both.

use rusqlite::named_params;

use super::StatsReader;
use crate::agents::OF_A_HOOK;
use crate::error::StatsError;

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
    /// What the model asked back of what was removed.
    #[serde(default)]
    pub fetched: Fetched,
    /// The accounts that send their statistics here, whether or not one sent
    /// anything in this window.
    #[serde(default)]
    pub sources: Vec<CursorSource>,
}

/// The debit side of hook mode. Fetches made by running `kompressor retrieve`
/// in a shell are recorded nowhere and are missing here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Fetched {
    pub asks: i64,
    pub found: i64,
    /// Estimated tokens put back into conversations.
    pub tokens: i64,
}

/// One database whose hook statistics are sent here.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CursorSource {
    pub source: String,
    pub label: String,
    pub build: String,
    pub first_ms: i64,
    /// When something last arrived.
    pub last_ms: i64,
    /// Results in the window.
    pub results: i64,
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

/// The forwarded rows of one table a query means: this tenant's, in the
/// window, from the one source asked for or from all.
const SENT: &str = "tenant = :tenant AND time_ms >= :from AND time_ms < :to
                AND (:source IS NULL OR source = :source)";
/// This database's own rows, which belong to no source.
const OWN: &str = "tenant = :tenant AND time_ms >= :from AND time_ms < :to AND :source IS NULL";

impl StatsReader {
    /// Whether this database has ever been given a hook's rows, its own or
    /// sent: whether there is anything for a Cursor page to show.
    pub fn has_hook_rows(&self) -> Result<bool, StatsError> {
        if !self.has_forwarded()? {
            return Ok(false);
        }
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM agent_sources)
                 OR EXISTS (SELECT 1 FROM optimization_events WHERE surface = 'hook')",
            [],
            |row| row.get(0),
        )?)
    }

    fn has_forwarded(&self) -> Result<bool, StatsError> {
        crate::schema::has_table(&self.conn, "agent_sources")
    }

    /// Hook-mode results per agent tool in a window: what was seen, what was
    /// removed, and what shadow mode says would have been: gross removal at
    /// entry, never a bill (docs/design/CURSOR.md, "What gets reported").
    pub fn by_tool(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        source: Option<&str>,
    ) -> Result<Vec<ToolRow>, StatsError> {
        if !self.has_column("optimization_events", "tool")? {
            return Ok(Vec::new());
        }
        let sent = if self.has_forwarded()? {
            format!(
                "UNION ALL
                 SELECT tool, mode, chars_in, chars_out, tokens_in, tokens_out,
                        compressed, spilled, conversation
                   FROM agent_results WHERE {SENT}"
            )
        } else {
            String::new()
        };
        let mut statement = self.conn.prepare(&format!(
            "WITH hook AS (
                 SELECT COALESCE(tool, '(unknown)') AS tool, mode, chars_in, chars_out,
                        tokens_in, tokens_out, messages_compressed > 0 AS compressed,
                        COALESCE(json_extract(skipped_by_reason, '$.spilled'), 0) > 0 AS spilled,
                        conversation
                   FROM optimization_events WHERE surface = 'hook' AND {OWN}
                 {sent})
             SELECT tool,
                    COUNT(*),
                    SUM(CASE WHEN mode <> 'off' THEN 1 ELSE 0 END),
                    COALESCE(SUM(chars_in), 0),
                    COALESCE(SUM(tokens_in), 0),
                    COALESCE(SUM(CASE WHEN mode <> 'off' THEN tokens_in - tokens_out ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN mode = 'off' THEN tokens_in - tokens_out ELSE 0 END), 0),
                    COALESCE(SUM(spilled), 0),
                    COUNT(DISTINCT conversation),
                    COALESCE(SUM(CASE WHEN tool NOT IN ('Read', 'Grep', 'Fetch')
                                       AND chars_in > :spill AND chars_out <= :spill
                                       AND compressed
                                 THEN 1 ELSE 0 END), 0)
             FROM hook GROUP BY 1 ORDER BY 5 DESC, 1"
        ))?;
        let rows = statement
            .query_map(
                named_params! {
                    ":tenant": tenant, ":from": from_ms, ":to": to_ms,
                    ":source": source, ":spill": SPILL_CHARS,
                },
                |row| {
                    Ok(ToolRow {
                        tool: row.get(0)?,
                        results: row.get(1)?,
                        compressed_results: row.get(2)?,
                        chars_in: row.get(3)?,
                        tokens_in: row.get(4)?,
                        tokens_removed: row.get(5)?,
                        shadow_would_remove: row.get(6)?,
                        spilled: row.get(7)?,
                        conversations: row.get(8)?,
                        kept_inline: row.get(9)?,
                    })
                },
            )?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// The Cursor dashboard: hook-mode results by tool, the usage the
    /// desktop's `stop` event reported per conversation, what was fetched
    /// back, and who sends statistics here. `source` narrows all but the last
    /// to one sender.
    pub fn cursor(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        source: Option<&str>,
    ) -> Result<CursorReport, StatsError> {
        let forwarded = self.has_forwarded()?;
        Ok(CursorReport {
            tools: self.by_tool(tenant, from_ms, to_ms, source)?,
            conversations: self.cursor_usage(tenant, from_ms, to_ms, source, forwarded)?,
            fetched: self.cursor_fetched(tenant, from_ms, to_ms, source, forwarded)?,
            sources: if forwarded {
                self.cursor_sources(tenant, from_ms, to_ms)?
            } else {
                Vec::new()
            },
        })
    }

    fn cursor_usage(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        source: Option<&str>,
        forwarded: bool,
    ) -> Result<Vec<CursorConversation>, StatsError> {
        let sent = if forwarded {
            format!(
                "UNION ALL
                 SELECT conversation, model, input_tokens, output_tokens, cache_read_tokens,
                        cache_write_tokens, time_ms
                   FROM agent_turns WHERE {SENT}"
            )
        } else {
            String::new()
        };
        let mut statement = self.conn.prepare(&format!(
            "WITH turn AS (
                 SELECT conversation, model, prompt_tokens AS input, completion_tokens AS output,
                        cache_read_tokens AS cache_read, cache_write_tokens AS cache_write, time_ms
                   FROM proxy_requests WHERE api_family = 'cursor' AND {OWN}
                 {sent})
             SELECT COALESCE(conversation, '(unknown)'), COUNT(*), MIN(model),
                    COALESCE(SUM(input), 0), COALESCE(SUM(output), 0),
                    COALESCE(SUM(cache_read), 0), COALESCE(SUM(cache_write), 0), MAX(time_ms)
             FROM turn GROUP BY 1 ORDER BY 8 DESC LIMIT 200"
        ))?;
        let rows = statement
            .query_map(
                named_params! {
                    ":tenant": tenant, ":from": from_ms, ":to": to_ms, ":source": source,
                },
                |row| {
                    Ok(CursorConversation {
                        conversation: row.get(0)?,
                        turns: row.get(1)?,
                        model: row.get(2)?,
                        input_tokens: row.get(3)?,
                        output_tokens: row.get(4)?,
                        cache_read_tokens: row.get(5)?,
                        cache_write_tokens: row.get(6)?,
                        last_ms: row.get(7)?,
                    })
                },
            )?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    fn cursor_fetched(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        source: Option<&str>,
        forwarded: bool,
    ) -> Result<Fetched, StatsError> {
        // The tables behind either half are newer than the oldest file this
        // reader opens; without them there was nothing to count.
        if !forwarded {
            return Ok(Fetched::default());
        }
        Ok(self.conn.query_row(
            &format!(
                "WITH fetch AS (
                     SELECT found, returned_tokens FROM retrieval_events r
                      WHERE {OWN} AND {OF_A_HOOK}
                     UNION ALL
                     SELECT found, returned_tokens FROM agent_retrievals WHERE {SENT})
                 SELECT COUNT(*), COALESCE(SUM(found), 0),
                        COALESCE(SUM(CASE WHEN found THEN returned_tokens ELSE 0 END), 0)
                   FROM fetch"
            ),
            named_params! {
                ":tenant": tenant, ":from": from_ms, ":to": to_ms, ":source": source,
            },
            |row| {
                Ok(Fetched {
                    asks: row.get(0)?,
                    found: row.get(1)?,
                    tokens: row.get(2)?,
                })
            },
        )?)
    }

    fn cursor_sources(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<CursorSource>, StatsError> {
        let mut statement = self.conn.prepare(
            "SELECT source, label, build, first_ms, last_ms,
                    (SELECT COUNT(*) FROM agent_results r
                      WHERE r.tenant = s.tenant AND r.source = s.source
                        AND r.time_ms >= ?2 AND r.time_ms < ?3)
               FROM agent_sources s WHERE tenant = ?1 AND agent = 'cursor'
              ORDER BY last_ms DESC, source",
        )?;
        let rows = statement
            .query_map(rusqlite::params![tenant, from_ms, to_ms], |row| {
                Ok(CursorSource {
                    source: row.get(0)?,
                    label: row.get(1)?,
                    build: row.get(2)?,
                    first_ms: row.get(3)?,
                    last_ms: row.get(4)?,
                    results: row.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }
}
