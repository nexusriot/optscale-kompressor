//! Read-only queries over `stats.db`, and the token economy they report.
//!
//! # Gross, net, and why the difference is the whole point
//!
//! Compression credits `tokens_in - tokens_out` on every request. Summed over a
//! window that is `saved_gross`, and it is the number everyone wants to quote.
//!
//! In [`Mode::Recoverable`](kompressor_engine::types::Mode::Recoverable) it is
//! not the number. Every elision is stashed behind a handle, and every handle
//! the model asks for re-injects its fragment into a later prompt, which the
//! provider bills again. So the honest figure is
//!
//! ```text
//! saved_net = saved_gross - Σ returned_tokens over retrievals that found something
//! ```
//!
//! Only found retrievals are a debit: a miss returns a short "no such fragment"
//! and costs nothing worth counting, and charging for it would make an
//! over-aggressive TTL look like an expense instead of a bug.
//!
//! **Net can go negative, and the reader reports it negative.** A retrieved
//! fragment re-enters the prompt, is compressed again on the next turn, and can
//! be retrieved again — around the proxy's agent loop, one request retrieving
//! ~28 KB over ten rounds re-injected roughly 67K tokens against about 7K
//! saved. A UI that shows only gross cannot show that happening, so callers
//! must display net. Gross without net is not a summary of this system, it is
//! an advertisement for it.
//!
//! # The limitation net does not fix
//!
//! A windowed sum of gross **over-counts in agent loops**. Every turn re-sends
//! the whole growing history, the engine compresses all of it again, and the
//! same bytes are credited on every request in the window. This is per-call
//! gross, not unique bytes, and nothing in this schema can deduplicate it: that
//! needs conversation identity, which the surfaces do not carry. The size of
//! the error is known, not theoretical — a measured A/B on this workload put
//! the honest per-turn saving at roughly a tenth of what the equivalent
//! windowed histogram reported.
//!
//! Two smaller biases in the same direction, recorded so nobody rediscovers
//! them as bugs: a compression event exists even when the provider bills that
//! prefix as a cache read at a fraction of the price, so tokens saved are not
//! dollars saved; and the framing tokens a retrieval tool call costs are not
//! measured at all. Where the proxy saw provider usage,
//! [`ProxyRow::prompt_tokens`] is what was actually billed and is the number to
//! check an estimate against.

mod buckets;
mod cursor;
mod proxy_rows;
mod retrievals;
mod sessions;
mod summary;
mod upkeep;

use rusqlite::Connection;
use std::path::Path;

use crate::error::StatsError;
use crate::schema;

pub use buckets::{Bucket, BucketRow, DailyRollup};
pub use cursor::{CursorConversation, CursorReport, SPILL_CHARS, ToolRow};
pub use proxy_rows::{ProviderCoverage, ProxyRow, RequestEconomy};
pub use retrievals::{RefAsk, RefCount, RefHistory, RetrievalSummary, TOP_REFS_LIMIT};
pub use sessions::SessionOutcome;
pub use summary::{ModeTotals, Summary, SurfaceTotals, TypeCoverage};

const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

/// Read-only access to `stats.db`.
pub struct StatsReader {
    pub(crate) conn: Connection,
    /// Whether `retrieval_events` has the `withheld` column, which schema v10
    /// adds.
    ///
    /// Probed because the reader opens read-only and therefore never migrates:
    /// the writer upgrades the database when the server starts, so a `stats`
    /// command run against a database no current writer has opened yet sees
    /// the old shape. Selecting the column unconditionally turned that into a
    /// hard `no such column` failure for every retrieval query — measured on a
    /// v9 database, which is what every installation has before it restarts.
    ///
    /// A database without the column recorded no refusals, so reporting zero
    /// is not a degraded answer, it is the right one.
    has_withheld: bool,
}

impl StatsReader {
    /// Open `path` read-only. The file must already exist — the reader does not
    /// create or migrate anything, so a typo in a path reads as an error rather
    /// than as an empty report.
    pub fn open(path: impl AsRef<Path>) -> Result<StatsReader, StatsError> {
        let conn = schema::open_read_only(path.as_ref())?;
        let has_withheld = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('retrieval_events') WHERE name = 'withheld'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        Ok(StatsReader { conn, has_withheld })
    }

