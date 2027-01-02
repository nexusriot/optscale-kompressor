//! The statements of a single request, over all its fragments at once.
//!
//! Every lookup in this table is dear. The row lives in the key's b-tree with
//! its fragment in it, so comparing a key on the way down can read a whole
//! fragment, and the clocks are stored behind it. Hence one read for
//! everything a caller needs to know about its rows, and no write of a row
//! that already says what would be written.

use std::collections::HashMap;
use std::sync::OnceLock;

use kompressor_engine::refs::RefId;
use rusqlite::{Connection, params};

use super::{SQL_HELD, SQL_PEEK, SQL_REFRESH, SQL_UPSERT, clamp_i64};
use crate::types::{Group, PutMeta, StoreError, Tenant};

// Cap both placeholder count and the volume of bound blobs. A single
// oversized fragment gets a statement of its own.
const ROWS: usize = 64;
const BLOB_BUDGET: usize = 512 * 1024;

/// The longest a live row's idle clock is left behind, in seconds.
///
/// A conversation ships its whole history every turn, so without this each
/// turn rewrote the row of every fragment in it to move a clock by seconds.
/// At most a hundredth of the row's window, so nothing expires noticeably
/// early, and nothing at all for a window too short to spare a second.
const MAX_LAG: i64 = 60;

/// A row as it stands, without its fragment.
struct Held {
    length: i64,
    bytes: i64,
    kind: String,
    created_at: i64,
    last_accessed: i64,
    ttl: i64,
    max_lifetime: i64,
}

impl Held {
    /// As [`crate::types::is_expired`]: dead is strictly past the deadline.
    fn is_live(&self, now: i64) -> bool {
        self.last_accessed.saturating_add(self.ttl) >= now
            && self.created_at.saturating_add(self.max_lifetime) >= now
    }

    /// Whether the idle clock is far enough behind `now` to be worth a write.
    fn is_stale(&self, now: i64) -> bool {
        now.saturating_sub(self.last_accessed) >= (self.ttl / 100).clamp(1, MAX_LAG)
    }

    /// Whether storing `text` again would change nothing but the clock. The
    /// handle is a hash of the fragment, so the length settles the content.
    fn says(&self, text: &str, meta: &PutMeta) -> bool {
        let length = text.len() as i64;
        self.length == length
            && self.bytes == length
            && self.kind == meta.kind.as_str()
            && self.ttl == clamp_i64(meta.ttl_seconds)
            && self.max_lifetime == clamp_i64(meta.max_lifetime_seconds)
    }
}

/// `ids` as a JSON array: one bound value, so one statement for any number.
/// Handles are url-safe base64 and need no escaping.
fn json<'a>(ids: impl Iterator<Item = &'a RefId>) -> String {
    let quoted: Vec<String> = ids.map(|id| format!("\"{}\"", id.body())).collect();
    format!("[{}]", quoted.join(","))
}

fn held<'a>(
    conn: &Connection,
    tenant: &Tenant,
    ids: impl Iterator<Item = &'a RefId>,
) -> Result<HashMap<RefId, Held>, StoreError> {
    let mut stmt = conn.prepare_cached(SQL_HELD)?;
    let mut rows = stmt.query(params![tenant.as_str(), json(ids)])?;
    let mut found = HashMap::new();
    while let Some(row) = rows.next()? {
        let Some(id) = RefId::parse(row.get_ref(0)?.as_str().unwrap_or_default()) else {
            continue;
        };
        let held = Held {
            length: row.get(1)?,
            bytes: row.get(2)?,
            kind: row.get(3)?,
            created_at: row.get(4)?,
            last_accessed: row.get(5)?,
            ttl: row.get(6)?,
            max_lifetime: row.get(7)?,
        };
        found.insert(id, held);
    }
    Ok(found)
}

fn refresh(
    conn: &Connection,
    tenant: &Tenant,
    ids: &[RefId],
    now: i64,
    request_id: Option<&str>,
) -> Result<usize, StoreError> {
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(conn.prepare_cached(SQL_REFRESH)?.execute(params![
        tenant.as_str(),
        json(ids.iter()),
        now,
        request_id
    ])?)
}

