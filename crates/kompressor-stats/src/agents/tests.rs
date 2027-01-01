use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ingest::{IngestError, Limits, MAX_SOURCES, ingest};
use super::outbox::{Outbox, ToolNames};
use super::*;
use crate::purge::{PurgeKind, PurgeScope, purge};
use crate::{StatsConfig, StatsReader, StatsWriter};

const NOW: i64 = 1_798_712_415_872;
const DAY: i64 = 86_400_000;
const LIMITS: Limits = Limits {
    rows_per_day: 50_000,
    oldest_ms: Some(NOW - 90 * DAY),
};

struct Db {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn db() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    StatsWriter::open(&StatsConfig::at(&path)).unwrap();
    Db { _dir: dir, path }
}

fn open(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

fn count(path: &Path, table: &str) -> i64 {
    open(path)
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// One row as the hook, or as a proxy, writes it.
fn event(path: &Path, surface: &str, tool: &str, time_ms: i64) -> i64 {
    let conn = open(path);
    conn.execute(
        "INSERT INTO optimization_events
           (time_ms, tenant, request_id, surface, model, mode, tokens_in, tokens_out, chars_in,
            chars_out, messages_total, messages_compressed, messages_skipped, refs_emitted,
            ref_bytes_emitted, content_types, protected_by_reason, engine_ms, outcome,
            skipped_by_reason, tool, conversation)
         VALUES (?1, '', 'secret-request-' || ?1, ?2, 'm', 'recoverable', 1000, 100, 4000, 400,
                 1, 1, 0, 1, 3600, '{\"log\":1}', '{}', 2.5, 'compressed', '{}', ?3,
                 'secret-conversation')",
        rusqlite::params![time_ms, surface, tool],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn row(id: i64) -> ResultRow {
    ResultRow {
        id,
        t: NOW - 1000 + id,
        tool: "Shell".into(),
        mode: "recoverable".into(),
        tokens: [1000, 100],
        chars: [4000, 400],
        compressed: true,
        ..Default::default()
    }
}

fn document(results: Vec<ResultRow>) -> Document {
    Document {
        v: VERSION,
        agent: "cursor".into(),
        source: "00000000000000aa".into(),
        results,
        ..Default::default()
    }
}

/// Take everything waiting in `from` to `to`, as a sender does.
fn send_all(from: &Path, to: &Path) -> Answer {
    let outbox = Outbox::open(from).unwrap();
    let mut total = Answer::default();
    loop {
        let batch = outbox.next(MAX_ROWS, ToolNames::Full).unwrap();
        let answer = ingest(to, "", &batch.document, LIMITS, NOW).unwrap();
        total.accepted += answer.accepted;
        total.duplicate += answer.duplicate;
        total.refused.extend(answer.refused);
        outbox.sent(batch.upto, NOW).unwrap();
        if !batch.more {
            return total;
        }
    }
}

#[test]
fn hook_rows_arrive_once_and_a_proxys_rows_never_leave() {
    let (user, service) = (db(), db());
    event(&user.path, "hook", "Shell", NOW - 5000);
    event(&user.path, "proxy", "Shell", NOW - 4000);
    event(&user.path, "hook", "MCP:search", NOW - 3000);
    assert_eq!(Outbox::open(&user.path).unwrap().waiting().unwrap(), 2);
    assert_eq!(send_all(&user.path, &service.path).accepted, 2);
    assert_eq!(Outbox::open(&user.path).unwrap().waiting().unwrap(), 0);
    assert_eq!(send_all(&user.path, &service.path), Answer::default());

    // The acknowledgement was lost, or somebody asked for it all again.
    Outbox::open(&user.path).unwrap().restart().unwrap();
    let again = send_all(&user.path, &service.path);
    assert_eq!((again.accepted, again.duplicate), (0, 2));

    let report = StatsReader::open(&service.path)
        .unwrap()
        .cursor("", 0, i64::MAX, None)
        .unwrap();
    assert_eq!(report.tools.iter().map(|t| t.results).sum::<i64>(), 2);
    assert_eq!(report.tools[0].tokens_removed, 900);
    assert_eq!(report.tools[0].conversations, 1);
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].results, 2);
}

#[test]
fn more_rows_than_one_document_holds_all_arrive() {
    let (user, service) = (db(), db());
    for i in 0..23 {
        event(
            &user.path,
            if i % 3 == 0 { "proxy" } else { "hook" },
            "Shell",
            NOW - 9000 + i,
        );
    }
    let outbox = Outbox::open(&user.path).unwrap();
    let mut documents = 0;
    loop {
        let batch = outbox.next(4, ToolNames::Full).unwrap();
        ingest(&service.path, "", &batch.document, LIMITS, NOW).unwrap();
        outbox.sent(batch.upto, NOW).unwrap();
        documents += 1;
        if !batch.more {
            break;
        }
    }
    assert_eq!(count(&service.path, "agent_results"), 15);
    assert_eq!(documents, 4);
}

#[test]
fn nothing_that_identifies_the_work_is_in_a_document() {
    let user = db();
    event(&user.path, "hook", "MCP:internal_tool", NOW - 5000);
    let conn = open(&user.path);
    conn.execute(
        "INSERT INTO elisions VALUES ('', 'k_secrethandle', ?1, 'secret-request-' || ?1, 'log', 9)",
        [NOW - 5000],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO retrieval_events (time_ms, tenant, request_id, surface, ref, found,
           fragment_bytes, fragment_chars, fragment_tokens, returned_chars, returned_tokens,
           context_json)
         VALUES (?1, '', 'secret-r', 'mcp', 'k_secrethandle', 1, 1, 1, 1, 1, 77, '{\"a\":\"secret\"}')",
        [NOW - 4000],
    )
    .unwrap();
    // A fetch of something no hook removed is the proxy's business.
    conn.execute(
        "INSERT INTO retrieval_events (time_ms, tenant, surface, ref, found,
           fragment_bytes, fragment_chars, fragment_tokens, returned_chars, returned_tokens)
         VALUES (?1, '', 'proxy', 'k_other', 1, 1, 1, 1, 1, 5)",
        [NOW - 4000],
    )
    .unwrap();
    let outbox = Outbox::open(&user.path).unwrap();
    let full = outbox.next(MAX_ROWS, ToolNames::Full).unwrap().document;
    assert_eq!(full.retrievals.len(), 1);
    assert_eq!(full.retrievals[0].tokens, 77);
    let text = serde_json::to_string(&full).unwrap();
    assert!(!text.contains("secret"), "{text}");
    assert!(text.contains("internal_tool"));
    let salt: Vec<u8> = conn
        .query_row("SELECT salt FROM forward_state", [], |r| r.get(0))
        .unwrap();
    let hex: String = salt.iter().map(|b| format!("{b:02x}")).collect();
    assert!(!text.contains(&hex));
    let kind = outbox.next(MAX_ROWS, ToolNames::Kind).unwrap().document;
    assert_eq!(kind.results[0].tool, "MCP");
}

/// The keys a document may carry, by name: adding one is a decision about
/// what leaves a user's account, and this is where it is made.
#[test]
fn the_fields_sent_are_the_ones_the_design_lists() {
    let doc = Document {
        results: vec![ResultRow::default()],
        turns: vec![TurnRow::default()],
        retrievals: vec![RetrievalRow::default()],
        ..Default::default()
    };
    let value = serde_json::to_value(doc).unwrap();
    let keys = |v: &serde_json::Value| {
        let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys.join(" ")
    };
    assert_eq!(
        keys(&value),
        "agent build label results retrievals source turns v"
    );
    assert_eq!(
        keys(&value["results"][0]),
        "chars compressed conv engine_ms id mode model outcome spilled t tokens tool type"
    );
    assert_eq!(
        keys(&value["turns"][0]),
        "cache_read cache_write conv id input model output t"
    );
    assert_eq!(keys(&value["retrievals"][0]), "expired found id t tokens");
}

#[test]
fn a_bad_row_is_refused_alone() {
    let service = db();
    let bad: Vec<(ResultRow, &str)> = vec![
        (
            ResultRow {
                t: NOW + DAY,
                ..row(1)
            },
            "future",
        ),
        (
            ResultRow {
                t: NOW - 100 * DAY,
                ..row(2)
            },
            "older",
        ),
        (
            ResultRow {
                tokens: [-1, 0],
                ..row(3)
            },
            "count",
        ),
        (
            ResultRow {
                chars: [i64::MAX, 0],
                ..row(4)
            },
            "count",
        ),
        (
            ResultRow {
                mode: "magic".into(),
                ..row(5)
            },
            "mode",
        ),
        (
            ResultRow {
                tool: "a\nb".into(),
                ..row(6)
            },
            "name",
        ),
        (
            ResultRow {
                tool: "x".repeat(129),
                ..row(7)
            },
            "name",
        ),
        (
            ResultRow {
                conv: Some("a real id".into()),
                ..row(8)
            },
            "conv",
        ),
        (
            ResultRow {
                engine_ms: -1.0,
                ..row(9)
            },
            "engine_ms",
        ),
    ];
    let mut rows: Vec<ResultRow> = bad.iter().map(|(r, _)| r.clone()).collect();
    rows.push(row(10));
    let answer = ingest(&service.path, "", &document(rows), LIMITS, NOW).unwrap();
    assert_eq!(answer.accepted, 1);
    assert_eq!(answer.refused.len(), bad.len());
    for (refused, (_, why)) in answer.refused.iter().zip(&bad) {
        assert!(refused.reason.contains(why), "{refused:?} wants {why}");
    }
}

#[test]
fn a_document_that_makes_no_sense_is_refused_whole() {
    let service = db();
    for broken in [
        Document {
            v: 2,
            ..document(vec![row(1)])
        },
        Document {
            agent: "vim".into(),
            ..document(vec![row(1)])
        },
        Document {
            source: "../../etc".into(),
            ..document(vec![row(1)])
        },
        Document {
            label: "x".repeat(65),
            ..document(vec![row(1)])
        },
        document((0..501).map(row).collect()),
    ] {
        let result = ingest(&service.path, "", &broken, LIMITS, NOW);
        assert!(matches!(result, Err(IngestError::Invalid(_))), "{result:?}");
    }
    assert_eq!(count(&service.path, "agent_sources"), 0);
}

#[test]
fn a_database_is_never_sent_to_itself() {
    let shared = db();
    event(&shared.path, "hook", "Shell", NOW - 1000);
    let batch = Outbox::open(&shared.path)
        .unwrap()
        .next(MAX_ROWS, ToolNames::Full)
        .unwrap();
    let result = ingest(&shared.path, "", &batch.document, LIMITS, NOW);
    assert!(matches!(result, Err(IngestError::SameDatabase)));
}

#[test]
fn the_daily_limit_counts_new_rows_only_and_ends_with_the_day() {
    let service = db();
    let limits = Limits {
        rows_per_day: 3,
        ..LIMITS
    };
    let send = |rows, now| ingest(&service.path, "", &document(rows), limits, now);
    send(vec![row(1), row(2), row(3)], NOW).unwrap();
    assert_eq!(
        send(vec![row(1), row(2), row(3)], NOW).unwrap().duplicate,
        3
    );
    assert!(matches!(
        send(vec![row(4)], NOW),
        Err(IngestError::Limited(_))
    ));
    assert_eq!(count(&service.path, "agent_results"), 3);
    assert_eq!(send(vec![row(4)], NOW + DAY).unwrap().accepted, 1);
}

#[test]
fn sources_are_limited_and_asking_does_not_use_one_up() {
    let service = db();
    let named = |n: i64, rows| Document {
        source: format!("{n:016x}"),
        ..document(rows)
    };
    ingest(&service.path, "", &named(999, vec![]), LIMITS, NOW).unwrap();
    assert_eq!(count(&service.path, "agent_sources"), 0);
    for n in 0..MAX_SOURCES {
        ingest(&service.path, "", &named(n, vec![row(1)]), LIMITS, NOW).unwrap();
    }
    let over = ingest(&service.path, "", &named(500, vec![row(1)]), LIMITS, NOW);
    assert!(matches!(over, Err(IngestError::Limited(_))));
    ingest(&service.path, "", &named(5, vec![row(2)]), LIMITS, NOW).unwrap();
    ingest(
        &service.path,
        "other",
        &named(500, vec![row(1)]),
        LIMITS,
        NOW,
    )
    .unwrap();
}

#[test]
fn a_tenant_sees_its_own_rows_and_a_source_can_be_picked() {
    let service = db();
    event(&service.path, "hook", "Shell", NOW - 10);
    let from = |source: &str, tool: &str| Document {
        source: source.into(),
        ..document(vec![ResultRow {
            tool: tool.into(),
            ..row(1)
        }])
    };
    ingest(
        &service.path,
        "",
        &from("00000000000000aa", "A"),
        LIMITS,
        NOW,
    )
    .unwrap();
    ingest(
        &service.path,
        "",
        &from("00000000000000bb", "B"),
        LIMITS,
        NOW,
    )
    .unwrap();
    ingest(
        &service.path,
        "team",
        &from("00000000000000cc", "C"),
        LIMITS,
        NOW,
    )
    .unwrap();
    let reader = StatsReader::open(&service.path).unwrap();
    let tools = |tenant: &str, source: Option<&str>| {
        let mut names: Vec<String> = reader
            .by_tool(tenant, 0, i64::MAX, source)
            .unwrap()
            .into_iter()
            .map(|t| t.tool)
            .collect();
        names.sort();
        names.join(" ")
    };
    assert_eq!(tools("", None), "A B Shell");
    assert_eq!(tools("", Some("00000000000000bb")), "B");
    assert_eq!(tools("team", None), "C");
    assert_eq!(tools("nobody", None), "");
    assert!(reader.has_hook_rows().unwrap());
    assert!(
        !StatsReader::open(&db().path)
            .unwrap()
            .has_hook_rows()
            .unwrap()
    );
}

#[test]
fn retention_purge_and_erase_cover_what_was_sent() {
    let service = db();
    let old = ResultRow {
        t: NOW - 10 * DAY,
        ..row(1)
    };
    ingest(&service.path, "", &document(vec![old, row(2)]), LIMITS, NOW).unwrap();
    let scope = |before: Option<i64>, tenant: Option<&str>| PurgeScope {
        before_ms: before,
        tenant: tenant.map(String::from),
        ..Default::default()
    };
    let preview = purge(
        &service.path,
        scope(Some(NOW - 5 * DAY), None),
        PurgeKind::Rows,
        true,
    );
    assert_eq!(preview.unwrap().tables["agent_results"], 1);
    assert_eq!(count(&service.path, "agent_results"), 2);

    let mut writer = StatsWriter::open(&StatsConfig::at(&service.path)).unwrap();
    writer.maintain(NOW - 5 * DAY).unwrap();
    assert_eq!(count(&service.path, "agent_results"), 1);
    assert_eq!(count(&service.path, "agent_sources"), 1);

    // A benchmark run's label says nothing about these rows.
    let run = PurgeScope {
        run_id: Some("r".into()),
        ..Default::default()
    };
    purge(&service.path, run, PurgeKind::Rows, false).unwrap();
    assert_eq!(count(&service.path, "agent_results"), 1);
    let done = purge(
        &service.path,
        scope(None, Some("other")),
        PurgeKind::Rows,
        false,
    )
    .unwrap();
    assert_eq!(done.rows, 0);

    ingest(&service.path, "", &document(vec![row(3)]), LIMITS, NOW).unwrap();
    crate::schema::erase(&service.path).unwrap();
    assert_eq!(count(&service.path, "agent_results"), 0);
    assert_eq!(count(&service.path, "agent_sources"), 0);

    // And a source nothing comes from any more does not hold its place.
    ingest(&service.path, "", &document(vec![row(3)]), LIMITS, NOW).unwrap();
    writer.maintain(NOW + 2 * DAY).unwrap();
    assert_eq!(count(&service.path, "agent_sources"), 0);
}

/// SQLite reuses the ids of deleted last rows. The rows that get them must
/// still be sent, and must not be taken for the ones that had them before.
#[test]
fn rows_that_reuse_an_id_are_sent_and_are_new() {
    let (user, service) = (db(), db());
    for i in 0..3 {
        event(&user.path, "hook", "Shell", NOW - 10 * DAY + i);
    }
    assert_eq!(send_all(&user.path, &service.path).accepted, 3);
    let mut writer = StatsWriter::open(&StatsConfig::at(&user.path)).unwrap();
    writer.maintain(NOW - 5 * DAY).unwrap();
    assert_eq!(event(&user.path, "hook", "Shell", NOW - 50), 1);
    assert_eq!(send_all(&user.path, &service.path).accepted, 1);

    // Deleted behind this crate's back.
    open(&user.path)
        .execute("DELETE FROM optimization_events", [])
        .unwrap();
    open(&user.path)
        .execute("UPDATE forward_state SET result_id = 9", [])
        .unwrap();
    event(&user.path, "hook", "Shell", NOW - 40);
    assert_eq!(send_all(&user.path, &service.path).accepted, 1);
}

#[test]
fn the_writer_takes_a_document_without_losing_its_own_events() {
    let service = db();
    let (sink, handle) = crate::spawn(&StatsConfig::at(&service.path)).unwrap();
    for i in 0..20 {
        sink.send(crate::Event::StoreSample {
            time_ms: NOW + i,
            live_refs: 1,
            live_bytes: 1,
        });
    }
    let take = |doc| {
        sink.ingest(
            service.path.clone(),
            String::new(),
            doc,
            LIMITS,
            NOW,
            Duration::from_secs(10),
        )
    };
    assert_eq!(take(document(vec![row(1)])).unwrap().accepted, 1);
    assert!(
        take(Document {
            v: 9,
            ..document(vec![row(2)])
        })
        .is_err()
    );
    assert_eq!(count(&service.path, "store_samples"), 20);
    assert_eq!(sink.dropped(), 0);
    handle.shutdown().unwrap();
    assert!(matches!(
        take(document(vec![row(3)])),
        Err(IngestError::Busy)
    ));
}

#[test]
fn a_failure_is_remembered_until_a_pass_succeeds() {
    let user = db();
    let outbox = Outbox::open(&user.path).unwrap();
    outbox.failed("refused", 10, 40).unwrap();
    outbox.failed("refused", 40, 100).unwrap();
    let state = outbox.state().unwrap();
    assert_eq!((state.failures, state.retry_after_ms), (2, Some(100)));
    let source = state.source;
    outbox.sent(Default::default(), 200).unwrap();
    let state = Outbox::open(&user.path).unwrap().state().unwrap();
    assert_eq!(
        (state.failures, state.last_error, state.last_ok_ms),
        (0, None, Some(200))
    );
    assert_eq!(state.source, source);
}
