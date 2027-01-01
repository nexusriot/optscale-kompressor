//! Hook statistics copied from a user's own database into a service's
//! (docs/DESIGN.md §14.1b).
//!
//! The service cannot read a home directory and a user cannot write the
//! service's database, so rows are sent: [`outbox`] reads what a user's hooks
//! recorded and remembers how far it got, [`ingest`] files it on the other
//! side. This module is the document between them.
//!
//! The rows are types of their own rather than [`crate::Event`]s: an event
//! carries a copy of the effective settings, and a field added to one later
//! would be sent without anybody having decided so.
//!
//! What arrives goes into tables no other report reads. A hook row in
//! `optimization_events` counts as a request in every one of them.

pub mod ingest;
pub mod outbox;
mod tables;

use serde::{Deserialize, Serialize};

pub(crate) use tables::V22;

/// The version of [`Document`] this build writes, and the only one it reads.
/// A field may be added without a new version: the receiver ignores what it
/// does not know. A changed meaning needs one.
pub const VERSION: u32 = 1;

/// The most rows of one kind a document may carry.
pub const MAX_ROWS: usize = 500;

/// The agents whose rows are accepted.
pub const AGENTS: [&str; 1] = ["cursor"];

/// What a sender posts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub v: u32,
    pub agent: String,
    /// The database these rows come from: random, not derived from anything.
    pub source: String,
    /// What the page calls it; empty for none.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub build: String,
    #[serde(default)]
    pub results: Vec<ResultRow>,
    #[serde(default)]
    pub turns: Vec<TurnRow>,
    #[serde(default)]
    pub retrievals: Vec<RetrievalRow>,
}

impl Document {
    pub fn rows(&self) -> usize {
        self.results.len() + self.turns.len() + self.retrievals.len()
    }
}

/// One tool result a hook saw.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ResultRow {
    /// The row's id in the sender's database. With `t` and the source it is
    /// what makes a row sent twice count once.
    pub id: i64,
    /// When, in milliseconds since the epoch.
    pub t: i64,
    pub tool: String,
    pub model: Option<String>,
    /// The engine's mode, or `off` for a shadow measurement.
    pub mode: String,
    /// Estimated tokens before and after.
    pub tokens: [i64; 2],
    pub chars: [i64; 2],
    pub compressed: bool,
    /// Cursor had already written it to a file.
    pub spilled: bool,
    pub outcome: Option<String>,
    pub engine_ms: f64,
    /// What the engine took the content for.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// A salted hash: groups a conversation's rows and names nothing.
    pub conv: Option<String>,
}

/// The usage one turn reported.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnRow {
    pub id: i64,
    pub t: i64,
    pub model: Option<String>,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub conv: Option<String>,
}

/// One fetch of something a hook had removed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RetrievalRow {
    pub id: i64,
    pub t: i64,
    pub found: bool,
    pub expired: bool,
    /// Estimated tokens put back into the conversation.
    pub tokens: i64,
}

/// What the receiver did with a [`Document`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub accepted: u64,
    /// Already here: sent before, and acknowledged or not.
    pub duplicate: u64,
    #[serde(default)]
    pub refused: Vec<Refused>,
}

/// A row the receiver will not store. Never worth sending again: what is
/// wrong with it today is wrong tomorrow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    /// `result`, `turn` or `retrieval`.
    pub record: String,
    pub id: i64,
    pub reason: String,
}

/// Retrievals of a handle a hook minted, as an `EXISTS` over
/// `retrieval_events r`. The user's database may also hold a proxy's rows,
/// and a fetch of something the proxy removed is no debit of the hooks'.
pub(crate) const OF_A_HOOK: &str = "EXISTS (SELECT 1 FROM elisions e
      JOIN optimization_events o ON o.request_id = e.request_id AND o.tenant = e.tenant
     WHERE e.tenant = r.tenant AND e.ref = r.ref AND o.surface = 'hook')";

#[cfg(test)]
mod tests;
