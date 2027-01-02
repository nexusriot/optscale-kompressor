//! `POST /v1/stats/ingest`, and that nothing but the Cursor page can tell.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};

use super::support::{Harness, get_raw, keyed_config, now_ms, proxied_turn, stats_routes};

fn accepting() -> Harness {
    Harness::with_stats_and(
        |c| c.stats.ingest.enabled = true,
        kompressor_server::live::stats_listener_router,
    )
}

fn result(id: i64, t: i64) -> Value {
    json!({"id": id, "t": t, "tool": "Shell", "model": "m", "mode": "recoverable",
           "tokens": [1000, 100], "chars": [4000, 400], "compressed": true, "spilled": false,
           "outcome": "compressed", "engine_ms": 2.0, "type": "log",
           "conv": "00000000000000c0"})
}

fn document(source: &str, results: Vec<Value>) -> Value {
    json!({"v": 1, "agent": "cursor", "source": source, "label": "laptop", "build": "9.9.9",
           "results": results, "turns": [], "retrievals": []})
}

const A: &str = "00000000000000aa";

#[tokio::test]
async fn it_is_off_until_asked_for() {
    let server = Harness::with_stats();
    let (status, _) = server
        .post("/v1/stats/ingest", document(A, vec![result(1, now_ms())]))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn what_is_sent_is_on_the_cursor_page_once() {
    let server = accepting();
    let doc = document(A, vec![result(1, now_ms()), result(2, now_ms())]);
    let (status, answer) = server.post("/v1/stats/ingest", doc.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["accepted"], 2);
    let (_, again) = server.post("/v2/stats/ingest", doc).await;
    assert_eq!(
        (&again["accepted"], &again["duplicate"]),
        (&json!(0), &json!(2))
    );

    let (_, report) = server.get("/v1/stats/cursor?window=1h").await;
    assert_eq!(report["tools"][0]["results"], 2);
    assert_eq!(report["tools"][0]["tokens_removed"], 1800);
    assert_eq!(report["sources"][0]["label"], "laptop");
    let (_, other) = server
        .get("/v1/stats/cursor?window=1h&source=00000000000000bb")
        .await;
    assert_eq!(other["tools"], json!([]));
    let (status, _) = server.get("/v1/stats/cursor?source=%3Cscript%3E").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Every dashboard but Cursor's.
const VIEWS: [&str; 21] = [
    "trends",
    "yield",
    "health",
    "keepwarm",
    "upstream",
    "engine",
    "models",
    "activity",
    "cohorts",
    "prefix",
    "advisor",
    "context-growth",
    "missed-savings",
    "tool-overhead",
    "store-health",
    "quality",
    "cache-loss",
    "traffic",
    "summary",
    "by_type",
    "retrievals",
];

/// The proxy's reports do not move.
#[tokio::test]
async fn no_other_report_changes() {
    let server =
        Harness::with_stats_and(|c| c.stats.ingest.enabled = true, kompressor_server::router);
    let now = now_ms();
    for i in 0..5 {
        server
            .sink
            .send(proxied_turn(now - 60_000 + i, "", 5000, 300, false));
    }
    server.sink.flush().unwrap();
    // A fixed window, and nothing that reads the clock or the file's size.
    let routes: Vec<String> = stats_routes("v1", now - 3_600_000, now + 1)
        .into_iter()
        .chain(
            VIEWS
                .iter()
                .map(|view| format!("/v1/stats/{view}?from={}&to={}", now - 3_600_000, now + 1)),
        )
        .collect();
    let mut before = Vec::new();
    for route in &routes {
        let read = server.get(route).await;
        assert!(
            read.0 == StatusCode::OK || route.contains("request_id="),
            "{route}: {read:?}"
        );
        before.push(read);
    }
    for chunk in 0..20 {
        let rows = (0..500)
            .map(|i| result(chunk * 500 + i, now - 1000))
            .collect();
        let (status, answer) = server.post("/v1/stats/ingest", document(A, rows)).await;
        assert_eq!((status, &answer["accepted"]), (StatusCode::OK, &json!(500)));
    }
    for (route, (status, was)) in routes.iter().zip(before) {
        let (now_status, now_is) = server.get(route).await;
        assert_eq!(now_status, status, "{route}");
        // A trailing window has moved between the reads; its totals have not.
        let (now_is, was) = if route.contains("window=") {
            (now_is["totals"].clone(), was["totals"].clone())
        } else {
            (steady(now_is), steady(was))
        };
        assert_eq!(now_is, was, "{route}");
    }
}

/// A report without what changes between two reads of the same rows.
fn steady(mut value: Value) -> Value {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                // An age, which has grown.
                if map.get("unit").is_some_and(|unit| unit == "ms") {
                    map.remove("value");
                }
                map.retain(|key, _| {
                    ![
                        "request_id",
                        "generated",
                        "uptime",
                        "now",
                        "bytes",
                        "age",
                        "took",
                        "file",
                        "wal",
                    ]
                    .iter()
                    .any(|word| key.contains(word))
                });
                map.values_mut().for_each(walk);
            }
            Value::Array(list) => list.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut value);
    value
}