    /// Hook-mode rows since `from_ms`: how many, and the estimated tokens the
    /// non-shadow ones removed. For the line `wrap cursor-agent` prints.
    pub fn hook_session(&self, from_ms: i64) -> Result<(u64, i64), StatsError> {
        if !self.has_column("optimization_events", "tool")? {
            return Ok((0, 0));
        }
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN mode <> 'off'
                 THEN tokens_in - tokens_out ELSE 0 END), 0)
             FROM optimization_events WHERE surface = 'hook' AND time_ms >= ?1",
            [from_ms],
            |row| Ok((row.get::<_, i64>(0)?.max(0) as u64, row.get(1)?)),
        )?)
    }

    /// Hook-mode results per agent tool in a window: what was seen, what was
    /// removed, and what shadow mode says would have been: gross removal at
    /// entry, never a bill (docs/design/CURSOR.md, "What gets reported").
    pub fn by_tool(&self, from_ms: i64, to_ms: i64) -> Result<Vec<ToolRow>, StatsError> {
        if !self.has_column("optimization_events", "tool")? {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare(
            "SELECT COALESCE(tool, '(unknown)'),
                    COUNT(*),
                    SUM(CASE WHEN mode <> 'off' THEN 1 ELSE 0 END),
                    COALESCE(SUM(chars_in), 0),
                    COALESCE(SUM(tokens_in), 0),
                    COALESCE(SUM(CASE WHEN mode <> 'off' THEN tokens_in - tokens_out ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN mode = 'off' THEN tokens_in - tokens_out ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN json_extract(skipped_by_reason, '$.spilled') > 0
                                 THEN 1 ELSE 0 END), 0),
                    COUNT(DISTINCT conversation),
                    COALESCE(SUM(CASE WHEN COALESCE(tool, '') NOT IN ('Read', 'Grep', 'Fetch')
                                       AND chars_in > ?3 AND chars_out <= ?3
                                       AND messages_compressed > 0
                                 THEN 1 ELSE 0 END), 0)
             FROM optimization_events
             WHERE surface = 'hook' AND time_ms >= ?1 AND time_ms < ?2
             GROUP BY 1 ORDER BY 5 DESC",
        )?;
        let rows = statement
            .query_map([from_ms, to_ms, SPILL_CHARS], |row| {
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
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// The Cursor dashboard: hook-mode results by tool, and the usage the
    /// desktop's `stop` event reported, per conversation.
    pub fn cursor(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<CursorReport, StatsError> {
        let tools = self.by_tool(from_ms, to_ms)?;
        let mut statement = self.conn.prepare(
            "SELECT COALESCE(conversation, '(unknown)'), COUNT(*), MIN(model),
                    COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(completion_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0),
                    MAX(time_ms)
             FROM proxy_requests
             WHERE api_family = 'cursor' AND tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
             GROUP BY 1 ORDER BY 8 DESC LIMIT 200",
        )?;
        let conversations = statement
            .query_map(rusqlite::params![tenant, from_ms, to_ms], |row| {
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
            })?
            .collect::<Result<_, _>>()?;
        Ok(CursorReport {
            tools,
            conversations,
        })
    }

    /// Whether `table` has `column`: the reader never migrates, so a file no
    /// current writer has opened yet has the older shape.
    fn has_column(&self, table: &str, column: &str) -> Result<bool, StatsError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            [table, column],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// `withheld = 0` where the column exists, and the constant true where it
    /// does not — so a query reads "the asks that reached the store" on either
    /// shape. See [`StatsReader::has_withheld`].
    pub(crate) fn served(&self) -> &'static str {
        if self.has_withheld {
            "withheld = 0"
        } else {
            "1"
        }
    }
}

/// A text column read in place, without copying it out of the row.
pub(crate) fn text<'r>(
    row: &'r rusqlite::Row<'_>,
    at: usize,
) -> Result<Option<&'r str>, StatsError> {
    Ok(row
        .get_ref(at)?
        .as_str_or_null()
        .map_err(rusqlite::Error::from)?)
}

/// `numerator / denominator`, or zero when there is nothing to divide.
pub(crate) fn ratio(numerator: i64, denominator: i64) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}
