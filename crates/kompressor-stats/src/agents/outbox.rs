//! The sending half: what a user's hooks recorded since the last time it was
//! taken, and the record of how far that was.
//!
//! The rows are read from the database the hooks already commit to, so a
//! service that is down needs no queue of its own: what it missed is on disk.
//! The record lives in the same file, so erasing the statistics erases it and
//! the next pass is a new source.

use std::path::Path;

use blake2::digest::Digest as _;
use blake2::digest::consts::U8;
use rusqlite::{Connection, OptionalExtension as _, params};

use super::{Document, MAX_ROWS, OF_A_HOOK, ResultRow, RetrievalRow, TurnRow};
use crate::error::StatsError;

/// How far each table was sent, by row id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Watermark {
    pub result: i64,
    pub turn: i64,
    pub retrieval: i64,
}

/// What `hook status` reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub source: String,
    pub sent: Watermark,
    pub last_ok_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    /// Do not try again before this.
    pub retry_after_ms: Option<i64>,
    /// Failures in a row, for the back-off.
    pub failures: u32,
}

/// Rows to send, and what the watermark becomes once they are taken.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Batch {
    pub document: Document,
    pub upto: Watermark,
    /// Rows remain behind these.
    pub more: bool,
}

/// How much of a tool's name is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolNames {
    #[default]
    Full,
    /// `MCP:<name>` becomes `MCP`.
    Kind,
}

/// The sender's hold on its own database.
pub struct Outbox {
    conn: Connection,
}

impl Outbox {
    /// Open (and migrate) the database at `path`, giving it a source id if it
    /// has none.
    pub fn open(path: &Path) -> Result<Outbox, StatsError> {
        let conn = crate::schema::open_read_write(path)?;
        // SQLite's generator is seeded from the system's: no other randomness
        // is needed in this crate.
        conn.execute(
            "INSERT OR IGNORE INTO forward_state (id, source, salt)
             VALUES (1, lower(hex(randomblob(8))), randomblob(16))",
            [],
        )?;
        Ok(Outbox { conn })
    }

    pub fn state(&self) -> Result<State, StatsError> {
        Ok(self.conn.query_row(
            "SELECT source, result_id, turn_id, retrieval_id, last_ok_ms, last_error,
                    last_error_ms, retry_after_ms, failures FROM forward_state",
            [],
            |row| {
                Ok(State {
                    source: row.get(0)?,
                    sent: Watermark {
                        result: row.get(1)?,
                        turn: row.get(2)?,
                        retrieval: row.get(3)?,
                    },
                    last_ok_ms: row.get(4)?,
                    last_error: row.get(5)?,
                    last_error_ms: row.get(6)?,
                    retry_after_ms: row.get(7)?,
                    failures: row.get(8)?,
                })
            },
        )?)
    }

    /// The next rows after the watermark, at most `limit` of each kind.
    pub fn next(&self, limit: usize, names: ToolNames) -> Result<Batch, StatsError> {
        let limit = limit.clamp(1, MAX_ROWS);
        // One snapshot, so a row committed between the queries is not stepped
        // over by a watermark taken before it.
        let tx = self.conn.unchecked_transaction()?;
        let state = self.state()?;
        let salt: Vec<u8> = tx.query_row("SELECT salt FROM forward_state", [], |r| r.get(0))?;
        let (results, result, more_results) = take(
            &tx,
            "optimization_events",
            state.sent.result,
            limit,
            |after, upto| results(&tx, after, upto, limit, &salt, names),
        )?;
        let (turns, turn, more_turns) = take(
            &tx,
            "proxy_requests",
            state.sent.turn,
            limit,
            |after, upto| turns(&tx, after, upto, limit, &salt),
        )?;
        let (retrievals, retrieval, more_retrievals) = take(
            &tx,
            "retrieval_events",
            state.sent.retrieval,
            limit,
            |after, upto| retrievals(&tx, after, upto, limit),
        )?;
        Ok(Batch {
            document: Document {
                v: super::VERSION,
                agent: "cursor".into(),
                source: state.source,
                label: String::new(),
                build: env!("CARGO_PKG_VERSION").into(),
                results,
                turns,
                retrievals,
            },
            upto: Watermark {
                result,
                turn,
                retrieval,
            },
            more: more_results || more_turns || more_retrievals,
        })
    }

