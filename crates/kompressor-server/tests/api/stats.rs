//! The statistics endpoints: what they report, and the JSON they promise.

use crate::support::{
    Harness, get_raw, handle_in, keyed_config, keys, log_payload, now_ms, proxied_turn, seeded,
    stats_routes, text,
};
use axum::http::StatusCode;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// reporting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_stats_endpoints_report_what_the_requests_just_made_recorded() {
    let harness = Harness::with_stats();
    let (status, compressed, _) = harness
        .post_with(
            "/v1/compress",
            json!({
                "messages": [{"role": "user", "content": log_payload(400)}],
                "request_id": "req-report-1"
            }),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let handle = handle_in(&compressed["messages"]);
    harness
        .post(
            "/v1/retrieve",
            json!({ "ref": handle, "request_id": "req-report-1" }),
        )
        .await;
    harness.sink.flush().expect("the batch commits");

    let (status, summary) = harness.get("/v1/stats/summary").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(summary["requests"], 1);
    assert!(summary["tokens_in"].as_i64().unwrap() > summary["tokens_out"].as_i64().unwrap());
    assert!(summary["saved_gross"].as_i64().unwrap() > 0);
    assert_eq!(summary["retrievals"], 1);
    assert_eq!(summary["retrieval_hits"], 1);
    assert!(
        summary["retrieved_tokens"].as_i64().unwrap() > 0,
        "the debit is reported beside the credit"
    );

    let (status, histogram) = harness.get("/v1/stats/histogram?bucket=1h").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(histogram["bucket"], "hour");
    assert_eq!(histogram["rows"].as_array().unwrap().len(), 1);

    let (status, by_type) = harness.get("/v1/stats/by_type").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!by_type["types"].as_array().unwrap().is_empty());

    let (status, retrievals) = harness.get("/v1/stats/retrievals").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retrievals["hits"], 1);
    assert_eq!(retrievals["top_refs"][0]["reference"], handle);

    let (status, request) = harness
        .get("/v1/stats/requests?request_id=req-report-1")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(request["request_id"], "req-report-1");
    assert_eq!(request["compressions"], 1);
    assert_eq!(request["retrieval_hits"], 1);

    let (status, store) = harness.get("/v1/stats/store").await;
    assert_eq!(status, StatusCode::OK);
    assert!(store["live_refs"].as_u64().unwrap() > 0);

    let (status, missing) = harness
        .get("/v1/stats/requests?request_id=never-happened")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["error"]["code"], "not_found");
}

#[tokio::test]
async fn an_unknown_query_parameter_is_refused_rather_than_ignored() {
    let harness = Harness::with_stats();
    let (status, body) = harness.get("/v1/stats/summary?tenantt=team-a").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_request");

    let (status, _) = harness.get("/v1/stats/histogram?bucket=1w").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_report_from_a_deployment_with_statistics_off_says_so() {
    let harness = Harness::memory();
    let (status, body) = harness.get("/v1/stats/summary").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled")
    );
}

#[tokio::test]
async fn the_stats_writer_is_shut_down_cleanly() {
    // Not a behaviour of the server, but the harness owns a writer thread and a
    // test that leaks one leaks a file handle into every later test.
    let mut harness = Harness::with_stats();
    harness.get("/v1/stats/summary").await;
    if let Some(handle) = harness.stats.take() {
        handle.shutdown().expect("the writer stops cleanly");
    }
}

