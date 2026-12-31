//! The receiving half: check a [`Document`] and file its rows.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use thiserror::Error;

use super::{AGENTS, Answer, Document, MAX_ROWS, Refused, ResultRow, RetrievalRow, TurnRow};
use crate::error::StatsError;

const DAY_MS: i64 = 86_400_000;
/// How far ahead of this clock a row may be.
const CLOCK_SKEW_MS: i64 = 5 * 60_000;
/// Sources one tenant may have. A caller names its own source, so without a
/// limit the per-source one below would bound nothing.
pub const MAX_SOURCES: i64 = 100;
const MAX_NAME: usize = 128;
const MAX_LABEL: usize = 64;
/// No single figure is near this; it keeps a forged one from overflowing a sum.
const MAX_COUNT: i64 = i32::MAX as i64;

/// What the service allows.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// New rows a source may add per day.
    pub rows_per_day: u32,
    /// Rows from before this are refused: retention would delete them.
    pub oldest_ms: Option<i64>,
}

/// Why a document was refused whole.
#[derive(Debug, Error)]
pub enum IngestError {
    /// It does not describe rows this build can file.
    #[error("{0}")]
    Invalid(String),
    /// The rows come from the very database they would be filed in.
    #[error("these statistics are already in this service's own database")]
    SameDatabase,
    /// Over a limit; later may be different.
    #[error("{0}")]
    Limited(String),
    /// The writer is busy or gone.
    #[error("the statistics writer is busy; send again later")]
    Busy,
    #[error(transparent)]
    Stats(#[from] StatsError),
}

impl From<rusqlite::Error> for IngestError {
    fn from(error: rusqlite::Error) -> Self {
        IngestError::Stats(error.into())
    }
}

/// File `document` for `tenant` in the database at `path`, in a transaction
/// of its own, so that a row it chokes on takes no other writer's with it.
///
/// Run it where nothing else writes: [`crate::StatsSink::ingest`].
pub fn ingest(
    path: &Path,
    tenant: &str,
    document: &Document,
    limits: Limits,
    now_ms: i64,
) -> Result<Answer, IngestError> {
    check(document)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;")?;
    ingest_on(&mut conn, tenant, document, limits, now_ms)
}

fn ingest_on(
    conn: &mut Connection,
    tenant: &str,
    document: &Document,
    limits: Limits,
    now_ms: i64,
) -> Result<Answer, IngestError> {
    let own: Option<String> = first(conn, "SELECT source FROM forward_state", params![])?;
    if own.as_deref() == Some(document.source.as_str()) {
        return Err(IngestError::SameDatabase);
    }
    // Nothing to file: how an installer asks whether this would be accepted.
    // It leaves no trace, so asking cannot use up a source.
    if document.rows() == 0 {
        return Ok(Answer::default());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let today = now_ms.div_euclid(DAY_MS);
    let used: Option<i64> = first(
        &tx,
        "SELECT CASE WHEN day = ?3 THEN day_rows ELSE 0 END
           FROM agent_sources WHERE tenant = ?1 AND source = ?2",
        params![tenant, document.source, today],
    )?;
    if used.is_none() {
        let sources: i64 = tx.query_row(
            "SELECT COUNT(*) FROM agent_sources WHERE tenant = ?1",
            [tenant],
            |row| row.get(0),
        )?;
        if sources >= MAX_SOURCES {
            return Err(IngestError::Limited(format!(
                "this service already takes statistics from {MAX_SOURCES} sources"
            )));
        }
    }

    let gate = Gate {
        oldest_ms: limits.oldest_ms,
        newest_ms: now_ms.saturating_add(CLOCK_SKEW_MS),
    };
    let mut answer = Answer::default();
    let mut refuse = |record: &str, id: i64, reason: String| {
        answer.refused.push(Refused {
            record: record.to_string(),
            id,
            reason,
        });
    };
    let (mut accepted, mut duplicate) = (0u64, 0u64);
    let mut count = |rows: usize| {
        if rows == 0 {
            duplicate += 1;
        } else {
            accepted += 1;
        }
    };
    for row in &document.results {
        match gate.result(row) {
            Ok(()) => count(insert_result(&tx, tenant, &document.source, row)?),
            Err(reason) => refuse("result", row.id, reason),
        }
    }
    for row in &document.turns {
        match gate.turn(row) {
            Ok(()) => count(insert_turn(&tx, tenant, &document.source, row)?),
            Err(reason) => refuse("turn", row.id, reason),
        }
    }
    for row in &document.retrievals {
        match gate.retrieval(row) {
            Ok(()) => count(insert_retrieval(&tx, tenant, &document.source, row)?),
            Err(reason) => refuse("retrieval", row.id, reason),
        }
    }
    answer.accepted = accepted;
    answer.duplicate = duplicate;

    // Only what was new counts, so sending again never runs into the limit.
    let used = used
        .unwrap_or(0)
        .saturating_add(i64::try_from(accepted).unwrap_or(i64::MAX));
    if used > i64::from(limits.rows_per_day) {
        return Err(IngestError::Limited(format!(
            "this source has reached the {} rows a day this service takes",
            limits.rows_per_day
        )));
    }
    tx.execute(
        "INSERT INTO agent_sources
           (tenant, source, agent, label, build, first_ms, last_ms, day, day_rows)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)
         ON CONFLICT (tenant, source) DO UPDATE SET
           label = excluded.label, build = excluded.build,
           last_ms = MAX(last_ms, excluded.last_ms),
           day = excluded.day, day_rows = excluded.day_rows",
        params![
            tenant,
            document.source,
            document.agent,
            document.label,
            document.build,
            now_ms,
            today,
            used
        ],
    )?;
    tx.commit()?;
    Ok(answer)
}

fn first<T: rusqlite::types::FromSql>(
    conn: &Connection,
    sql: &str,
    values: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Option<T>> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(sql, values, |row| row.get(0)).optional()
}

/// What is wrong with the document as a whole. A row at fault is refused
/// alone instead: it must not hold back the ones behind it.
fn check(document: &Document) -> Result<(), IngestError> {
    let invalid = |message: String| Err(IngestError::Invalid(message));
    if document.v != super::VERSION {
        return invalid(format!(
            "this service reads version {} of the document",
            super::VERSION
        ));
    }
    if !AGENTS.contains(&document.agent.as_str()) {
        return invalid(format!("agent must be one of {}", AGENTS.join(", ")));
    }
    if !is_hex(&document.source) {
        return invalid("source must be 16 lowercase hex digits".into());
    }
    if !is_plain(&document.label, MAX_LABEL) || !is_plain(&document.build, MAX_LABEL) {
        return invalid(format!(
            "label and build may hold {MAX_LABEL} characters and no control characters"
        ));
    }
    for (name, rows) in [
        ("results", document.results.len()),
        ("turns", document.turns.len()),
        ("retrievals", document.retrievals.len()),
    ] {
        if rows > MAX_ROWS {
            return invalid(format!("{name} may hold at most {MAX_ROWS} rows"));
        }
    }
    Ok(())
}

fn is_hex(text: &str) -> bool {
    text.len() == 16
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `text` is short and prints as one line.
pub fn is_plain(text: &str, max: usize) -> bool {
    text.chars().count() <= max && !text.chars().any(char::is_control)
}

struct Gate {
    oldest_ms: Option<i64>,
    newest_ms: i64,
}

impl Gate {
    fn time(&self, t: i64) -> Result<(), String> {
        if t > self.newest_ms {
            return Err("time is in the future".into());
        }
        if t < 0 || self.oldest_ms.is_some_and(|oldest| t < oldest) {
            return Err("older than this service keeps".into());
        }
        Ok(())
    }

    fn result(&self, row: &ResultRow) -> Result<(), String> {
        self.time(row.t)?;
        counts(&[row.tokens[0], row.tokens[1], row.chars[0], row.chars[1]])?;
        names(&[Some(&row.tool), row.model.as_ref(), row.outcome.as_ref()])?;
        names(&[row.kind.as_ref()])?;
        conversation(row.conv.as_deref())?;
        if !["aggressive", "lossless", "recoverable", "off"].contains(&row.mode.as_str()) {
            return Err("unknown mode".into());
        }
        if !row.engine_ms.is_finite() || row.engine_ms < 0.0 {
            return Err("engine_ms is not a duration".into());
        }
        Ok(())
    }

    fn turn(&self, row: &TurnRow) -> Result<(), String> {
        self.time(row.t)?;
        counts(&[row.input, row.output, row.cache_read, row.cache_write])?;
        names(&[row.model.as_ref()])?;
        conversation(row.conv.as_deref())
    }

    fn retrieval(&self, row: &RetrievalRow) -> Result<(), String> {
        self.time(row.t)?;
        counts(&[row.tokens])
    }
}

fn counts(values: &[i64]) -> Result<(), String> {
    if values.iter().all(|v| (0..=MAX_COUNT).contains(v)) {
        Ok(())
    } else {
        Err("a count is out of range".into())
    }
}

fn names(values: &[Option<&String>]) -> Result<(), String> {
    if values.iter().flatten().all(|v| is_plain(v, MAX_NAME)) {
        Ok(())
    } else {
        Err("a name is too long or holds control characters".into())
    }
}

/// Only the hash is taken: a sender that put the real id here would be
/// storing it in a file other accounts can read.
fn conversation(value: Option<&str>) -> Result<(), String> {
    match value {
        Some(text) if !is_hex(text) => Err("conv must be 16 lowercase hex digits".into()),
        _ => Ok(()),
    }
}

fn insert_result(
    conn: &Connection,
    tenant: &str,
    source: &str,
    row: &ResultRow,
) -> rusqlite::Result<usize> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO agent_results
           (tenant, source, row_id, time_ms, tool, model, mode, tokens_in, tokens_out,
            chars_in, chars_out, compressed, spilled, outcome, engine_ms, content_type,
            conversation)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
    )?
    .execute(params![
        tenant,
        source,
        row.id,
        row.t,
        row.tool,
        row.model,
        row.mode,
        row.tokens[0],
        row.tokens[1],
        row.chars[0],
        row.chars[1],
        row.compressed,
        row.spilled,
        row.outcome,
        row.engine_ms,
        row.kind,
        row.conv
    ])
}

fn insert_turn(
    conn: &Connection,
    tenant: &str,
    source: &str,
    row: &TurnRow,
) -> rusqlite::Result<usize> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO agent_turns
           (tenant, source, row_id, time_ms, model, input_tokens, output_tokens,
            cache_read_tokens, cache_write_tokens, conversation)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
    )?
    .execute(params![
        tenant,
        source,
        row.id,
        row.t,
        row.model,
        row.input,
        row.output,
        row.cache_read,
        row.cache_write,
        row.conv
    ])
}

fn insert_retrieval(
    conn: &Connection,
    tenant: &str,
    source: &str,
    row: &RetrievalRow,
) -> rusqlite::Result<usize> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO agent_retrievals
           (tenant, source, row_id, time_ms, found, expired, returned_tokens)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
    )?
    .execute(params![
        tenant,
        source,
        row.id,
        row.t,
        row.found,
        row.expired,
        row.tokens
    ])
}
