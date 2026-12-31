//! The tables of this module, as a step of the migration ladder.

/// Version 22: statistics sent by users' hooks (docs/DESIGN.md §14.1b).
///
/// `agent_*` hold what arrived, in tables of their own because a hook row in
/// `optimization_events` counts as a request in every report. The key is what
/// makes a row sent twice count once; the time is in it because SQLite gives
/// the id of a deleted last row out again. `forward_state` is the other side:
/// how far this database's own rows were sent.
///
/// `oe_hook` lets the hook reports, and the question whether there are any,
/// skip a proxy's rows.
pub(crate) const V22: &str = r#"
CREATE TABLE agent_sources (
  tenant TEXT NOT NULL, source TEXT NOT NULL, agent TEXT NOT NULL,
  label TEXT NOT NULL DEFAULT '', build TEXT NOT NULL DEFAULT '',
  first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL,
  day INTEGER NOT NULL, day_rows INTEGER NOT NULL,
  PRIMARY KEY (tenant, source)) WITHOUT ROWID;
CREATE TABLE agent_results (
  tenant TEXT NOT NULL, source TEXT NOT NULL, row_id INTEGER NOT NULL, time_ms INTEGER NOT NULL,
  tool TEXT NOT NULL, model TEXT, mode TEXT NOT NULL,
  tokens_in INTEGER NOT NULL, tokens_out INTEGER NOT NULL,
  chars_in INTEGER NOT NULL, chars_out INTEGER NOT NULL,
  compressed INTEGER NOT NULL, spilled INTEGER NOT NULL,
  outcome TEXT, engine_ms REAL NOT NULL, content_type TEXT, conversation TEXT,
  PRIMARY KEY (tenant, source, row_id, time_ms)) WITHOUT ROWID;
CREATE INDEX agent_results_time ON agent_results (tenant, time_ms);
CREATE TABLE agent_turns (
  tenant TEXT NOT NULL, source TEXT NOT NULL, row_id INTEGER NOT NULL, time_ms INTEGER NOT NULL,
  model TEXT, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL, cache_write_tokens INTEGER NOT NULL, conversation TEXT,
  PRIMARY KEY (tenant, source, row_id, time_ms)) WITHOUT ROWID;
CREATE INDEX agent_turns_time ON agent_turns (tenant, time_ms);
CREATE TABLE agent_retrievals (
  tenant TEXT NOT NULL, source TEXT NOT NULL, row_id INTEGER NOT NULL, time_ms INTEGER NOT NULL,
  found INTEGER NOT NULL, expired INTEGER NOT NULL, returned_tokens INTEGER NOT NULL,
  PRIMARY KEY (tenant, source, row_id, time_ms)) WITHOUT ROWID;
CREATE INDEX agent_retrievals_time ON agent_retrievals (tenant, time_ms);
CREATE TABLE forward_state (
  id INTEGER PRIMARY KEY CHECK (id = 1), source TEXT NOT NULL, salt BLOB NOT NULL,
  result_id INTEGER NOT NULL DEFAULT 0, turn_id INTEGER NOT NULL DEFAULT 0,
  retrieval_id INTEGER NOT NULL DEFAULT 0, last_ok_ms INTEGER, last_error TEXT,
  last_error_ms INTEGER, retry_after_ms INTEGER, failures INTEGER NOT NULL DEFAULT 0);
CREATE INDEX oe_hook ON optimization_events (tenant, time_ms) WHERE surface = 'hook';
"#;