#[tokio::test]
async fn a_page_of_another_site_cannot_post() {
    let server = accepting();
    let doc = document(A, vec![result(1, now_ms())]);
    let (status, body, _) = server
        .post_with(
            "/v1/stats/ingest",
            doc.clone(),
            &[("sec-fetch-site", "cross-site")],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "cross_site");

    let plain = Request::post("/v1/stats/ingest")
        .header("content-type", "text/plain")
        .body(Body::from(doc.to_string()))
        .unwrap();
    assert_eq!(server.send(plain).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, report) = server.get("/v1/stats/cursor?window=1h").await;
    assert_eq!(report["sources"], json!([]));
}

#[tokio::test]
async fn too_much_and_nonsense_are_refused() {
    let server = accepting();
    let huge = Request::post("/v1/stats/ingest")
        .header("content-type", "application/json")
        .body(Body::from(vec![b' '; 1024 * 1024 + 1]))
        .unwrap();
    assert_eq!(server.send(huge).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = server.post("/v1/stats/ingest", json!({"v": 1})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut late = document(A, vec![result(1, 5), result(2, now_ms())]);
    late["unknown_to_this_build"] = json!(true);
    let (status, answer) = server.post("/v1/stats/ingest", late).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["accepted"], 1);
    assert_eq!(answer["refused"][0]["id"], 1);
}

#[tokio::test]
async fn the_key_decides_the_tenant() {
    let server = Harness::with_stats_and(
        |c| {
            keyed_config(c);
            c.stats.ingest.enabled = true;
        },
        kompressor_server::router,
    );
    let doc = document(A, vec![result(1, now_ms())]);
    for headers in [&[][..], &[("x-kompressor-key", "sk-wrong")][..]] {
        let (status, _, _) = server
            .post_with("/v1/stats/ingest", doc.clone(), headers)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let alpha = [("x-kompressor-key", "sk-alpha")];
    let (status, _, _) = server.post_with("/v1/stats/ingest", doc, &alpha).await;
    assert_eq!(status, StatusCode::OK);
    let seen = |value: Value| value["tools"].as_array().map_or(0, Vec::len);
    let path = "/v1/stats/cursor?window=1h";
    let (_, own, _) = server.get_with(path, &alpha).await;
    let (_, others, _) = server
        .get_with(path, &[("x-kompressor-key", "sk-bravo")])
        .await;
    assert_eq!((seen(own), seen(others)), (1, 0));
}

#[tokio::test]
async fn the_tab_is_offered_only_where_there_can_be_something() {
    for (server, tab) in [(accepting(), true), (Harness::with_stats(), false)] {
        let (_, _, _, page) = get_raw(&server, "/v1/stats/yield?format=html", &[]).await;
        assert!(page.contains(&format!("\"tab\":{tab}")));
    }
}