    /// How many rows have not been taken yet.
    pub fn waiting(&self) -> Result<i64, StatsError> {
        let sent = self.state()?.sent;
        Ok(self.conn.query_row(
            &format!(
                "SELECT (SELECT COUNT(*) FROM optimization_events
                          WHERE surface = 'hook' AND id > ?1)
                      + (SELECT COUNT(*) FROM proxy_requests
                          WHERE api_family = 'cursor' AND id > ?2)
                      + (SELECT COUNT(*) FROM retrieval_events r
                          WHERE r.id > ?3 AND {OF_A_HOOK})"
            ),
            params![sent.result, sent.turn, sent.retrieval],
            |row| row.get(0),
        )?)
    }

    /// The receiver has everything up to `upto`.
    pub fn sent(&self, upto: Watermark, now_ms: i64) -> Result<(), StatsError> {
        self.conn.execute(
            "UPDATE forward_state SET result_id = ?1, turn_id = ?2, retrieval_id = ?3,
                    last_ok_ms = ?4, last_error = NULL, last_error_ms = NULL,
                    retry_after_ms = NULL, failures = 0",
            params![upto.result, upto.turn, upto.retrieval, now_ms],
        )?;
        Ok(())
    }

    /// A pass failed; leave the service alone until `retry_after_ms`.
    pub fn failed(&self, error: &str, now_ms: i64, retry_after_ms: i64) -> Result<(), StatsError> {
        self.conn.execute(
            "UPDATE forward_state SET last_error = ?1, last_error_ms = ?2,
                    retry_after_ms = ?3, failures = failures + 1",
            params![error, now_ms, retry_after_ms],
        )?;
        Ok(())
    }

    /// Forget the watermark: the next pass sends everything again.
    pub fn restart(&self) -> Result<(), StatsError> {
        self.conn.execute(
            "UPDATE forward_state SET result_id = 0, turn_id = 0, retrieval_id = 0,
                    retry_after_ms = NULL, failures = 0",
            [],
        )?;
        Ok(())
    }
}

/// After rows were deleted, keep the watermark within what is left. SQLite
/// gives the ids of deleted last rows out again, and a watermark above them
/// would step over the rows that get them.
pub(crate) fn clamp(conn: &Connection) -> Result<(), StatsError> {
    if !crate::schema::has_table(conn, "forward_state")? {
        return Ok(());
    }
    conn.execute(
        "UPDATE forward_state SET
           result_id = MIN(result_id, (SELECT COALESCE(MAX(id), 0) FROM optimization_events)),
           turn_id = MIN(turn_id, (SELECT COALESCE(MAX(id), 0) FROM proxy_requests)),
           retrieval_id = MIN(retrieval_id, (SELECT COALESCE(MAX(id), 0) FROM retrieval_events))",
        [],
    )?;
    Ok(())
}

/// Read up to `limit` rows of `table` after `sent`, and where that leaves the
/// watermark: at the last row read, or, when that was all of them, at the end
/// of the table, so rows that are not a hook's are looked at once.
fn take<T: Row>(
    conn: &Connection,
    table: &str,
    sent: i64,
    limit: usize,
    read: impl FnOnce(i64, i64) -> Result<Vec<T>, StatsError>,
) -> Result<(Vec<T>, i64, bool), StatsError> {
    let end: i64 = conn
        .query_row(&format!("SELECT MAX(id) FROM {table}"), [], |row| {
            row.get::<_, Option<i64>>(0)
        })
        .optional()?
        .flatten()
        .unwrap_or(0);
    // Past the end: the rows were deleted some other way. Start over; what
    // the receiver already has it ignores.
    let after = if sent > end { 0 } else { sent };
    let rows = read(after, end)?;
    let more = rows.len() == limit;
    let upto = match rows.last() {
        Some(last) if more => last.id(),
        _ => end,
    };
    Ok((rows, upto, more && upto < end))
}

trait Row {
    fn id(&self) -> i64;
}
impl Row for ResultRow {
    fn id(&self) -> i64 {
        self.id
    }
}
impl Row for TurnRow {
    fn id(&self) -> i64 {
        self.id
    }
}
impl Row for RetrievalRow {
    fn id(&self) -> i64 {
        self.id
    }
}