fn upsert(n: usize) -> &'static str {
    static SQL: [OnceLock<String>; ROWS] = [const { OnceLock::new() }; ROWS];
    SQL[n - 1].get_or_init(|| {
        // The first row uses SQL_UPSERT's ten parameters. Following rows
        // share tenant and metadata and bind only id, blob and byte count.
        let extra = ",(?1,?,?,?,?5,?6,?7,?8,?9,?10)".repeat(n - 1);
        SQL_UPSERT.replace("ON CONFLICT", &format!("{extra} ON CONFLICT")) + ", ref"
    })
}

/// Store `groups`, returning each fragment's `created_at` in order and by how
/// much the stored bytes grew. `tx` must hold the write lock: what is skipped
/// is decided by a read.
pub(super) fn put(
    tx: &Connection,
    tenant: &Tenant,
    groups: &[Group<'_>],
    now: i64,
) -> Result<(Vec<u64>, i64), StoreError> {
    let mut found = held(
        tx,
        tenant,
        groups
            .iter()
            .flat_map(|(_, refs)| refs.iter().map(|r| &r.0)),
    )?;
    let mut created = Vec::new();
    let mut delta = 0;
    for (meta, refs) in groups {
        let mut stale = Vec::new();
        let mut changed = Vec::new();
        for (id, text) in refs.iter().copied() {
            let at = created.len();
            match found.get(id) {
                Some(row) if row.is_live(now) && row.says(text, meta) => {
                    created.push(row.created_at.max(0) as u64);
                    if row.is_stale(now) {
                        stale.push(*id);
                    }
                }
                row => {
                    delta += text.len() as i64 - row.map_or(0, |row| row.bytes.max(0));
                    created.push(0);
                    changed.push((at, id, text.as_str()));
                    // A repeat of this fragment is written after it, not
                    // compared with the row it replaces.
                    found.insert(*id, Held::rewritten(text));
                }
            }
        }
        refresh(tx, tenant, &stale, now, meta.request_id.as_deref())?;
        write(tx, tenant, meta, &changed, now, &mut created)?;
    }
    Ok((created, delta))
}

impl Held {
    /// A row this batch is about to write. Matches no kind, so a repeat is
    /// written too and counts only the difference in bytes.
    fn rewritten(text: &str) -> Held {
        Held {
            length: text.len() as i64,
            bytes: text.len() as i64,
            kind: String::new(),
            created_at: 0,
            last_accessed: 0,
            ttl: 0,
            max_lifetime: 0,
        }
    }
}

/// Upsert `refs`, each with its place in `created`.
fn write(
    tx: &Connection,
    tenant: &Tenant,
    meta: &PutMeta,
    mut refs: &[(usize, &RefId, &str)],
    now: i64,
    created: &mut [u64],
) -> Result<(), StoreError> {
    // RETURNING has no order guarantee. Map each row back to its input
    // position, starting a fresh statement on a duplicate to preserve order.
    let mut positions = HashMap::with_capacity(refs.len().min(ROWS));
    while !refs.is_empty() {
        positions.clear();
        let mut bytes = 0;
        for (at, id, text) in refs.iter().take(ROWS) {
            if positions.contains_key(id.body())
                || (!positions.is_empty() && bytes + text.len() > BLOB_BUDGET)
            {
                break;
            }
            positions.insert(id.body(), *at);
            bytes += text.len();
        }
        let (chunk, rest) = refs.split_at(positions.len());
        refs = rest;
        let mut stmt = tx.prepare_cached(upsert(chunk.len()))?;
        stmt.raw_bind_parameter(1, tenant.as_str())?;
        stmt.raw_bind_parameter(5, meta.kind.as_str())?;
        stmt.raw_bind_parameter(6, meta.request_id.as_deref())?;
        stmt.raw_bind_parameter(7, now)?;
        stmt.raw_bind_parameter(8, now)?;
        stmt.raw_bind_parameter(9, clamp_i64(meta.ttl_seconds))?;
        stmt.raw_bind_parameter(10, clamp_i64(meta.max_lifetime_seconds))?;
        for (i, (_, id, text)) in chunk.iter().enumerate() {
            let at = if i == 0 { 2 } else { 11 + (i - 1) * 3 };
            stmt.raw_bind_parameter(at, id.body())?;
            stmt.raw_bind_parameter(at + 1, text.as_bytes())?;
            stmt.raw_bind_parameter(at + 2, text.len() as i64)?;
        }
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            let id = row
                .get_ref(1)?
                .as_str()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let pos = positions.remove(id).ok_or(rusqlite::Error::InvalidQuery)?;
            created[pos] = row.get::<_, i64>(0)?.max(0) as u64;
        }
        if !positions.is_empty() {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
    }
    Ok(())
}

/// The first of `refs` with no live row of its length.
fn first_missing(found: &HashMap<RefId, Held>, refs: &[(RefId, u64)], now: i64) -> Option<RefId> {
    let kept = |id, bytes| {
        found
            .get(id)
            .is_some_and(|row: &Held| row.is_live(now) && row.length == clamp_i64(bytes))
    };
    refs.iter()
        .find(|(id, bytes)| !kept(id, *bytes))
        .map(|(id, _)| *id)
}

pub(super) fn verify(
    conn: &Connection,
    tenant: &Tenant,
    refs: &[(RefId, u64)],
    now: i64,
) -> Result<Option<RefId>, StoreError> {
    let found = held(conn, tenant, refs.iter().map(|(id, _)| id))?;
    Ok(first_missing(&found, refs, now))
}

/// Restart the idle window of the live rows among `ids`, and return the rows
/// as they were read.
fn touch_rows<'a>(
    conn: &Connection,
    tenant: &Tenant,
    ids: impl Iterator<Item = &'a RefId>,
    now: i64,
) -> Result<HashMap<RefId, Held>, StoreError> {
    let mut found = held(conn, tenant, ids)?;
    found.retain(|_, row| row.is_live(now));
    let stale: Vec<RefId> = found
        .iter()
        .filter(|(_, row)| row.is_stale(now))
        .map(|(id, _)| *id)
        .collect();
    if refresh(conn, tenant, &stale, now, None)? != stale.len() {
        // Another process removed a row between the two statements.
        found = held(conn, tenant, stale.iter().chain(found.keys()))?;
        found.retain(|_, row| row.is_live(now));
    }
    Ok(found)
}