#[tokio::test]
async fn the_live_view_reports_a_compression_moments_after_it_happened() {
    let harness = Harness::with_stats();
    let (status, _) = harness
        .post(
            "/v1/compress/raw",
            json!({"content": log_payload(400), "request_id": "live-1"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    harness.sink.flush().expect("the batch commits");

    let (status, live) = harness.get("/v1/stats/live?window=15m&recent=5").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live["window"]["label"], "15m");
    assert_eq!(live["server"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(live["server"]["stats_dropped"], 0);
    assert_eq!(live["totals"]["compressions"], 1);
    assert!(live["totals"]["saved_gross"].as_i64().unwrap() > 0);
    assert_eq!(live["recent"][0]["request_id"], "live-1");
    assert_eq!(live["recent"][0]["surface"], "api");
    assert_eq!(live["rates"].as_array().unwrap().len(), 3);
    assert!(!live["timeline"].as_array().unwrap().is_empty());
    for section in [
        "upstream",
        "by_provider",
        "by_model",
        "by_type",
        "skipped_by_reason",
        "retrievals",
    ] {
        assert!(
            !live[section].is_null(),
            "{section} is part of the snapshot"
        );
    }
    // the versioned alias, as for every other reporting route
    let (status, _) = harness.get("/v2/stats/live").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_live_query_it_cannot_honour_is_refused() {
    let harness = Harness::with_stats();
    for query in [
        "window=2w",
        "window=91d",
        "recent=500",
        "format=xml",
        "refresh=0",
        "colour=red",
    ] {
        let (status, body) = harness.get(&format!("/v1/stats/live?{query}")).await;
        assert!(status.is_client_error(), "{query} answered {status}");
        assert!(body["error"]["message"].is_string(), "{query} says why");
    }
}

#[tokio::test]
async fn live_statistics_on_a_deployment_with_statistics_off_say_so() {
    let harness = Harness::memory();
    let (status, body) = harness.get("/v1/stats/live").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(text(&body["error"]["message"]).contains("disabled"));
}

// Historical analysis must preserve credits/debits without multiplying them
// when multiple events share a request, and must never join another tenant.
#[tokio::test]
async fn analysis_joins_events_and_preserves_fixed_window_accounting() {
    use kompressor_engine::types::Mode;
    use kompressor_stats::{Event, OptimizationEvent, RetrievalEvent, Surface};
    let harness = Harness::with_stats();
    let t = now_ms() - 60_000;
    let req = format!("req-{t}-false");
    harness.sink.send(proxied_turn(t, "", 1000, 2000, false));
    harness.sink.send(proxied_turn(t + 1, "", 3000, 0, true));
    for (tenant, outcome, saved) in [
        ("", "compressed", 600),
        ("", "compressed", 100),
        ("", "discarded", 900),
        ("other", "compressed", 9999),
    ] {
        let mut e = OptimizationEvent::new(t, tenant, &req, Surface::Proxy, Mode::Recoverable);
        e.tokens_in = saved + 100;
        e.tokens_out = 100;
        e.messages_total = 2;
        e.messages_skipped = 1;
        e.outcome = Some(outcome.into());
        e.skipped_by_reason.insert("frozen".into(), 1);
        e.skipped_tokens_by_reason.insert("frozen".into(), 500);
        harness.sink.send(Event::Optimization(e));
    }
    for (request, found, withheld, returned) in [
        (Some(req.clone()), true, false, 800),
        (Some(req.clone()), true, false, 200),
        (Some(req.clone()), false, true, 999),
        (None, true, false, 50),
    ] {
        harness.sink.send(Event::Retrieval(RetrievalEvent {
            context: None,
            time_ms: t,
            tenant: "".into(),
            request_id: request,
            surface: Surface::Proxy,
            reference: "k_AbC123dEf456".into(),
            found,
            expired: false,
            ranged: false,
            fragment_bytes: 4000,
            fragment_chars: 4000,
            fragment_tokens: 1000,
            returned_chars: returned * 4,
            returned_tokens: returned as u32,
            withheld,
            range_status: None,
        }));
    }
    // Exclusive end: this row must not enter this report.
    harness.sink.send(proxied_turn(t + 2, "", 0, 9000, false));
    harness.sink.flush().unwrap();
    let route = format!(
        "/v1/stats/analysis?from={t}&to={}&conversation=0123456789abcdef",
        t + 2
    );
    let (status, data) = harness.get(&route).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let r = &data["report"];
    let c = &r["conversations"][0];
    assert_eq!(r["conversations"].as_array().unwrap().len(), 1);
    assert_eq!(c["client_turns"], 1);
    assert_eq!(c["pings"], 1);
    assert_eq!(c["saved_gross"], 700);
    assert_eq!(c["retrieved_tokens"], 1000);
    assert_eq!(c["saved_net"], -300);
    assert_eq!(c["latency_samples"], 1);
    assert_eq!(r["unattributed"]["retrieved_tokens"], 50);
    assert_eq!(r["skips"][0]["tokens"], 1500);
    assert_eq!(r["turns_total"], 2);
    assert_eq!(r["turns"][0]["references"][0], "k_AbC123dEf456");
    assert_eq!(r["turns"][0]["cache"]["kind"], "first");
    assert_eq!(r["usage"]["requests"], 2);
    assert_eq!(r["ping_usage"]["requests"], 1);
    assert_eq!(data["stats_dropped"], 0);
    let (status, cache) = harness
        .get(&format!(
            "/v1/stats/cache?from={t}&to={}&conversation=0123456789abcdef",
            t + 2
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache["from_ms"], t);
    assert_eq!(cache["to_ms"], t + 2);
    assert_eq!(cache["totals"]["requests"], 2);
}

#[tokio::test]
async fn analysis_routes_validate_scope_dates_and_formats() {
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::stats_listener_router);
    for path in [
        "/v1/stats/analysis?format=json",
        "/v2/stats/analysis?format=json",
    ] {
        assert_eq!(harness.get(path).await.0, StatusCode::UNAUTHORIZED);
        let (status, body, _) = harness
            .get_with(path, &[("x-kompressor-key", "sk-alpha")])
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["report"]["tenant"], "team-a");
        assert_eq!(body["report"]["conversations"], json!([]));
    }
    let (status, _, _) = harness
        .get_with(
            "/v1/stats/analysis?tenant=team-b",
            &[("x-kompressor-key", "sk-alpha")],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for query in [
        "from=20&to=10",
        "from=-1&to=10",
        "from=0&to=999999999999",
        "conversation=bad",
        "format=csv",
        "unexpected=1",
    ] {
        assert_eq!(
            harness.get(&format!("/v1/stats/analysis?{query}")).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}"
        );
    }
    for path in [
        "/analysis",
        "/v1/stats/analysis?format=html",
        "/v2/stats/analysis?format=html",
    ] {
        let (status, page) = harness.get(path).await;
        assert_eq!(status, StatusCode::OK);
        assert!(text(&page).contains("Conversation efficiency"));
        assert!(text(&page).contains("x-kompressor-key"));
    }
    for query in ["from=0", "from=10&to=1", "from=0&to=999999999999"] {
        assert_eq!(
            harness.get(&format!("/v1/stats/cache?{query}")).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
async fn analysis_turn_limit_keeps_the_latest_turns_in_time_order() {
    let harness = Harness::with_stats();
    let t = now_ms() - 10_000;
    for i in 0..2002 {
        harness.sink.send(proxied_turn(t + i, "", 3000, 0, false));
    }
    harness.sink.flush().unwrap();
    let (status, body) = harness
        .get(&format!(
            "/v1/stats/analysis?from={t}&to={}&conversation=0123456789abcdef",
            t + 2002
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let r = &body["report"];
    assert_eq!(r["turns_total"], 2002);
    assert_eq!(r["turns_truncated"], true);
    assert_eq!(r["turns"].as_array().unwrap().len(), 2000);
    assert_eq!(r["turns"][0]["time_ms"], t + 2);
    assert_eq!(r["turns"][1999]["time_ms"], t + 2001);
    assert_eq!(r["conversations"][0]["client_turns"], 2002);
}

fn sorted(mut keys: Vec<&str>) -> Vec<&str> {
    keys.sort_unstable();
    keys
}

fn has_keys(value: &Value, expected: &[&str], what: &str) {
    for key in expected {
        assert!(
            value.get(key).is_some(),
            "{what} is missing {key:?}: has {:?}",
            keys(value)
        );
    }
}

#[tokio::test]
async fn every_stats_route_answers_automation_with_json_whatever_it_accepts() {
    let harness = Harness::with_stats();
    let (from, to) = seeded(&harness, "", &[]).await;
    for version in ["v1", "v2"] {
        for path in stats_routes(version, from, to) {
            for accept in [None, Some("*/*"), Some("application/json")] {
                let headers: Vec<(&str, &str)> =
                    accept.map(|a| vec![("accept", a)]).unwrap_or_default();
                let (status, content_type, disposition, body) =
                    get_raw(&harness, &path, &headers).await;
                assert_eq!(status, StatusCode::OK, "{path} {accept:?}: {body}");
                assert_eq!(content_type, "application/json", "{path} {accept:?}");
                assert!(disposition.is_empty(), "{path}: JSON is not a download");
                let value: Value = serde_json::from_str(&body).expect("JSON");
                assert!(value.is_object(), "{path}: one object");
            }
        }
    }
    // And `?format=json` wins over a browser's Accept on every dashboard route.
    let browser = [("accept", "text/html,application/xhtml+xml,*/*;q=0.8")];
    for path in &stats_routes("v1", from, to)[6..] {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (status, content_type, _, body) =
            get_raw(&harness, &format!("{path}{sep}format=json"), &browser).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(content_type, "application/json", "{path}");
    }
}

#[tokio::test]
async fn the_live_json_keeps_its_contract() {
    let harness = Harness::with_stats();
    seeded(&harness, "", &[]).await;
    let (status, live) = harness.get("/v1/stats/live?window=15m&recent=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        keys(&live),
        sorted(vec![
            "generated_at_ms",
            "server",
            "window",
            "tenant",
            "from_ms",
            "to_ms",
            "bucket_ms",
            "totals",
            "rates",
            "timeline",
            "upstream",
            "by_provider",
            "by_model",
            "by_type",
            "skipped_by_reason",
            "retrievals",
            "recent",
        ])
    );
    assert_eq!(
        keys(&live["server"]),
        sorted(vec![
            "version",
            "started_at_ms",
            "uptime_s",
            "mode",
            "proxy_enabled",
            "stats_dropped",
            "inflight_limit",
            "inflight_free",
        ])
    );
    assert_eq!(
        keys(&live["window"]),
        sorted(vec!["label", "from_ms", "to_ms", "bucket_ms"])
    );
    let window = &live["window"];
    assert_eq!(window["label"], "15m");
    assert_eq!(
        window["to_ms"].as_i64().unwrap() - window["from_ms"].as_i64().unwrap(),
        15 * 60_000
    );
    assert_eq!(window["bucket_ms"], live["bucket_ms"]);
    assert!(live["generated_at_ms"].as_i64().unwrap() >= window["to_ms"].as_i64().unwrap());
    assert_eq!(
        live["recent"].as_array().unwrap().len(),
        1,
        "recent=1 is honoured"
    );
    assert_eq!(live["totals"]["compressions"], 1);
    for list in [
        "rates",
        "timeline",
        "by_provider",
        "by_model",
        "by_type",
        "skipped_by_reason",
    ] {
        assert!(live[list].is_array(), "{list} is a list");
    }
    let (_, none) = harness.get("/v1/stats/live?recent=0").await;
    assert_eq!(none["recent"], json!([]));
    assert_eq!(none["window"]["label"], "1h", "the default window");
}

#[tokio::test]
async fn the_cache_json_keeps_its_contract() {
    let harness = Harness::with_stats();
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let (from, to) = seeded(&harness, &tenant, &[]).await;
    let report_keys = [
        "tenant",
        "from_ms",
        "to_ms",
        "bucket_ms",
        "rows",
        "truncated",
        "totals",
        "clients",
        "pings",
        "losses",
        "keep_warm",
        "gaps",
        "timeline",
        "by_model",
        "conversations",
        "conversations_total",
        "unattributed",
        "turns",
    ];
    let (status, report) = harness.get("/v1/stats/cache?window=2h").await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = vec!["generated_at_ms", "window"];
    expected.extend(report_keys);
    assert_eq!(keys(&report), sorted(expected));
    assert_eq!(report["window"], "2h");
    assert_eq!(report["rows"], 2);
    assert_eq!(report["truncated"], false);
    assert!(report["turns"].is_null(), "no conversation named");
    for list in ["gaps", "timeline", "by_model", "conversations"] {
        assert!(report[list].is_array(), "{list} is a list");
    }

    // A fixed range is reported as one, with exactly the bounds asked for.
    let (status, fixed) = harness
        .get(&format!(
            "/v1/stats/cache?from={from}&to={to}&conversation=0123456789abcdef&conversations=0"
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{fixed}");
    assert_eq!(fixed["window"], "fixed range");
    assert_eq!(fixed["from_ms"], from);
    assert_eq!(fixed["to_ms"], to);
    assert_eq!(
        fixed["conversations"],
        json!([]),
        "conversations=0 is honoured"
    );
    assert_eq!(fixed["conversations_total"], 1);
    assert_eq!(fixed["turns"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn the_analysis_json_keeps_its_contract() {
    let harness = Harness::with_stats();
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let (from, to) = seeded(&harness, &tenant, &[]).await;

    let (status, overview) = harness
        .get(&format!("/v1/stats/analysis?from={from}&to={to}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(
        keys(&overview),
        sorted(vec!["report", "stats_dropped", "retention_days"])
    );
    let report = &overview["report"];
    assert_eq!(
        keys(report),
        sorted(vec![
            "tenant",
            "from_ms",
            "to_ms",
            "conversations",
            "unattributed",
            "outcomes",
            "skips",
            "breakdowns",
            "turns",
            "turns_total",
            "turns_truncated",
            "cache_truncated",
            "usage",
            "ping_usage",
            "raw_available_from_ms",
        ])
    );
    assert_eq!(report["from_ms"], from);
    assert_eq!(report["to_ms"], to);
    assert!(
        report["turns"].is_null(),
        "turns only for a named conversation"
    );

    let scope = ["tenant", "from_ms", "to_ms", "stats_dropped"];
    let (status, retrievals) = harness
        .get(&format!(
            "/v1/stats/analysis/retrievals?from={from}&to={to}"
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{retrievals}");
    has_keys(&retrievals, &scope, "retrievals");
    has_keys(
        &retrievals,
        &[
            "attempts",
            "hits",
            "missing",
            "expired",
            "withheld",
            "ranged_tokens",
            "full_tokens",
            "saved_gross",
            "retrieved_tokens",
            "debit_to_gross",
            "requests",
            "requests_total",
            "repeated_refs",
            "repeated_refs_total",
            "rounds",
            "raw_only",
        ],
        "retrievals",
    );
    assert_eq!(retrievals["hits"], 1);
    assert_eq!(retrievals["from_ms"], from);

    let (status, latency) = harness
        .get(&format!("/v1/stats/analysis/latency?from={from}&to={to}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{latency}");
    has_keys(&latency, &scope, "latency");
    has_keys(
        &latency,
        &[
            "requests",
            "rows_total",
            "truncated",
            "errors",
            "with_timing",
            "total",
            "groups",
            "slowest",
            "errors_over_time",
            "raw_only",
        ],
        "latency",
    );
    has_keys(
        &latency["total"],
        &["samples", "mean", "p50", "p95", "p99", "max"],
        "a distribution",
    );
    assert_eq!(latency["requests"], 2);

    let (status, compare) = harness
        .get(&format!("/v1/stats/analysis/compare?from={from}&to={to}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{compare}");
    has_keys(&compare, &scope, "compare");
    has_keys(
        &compare,
        &["current", "baseline", "changes", "output_shaping"],
        "compare",
    );
    has_keys(
        &compare["output_shaping"],
        &[
            "arms",
            "output_per_turn_change",
            "turns_per_conversation_change",
        ],
        "output shaping",
    );
    assert_eq!(
        compare["output_shaping"]["arms"],
        serde_json::json!([]),
        "no row here is in the experiment"
    );
    for side in ["current", "baseline"] {
        has_keys(
            &compare[side],
            &[
                "from_ms",
                "to_ms",
                "metrics",
                "conversations",
                "net_reduction",
            ],
            side,
        );
    }
    assert_eq!(compare["current"]["from_ms"], from);
    assert_eq!(compare["baseline"]["to_ms"], from, "the window just before");
    assert_eq!(
        compare["baseline"]["from_ms"].as_i64().unwrap(),
        from - (to - from)
    );
    assert!(compare["changes"].is_object());
}

#[tokio::test]
async fn the_reports_agree_with_one_another_over_the_same_range() {
    let harness = Harness::with_stats();
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let (from, to) = seeded(&harness, &tenant, &[]).await;
    let (_, cache) = harness
        .get(&format!("/v1/stats/cache?from={from}&to={to}"))
        .await;
    let (_, analysis) = harness
        .get(&format!("/v1/stats/analysis?from={from}&to={to}"))
        .await;
    let (_, live) = harness.get("/v1/stats/live?window=15m").await;
    let (_, summary) = harness.get("/v1/stats/summary").await;
    assert_eq!(cache["totals"]["requests"], 2);
    assert_eq!(
        analysis["report"]["usage"]["requests"],
        cache["totals"]["requests"]
    );
    assert_eq!(live["totals"]["compressions"], summary["requests"]);
    assert_eq!(live["tenant"], cache["tenant"]);
    assert_eq!(analysis["report"]["tenant"], cache["tenant"]);
}

#[tokio::test]
async fn every_stats_route_says_so_when_statistics_are_off() {
    let harness = Harness::memory();
    for path in stats_routes("v1", 1, 2) {
        if path.starts_with("/v1/stats/store") {
            // The ref store's own figures need no statistics database.
            let (status, store) = harness.get(&path).await;
            assert_eq!(status, StatusCode::OK);
            assert!(store["live_refs"].is_u64());
            continue;
        }
        let (status, body) = harness.get(&path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(
            text(&body["error"]["message"]).contains("disabled"),
            "{path}: {body}"
        );
    }
}

#[tokio::test]
async fn every_stats_route_refuses_what_it_cannot_honour_in_the_error_envelope() {
    let harness = Harness::with_stats();
    for path in stats_routes("v1", 10, 20) {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (status, body) = harness.get(&format!("{path}{sep}nonsense=1")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert_eq!(body["error"]["code"], "invalid_request", "{path}");
        assert!(body["error"]["message"].is_string(), "{path} says why");
    }
    for path in [
        "/v1/stats/analysis/retrievals?format=html",
        "/v1/stats/analysis/latency?format=html",
        "/v1/stats/analysis/compare?format=html",
    ] {
        let (status, body) = harness.get(path).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert!(text(&body["error"]["message"]).contains("diagnostics serve JSON"));
    }
    for path in [
        "/v1/stats/live?format=csv",
        "/v1/stats/cache?format=csv",
        "/v1/stats/analysis?format=csv",
    ] {
        let (status, body) = harness.get(path).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert!(text(&body["error"]["message"]).contains("json, jsonl or html"));
    }
    // Statistics listener: the same JSON routes, the same answers.
    let listener = Harness::with_stats_and(|_| {}, kompressor_server::stats_listener_router);
    for path in [
        "/v1/stats/live",
        "/v1/stats/cache",
        "/v1/stats/analysis",
        "/v2/stats/analysis/latency",
    ] {
        let (status, content_type, _, body) = get_raw(&listener, path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(content_type, "application/json", "{path}");
    }
}

// ---------------------------------------------------------------------------
// the three gate measurements
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_gate_measurements_answer_with_a_number_and_the_query_behind_it() {
    let harness = Harness::with_stats();
    let (status, empty) = harness.get("/v1/stats/restarts").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["available"], true);
    assert!(text(&empty["query"]).contains("process_starts"));
    let tenant = text(&empty["tenant"]);

    const MIN: i64 = 60_000;
    let start = now_ms() - 30 * MIN;
    let mut turn_with_rounds = proxied_turn(start + MIN, &tenant, 40_000, 0, false);
    let request_id = match &mut turn_with_rounds {
        kompressor_stats::Event::ProxyRequest(row) => {
            row.retrieve_rounds = 1;
            row.request_id.clone()
        }
        _ => unreachable!(),
    };
    for event in [
        kompressor_stats::Event::ProcessStart(kompressor_stats::ProcessStartEvent {
            time_ms: start,
            version: "test".into(),
            pid: None,
            surfaces: "proxy".into(),
        }),
        proxied_turn(start - MIN, &tenant, 0, 40_000, false),
        turn_with_rounds,
        kompressor_stats::Event::RetrieveRounds(kompressor_stats::RetrieveRoundsEvent {
            time_ms: start + MIN,
            tenant: tenant.clone(),
            request_id: request_id.clone(),
            rounds: [(0, 20_000), (1, 20_000)]
                .into_iter()
                .map(|(round, read)| kompressor_stats::RoundUsage {
                    round,
                    input_tokens: Some(8),
                    cache_read_tokens: Some(read),
                    cache_write_tokens: Some(0),
                    output_tokens: Some(10),
                })
                .collect(),
        }),
        kompressor_stats::Event::Elisions(kompressor_stats::ElisionsEvent {
            time_ms: start + MIN,
            tenant: tenant.clone(),
            request_id: request_id.clone(),
            refs: vec![
                kompressor_stats::Elided {
                    reference: "k_aaaaaaaaaaaa".into(),
                    kind: "log".into(),
                    bytes: 2_000,
                },
                kompressor_stats::Elided {
                    reference: "k_bbbbbbbbbbbb".into(),
                    kind: "log".into(),
                    bytes: 2_000,
                },
            ],
        }),
        kompressor_stats::Event::Retrieval(kompressor_stats::RetrievalEvent {
            context: None,
            time_ms: start + MIN,
            tenant: tenant.clone(),
            request_id: Some(request_id.clone()),
            surface: kompressor_stats::Surface::Proxy,
            reference: "k_aaaaaaaaaaaa".into(),
            found: true,
            expired: false,
            ranged: false,
            fragment_bytes: 2_000,
            fragment_chars: 2_000,
            fragment_tokens: 500,
            returned_chars: 2_000,
            returned_tokens: 500,
            withheld: false,
            range_status: None,
        }),
    ] {
        harness.sink.send(event);
    }
    harness.sink.flush().expect("the batch commits");

    let (status, restarts) = harness.get("/v1/stats/restarts?window=2h").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restarts["starts"][0]["conversations_across"], 1);
    assert_eq!(restarts["totals"]["read_after"], 40_000);
    assert_eq!(restarts["totals"]["read_share"], 1.0);

    let (status, rounds) = harness.get("/v2/stats/retrieve-rounds?window=2h").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rounds["totals"]["extra_rounds_measured"], 1);
    assert_eq!(rounds["totals"]["cache_read_per_extra_round"], 20_000.0);
    assert!(text(&rounds["query"]).contains("retrieve_round_usage"));

    let (status, fetch) = harness.get("/v1/stats/fetch-probability?window=2h").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (fetch["elisions"].as_u64(), fetch["fetched"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(fetch["probability"], 0.5);
    assert!(text(&fetch["query"]).contains("elisions"));

    // An experiment nothing was recorded under sees none of it.
    let (_, other) = harness
        .get("/v1/stats/fetch-probability?window=2h&experiment_id=t9")
        .await;
    assert_eq!(other["elisions"], 0);
    assert_eq!(other["experiment_id"], "t9");

    for query in ["window=2w", "from=5", "colour=red"] {
        let (status, _) = harness.get(&format!("/v1/stats/restarts?{query}")).await;
        assert!(status.is_client_error(), "{query} answered {status}");
    }
    let harness = Harness::memory();
    let (status, _) = harness.get("/v1/stats/retrieve-rounds").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "statistics are off");
}