fn results(
    conn: &Connection,
    after: i64,
    upto: i64,
    limit: usize,
    salt: &[u8],
    names: ToolNames,
) -> Result<Vec<ResultRow>, StatsError> {
    // `+surface` keeps the planner on the primary key, which is both the
    // range and the order asked for.
    let mut statement = conn.prepare(
        "SELECT id, time_ms, COALESCE(tool, '(unknown)'), model, mode, tokens_in, tokens_out,
                chars_in, chars_out, messages_compressed > 0,
                COALESCE(json_extract(skipped_by_reason, '$.spilled'), 0) > 0,
                outcome, engine_ms,
                (SELECT key FROM json_each(content_types) ORDER BY value DESC, key LIMIT 1),
                conversation
           FROM optimization_events
          WHERE id > ?1 AND id <= ?2 AND +surface = 'hook' ORDER BY id LIMIT ?3",
    )?;
    let rows = statement.query_map(params![after, upto, limit as i64], |row| {
        let tool: String = row.get(2)?;
        let conversation: Option<String> = row.get(14)?;
        Ok(ResultRow {
            id: row.get(0)?,
            t: row.get(1)?,
            tool: match names {
                ToolNames::Kind if tool.starts_with("MCP:") => "MCP".into(),
                _ => one_line(tool),
            },
            model: row.get::<_, Option<String>>(3)?.map(one_line),
            mode: row.get(4)?,
            tokens: [row.get(5)?, row.get(6)?],
            chars: [row.get(7)?, row.get(8)?],
            compressed: row.get(9)?,
            spilled: row.get(10)?,
            outcome: row.get(11)?,
            engine_ms: row.get(12)?,
            kind: row.get(13)?,
            conv: conversation.map(|id| hashed(salt, &id)),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn turns(
    conn: &Connection,
    after: i64,
    upto: i64,
    limit: usize,
    salt: &[u8],
) -> Result<Vec<TurnRow>, StatsError> {
    let mut statement = conn.prepare(
        "SELECT id, time_ms, model, COALESCE(prompt_tokens, 0), COALESCE(completion_tokens, 0),
                COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0), conversation
           FROM proxy_requests
          WHERE id > ?1 AND id <= ?2 AND api_family = 'cursor' ORDER BY id LIMIT ?3",
    )?;
    let rows = statement.query_map(params![after, upto, limit as i64], |row| {
        let conversation: Option<String> = row.get(7)?;
        Ok(TurnRow {
            id: row.get(0)?,
            t: row.get(1)?,
            model: row.get::<_, Option<String>>(2)?.map(one_line),
            input: row.get(3)?,
            output: row.get(4)?,
            cache_read: row.get(5)?,
            cache_write: row.get(6)?,
            conv: conversation.map(|id| hashed(salt, &id)),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn retrievals(
    conn: &Connection,
    after: i64,
    upto: i64,
    limit: usize,
) -> Result<Vec<RetrievalRow>, StatsError> {
    let mut statement = conn.prepare(&format!(
        "SELECT r.id, r.time_ms, r.found, r.expired, r.returned_tokens
           FROM retrieval_events r
          WHERE r.id > ?1 AND r.id <= ?2 AND {OF_A_HOOK} ORDER BY r.id LIMIT ?3"
    ))?;
    let rows = statement.query_map(params![after, upto, limit as i64], |row| {
        Ok(RetrievalRow {
            id: row.get(0)?,
            t: row.get(1)?,
            found: row.get(2)?,
            expired: row.get(3)?,
            tokens: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A name as the receiver takes it: cut to its limit, control characters out.
/// A long MCP tool name must not cost the row.
fn one_line(text: String) -> String {
    if super::ingest::is_plain(&text, 128) {
        return text;
    }
    text.chars().filter(|c| !c.is_control()).take(128).collect()
}

/// The conversation as the receiver sees it. Salted, because an id is also a
/// file name in Cursor's own directory and could be tried against an unsalted
/// hash.
fn hashed(salt: &[u8], conversation: &str) -> String {
    let mut hasher = blake2::Blake2b::<U8>::new();
    hasher.update(salt);
    hasher.update(conversation.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}