pub(super) fn touch(
    conn: &Connection,
    tenant: &Tenant,
    ids: &[RefId],
    now: i64,
) -> Result<usize, StoreError> {
    let found = touch_rows(conn, tenant, ids.iter(), now)?;
    // Each occurrence counts, as the API promises.
    Ok(ids.iter().filter(|id| found.contains_key(id)).count())
}

pub(super) fn hold(
    conn: &Connection,
    tenant: &Tenant,
    refs: &[(RefId, u64)],
    now: i64,
) -> Result<Option<RefId>, StoreError> {
    let found = touch_rows(conn, tenant, refs.iter().map(|(id, _)| id), now)?;
    Ok(first_missing(&found, refs, now))
}

pub(super) fn peek(
    conn: &Connection,
    tenant: &Tenant,
    ids: &[RefId],
    now: i64,
) -> Result<Vec<Option<String>>, StoreError> {
    let mut stmt = conn.prepare_cached(SQL_PEEK)?;
    let mut rows = stmt.query(params![tenant.as_str(), json(ids.iter()), now])?;
    let mut found: HashMap<RefId, String> = HashMap::new();
    while let Some(row) = rows.next()? {
        if let Some(id) = RefId::parse(row.get_ref(0)?.as_str().unwrap_or_default())
            && let Ok(fragment) = String::from_utf8(row.get(1)?)
        {
            found.insert(id, fragment);
        }
    }
    Ok(ids.iter().map(|id| found.get(id).cloned()).collect())
}
