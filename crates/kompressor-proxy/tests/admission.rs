//! What bounds the proxy's engine work, and what a slow fragment store can and
//! cannot do to the requests around it.
//!
//! Both halves come from the 2026-11-11 review. F1: the compression deadline
//! covered the computation only, and the SQLite write that retains fragments
//! ran afterwards on the async worker — a store behind its busy timeout held
//! that worker, every unrelated stream on it, and the timers meant to bound
//! it. F2: every request spawned its own blocking task with no admission at
//! all, and a timed-out task is not cancelled, so a burst queued and ran
//! without limit after every caller had already fallen open.
//!
//! The store here is the instrument: a [`MemoryRefStore`] whose writes can be
//! made to stall, and which counts how many writes are in flight at once.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use kompressor_engine::refs::RefId;
use kompressor_proxy::failopen::Stage;
use kompressor_stats::events::{Event, OptimizationEvent};
use kompressor_store::memory::MemoryRefStore;
use kompressor_store::types::{Lookup, PutMeta, RefStore, StoreError, StoreStats, Tenant};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

use support::{Harness, chat_body, log_payload};

/// A store whose writes take `delay` while `slow` is set.
#[derive(Default)]
struct StallingStore {
    inner: MemoryRefStore,
    slow: AtomicBool,
    delay_ms: AtomicUsize,
    writes: AtomicUsize,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
}

impl StallingStore {
    fn stalling(delay: Duration) -> Arc<StallingStore> {
        let store = StallingStore::default();
        store.slow.store(true, Ordering::SeqCst);
        store
            .delay_ms
            .store(delay.as_millis() as usize, Ordering::SeqCst);
        Arc::new(store)
    }
}

impl RefStore for StallingStore {
    fn put_many(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
        meta: &PutMeta,
    ) -> Result<(), StoreError> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        if self.slow.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(
                self.delay_ms.load(Ordering::SeqCst) as u64
            ));
        }
        let result = self.inner.put_many(tenant, refs, meta);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        result
    }

    fn get(&self, tenant: &Tenant, id: &RefId, touch: bool) -> Result<Lookup, StoreError> {
        self.inner.get(tenant, id, touch)
    }

    fn touch_many(&self, tenant: &Tenant, ids: &[RefId]) -> Result<usize, StoreError> {
        self.inner.touch_many(tenant, ids)
    }

    fn purge_expired(&self, now: u64) -> Result<u64, StoreError> {
        self.inner.purge_expired(now)
    }

    fn stats(&self) -> Result<StoreStats, StoreError> {
        self.inner.stats()
    }

    fn stats_for(&self, tenant: &Tenant) -> Result<StoreStats, StoreError> {
        self.inner.stats_for(tenant)
    }
}

async fn answering(harness: &Harness) {
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-5",
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}
        })))
        .mount(&harness.server)
        .await;
}

/// Whether the tool result the provider received is the one the client sent.
fn forwarded_whole(upstream: &str, payload: &str) -> bool {
    let value: serde_json::Value = serde_json::from_str(upstream).expect("JSON upstream");
    value["messages"][3]["content"] == payload
}

/// The optimization rows filed since this was last asked.
fn filed(harness: &Harness) -> Vec<OptimizationEvent> {
    harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            Event::Optimization(event) => Some(event),
            _ => None,
        })
        .collect()
}

/// A store that stalls costs the request its saving, never its latency, and
/// never anyone else's.
///
/// Single-threaded runtime on purpose: it is the deployment where a blocking
/// call on the async side stops *everything*. Before the fix the 1.5 s store
/// write ran on this one thread after the computation finished in time, so the
/// compressed request took 1.5 s and the unrelated small request queued behind
/// it — the timer it sleeps on could not even fire.
#[tokio::test(flavor = "current_thread")]
async fn a_stalled_store_falls_the_request_open_instead_of_stalling_the_runtime() {
    let store = StallingStore::stalling(Duration::from_millis(1_500));
    let harness = Harness::with_store(
        |config| config.proxy.compress_timeout = Duration::from_millis(300),
        store.clone(),
    )
    .await;
    answering(&harness).await;

    let payload = log_payload(400);
    let big = chat_body(&payload);
    let small = chat_body("a short tool result, well under the size gate");

    let started = Instant::now();
    let compressed = async {
        let reply = harness.post("/v1/chat/completions", &big).await;
        (reply.status, started.elapsed())
    };
    let unrelated = async {
        // Starts once the compression is under way, so it overlaps the write.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let began = Instant::now();
        let reply = harness.post("/v1/chat/completions", &small).await;
        (reply.status, began.elapsed())
    };
    let ((status, compressed_took), (unrelated_status, unrelated_took)) =
        tokio::join!(compressed, unrelated);

    assert_eq!((status.as_u16(), unrelated_status.as_u16()), (200, 200));
    assert!(
        compressed_took < Duration::from_millis(1_000),
        "the deadline bounds the store write too: {compressed_took:?}"
    );
    assert!(
        unrelated_took < Duration::from_millis(500),
        "an unrelated request waited on someone else's store write: {unrelated_took:?}"
    );
    assert_eq!(harness.failopen.count(Stage::Compress), 1);
    let bodies = harness.upstream_bodies().await;
    assert!(
        bodies.iter().any(|body| forwarded_whole(body, &payload)),
        "the timed-out request went upstream as it arrived"
    );

    // The abandoned task still finishes its write; what it must not do is
    // file a saving for an output that was never forwarded.
    tokio::time::sleep(Duration::from_millis(1_700)).await;
    assert!(
        store.writes.load(Ordering::SeqCst) >= 1,
        "the store was reached"
    );
    let filed = filed(&harness);
    assert_eq!(filed.len(), 1, "the timeout is filed, once");
    assert_eq!(filed[0].outcome.as_deref(), Some("timed_out"));
    assert_eq!(
        (filed[0].tokens_out, filed[0].messages_compressed),
        (filed[0].tokens_in, 0),
        "an abandoned result recorded a saving"
    );
    assert!(
        filed[0].tokens_in > 0 && filed[0].engine_ms >= 300.0,
        "how much was left alone, and how long it was waited for"
    );
}

/// Two turns of one Claude conversation, the second carrying the first's
/// history. `opening` tells conversations apart.
fn claude_turn(opening: &str, n: usize) -> serde_json::Value {
    let mut messages = vec![json!({"role": "user", "content": opening})];
    for i in 0..n {
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": format!("toolu_{i}"), "name": "read_file",
             "input": {"path": format!("/var/log/app{i}.log")}}
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": format!("toolu_{i}"),
             "content": log_payload(300 + i)}
        ]}));
    }
    json!({"model": "claude-sonnet-4-5", "max_tokens": 1024, "messages": messages})
}

/// A conversation the provider holds in its compressed form is worth waiting
/// for: forwarding the original would write the whole history to its cache
/// again. One that has sent nothing compressed has nothing to lose, and keeps
/// the short deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_cached_compressed_is_given_longer_than_a_new_one() {
    let store = StallingStore::stalling(Duration::from_millis(1_500));
    store.slow.store(false, Ordering::SeqCst);
    let harness = Harness::with_store(
        |config| {
            config.proxy.compress_timeout = Duration::from_millis(1_000);
            config.proxy.compress_timeout_cached = Duration::from_secs(20);
        },
        store.clone(),
    )
    .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "model": "claude-sonnet-4-5", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 10, "output_tokens": 1,
                      "cache_read_input_tokens": 0, "cache_creation_input_tokens": 5000}
        })))
        .mount(&harness.server)
        .await;
    let outcomes = || -> Vec<String> {
        filed(&harness)
            .into_iter()
            .filter_map(|event| event.outcome)
            .collect()
    };

    harness
        .post("/v1/messages", &claude_turn("What failed?", 1))
        .await;
    assert_eq!(outcomes(), ["compressed"]);

    // From here on every compression outlasts the short deadline.
    store.slow.store(true, Ordering::SeqCst);
    harness
        .post("/v1/messages", &claude_turn("What failed?", 2))
        .await;
    assert_eq!(outcomes(), ["compressed"], "the cached conversation");
    assert_eq!(harness.failopen.count(Stage::Compress), 0);
    assert_eq!(harness.failopen.count(Stage::AfterCompressed), 0);

    harness
        .post("/v1/messages", &claude_turn("Summarise this log.", 1))
        .await;
    assert_eq!(outcomes(), ["timed_out"], "the new conversation");
    assert_eq!(harness.failopen.count(Stage::Compress), 1);
    assert_eq!(harness.failopen.count(Stage::AfterCompressed), 0);
}

/// The original in place of what earlier turns sent is a changed history: a
/// thinking block signed behind the compressed one no longer stands behind it,
/// and neither does one signed on that turn once the next is compressed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_changes_what_a_thinking_block_is_bound_to() {
    let store = StallingStore::stalling(Duration::from_millis(1_500));
    store.slow.store(false, Ordering::SeqCst);
    let harness = Harness::with_store(
        |config| {
            config.proxy.compress_timeout = Duration::from_millis(1_000);
            config.proxy.compress_timeout_cached = Duration::from_millis(1_000);
            config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
        },
        store.clone(),
    )
    .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 10, "output_tokens": 1,
                      "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 50}
        })))
        .mount(&harness.server)
        .await;
    let mut causes = Vec::new();
    for (turn, slow) in [(0, false), (1, false), (2, false), (3, true), (4, false)] {
        store.slow.store(slow, Ordering::SeqCst);
        let mut body = claude_turn("What failed?", turn);
        body["model"] = json!("claude-opus-5-6");
        for message in body["messages"].as_array_mut().unwrap() {
            if message["role"] == "assistant" {
                message["content"].as_array_mut().unwrap().insert(
                    0,
                    json!({"type": "thinking", "thinking": "", "signature": "s"}),
                );
            }
        }
        harness.post("/v1/messages", &body).await;
        for row in support::proxy_rows(&harness.events) {
            causes.push(row.prefix.unwrap().thinking_prefix);
        }
    }
    let timeout = Some("timeout".to_string());
    assert_eq!(causes, [None, None, None, timeout.clone(), timeout]);
}

/// The messages the provider received, request by request.
async fn sent(harness: &Harness) -> Vec<Vec<serde_json::Value>> {
    harness
        .upstream_bodies()
        .await
        .iter()
        .map(|body| {
            let body: serde_json::Value = serde_json::from_str(body).expect("JSON upstream");
            body["messages"].as_array().expect("messages").clone()
        })
        .collect()
}

async fn remembering(store: Arc<StallingStore>, memo: bool) -> Harness {
    let harness = Harness::with_store(
        |config| {
            config.proxy.compress_timeout = Duration::from_millis(1_000);
            config.proxy.compress_timeout_cached = Duration::from_millis(1_000);
            config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
            config.proxy.message_memo = memo;
            config.server.max_inflight_compressions = if memo { 1 } else { 4 };
        },
        store,
    )
    .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 10, "output_tokens": 1,
                      "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 50}
        })))
        .mount(&harness.server)
        .await;
    harness
}

/// `proxy.message_memo`: a turn out of time still sends the history as it was
/// cached, and the turns after it send what it sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_memo_a_timeout_loses_only_its_own_turn() {
    for memo in [false, true] {
        let store = StallingStore::stalling(Duration::from_millis(1_500));
        let harness = remembering(store.clone(), memo).await;
        for (turn, slow) in [(1, false), (2, false), (3, true), (4, false), (5, false)] {
            store.slow.store(slow, Ordering::SeqCst);
            harness
                .post("/v1/messages", &claude_turn("What failed?", turn))
                .await;
        }
        let sent = sent(&harness).await;
        let grew = |turn: usize| sent[turn].starts_with(&sent[turn - 1]);
        let tail = |turn: usize| sent[turn].last().unwrap()["content"][0]["content"].clone();
        assert_eq!(tail(2), log_payload(302), "its own turn went whole");
        assert!(grew(1) && grew(4), "nothing happened there");
        // Without it, the timeout breaks the prefix, and so does the turn
        // that compresses the history again.
        assert_eq!((grew(2), grew(3)), (memo, memo));
        let outcomes: Vec<_> = filed(&harness)
            .into_iter()
            .map(|event| (event.outcome.unwrap(), event.messages_compressed))
            .collect();
        assert_eq!(outcomes[2], ("timed_out".to_string(), 2 * u32::from(memo)));
        let counts = harness.state.memos().counts();
        assert_eq!(counts.rescued, u64::from(memo));
        assert_eq!(counts.different, 0);
    }
}

/// A permit that never came free is a timeout like the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_memo_a_saturated_engine_still_sends_the_cached_history() {
    let store = StallingStore::stalling(Duration::from_millis(1_500));
    store.slow.store(false, Ordering::SeqCst);
    let harness = remembering(store.clone(), true).await;
    harness
        .post("/v1/messages", &claude_turn("What failed?", 2))
        .await;
    store.slow.store(true, Ordering::SeqCst);
    let (other, next) = (
        claude_turn("Something else.", 1),
        claude_turn("What failed?", 3),
    );
    tokio::join!(harness.post("/v1/messages", &other), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        harness.post("/v1/messages", &next).await;
    });
    let sent = sent(&harness).await;
    assert!(sent.last().unwrap().starts_with(&sent[0]));
    assert_eq!(harness.failopen.count(Stage::Admission), 1);
}

/// A handle is only sent again while its fragment can be fetched.
#[tokio::test]
async fn a_swept_fragment_is_compressed_again_and_not_remembered() {
    let store = StallingStore::stalling(Duration::ZERO);
    let harness = remembering(store.clone(), true).await;
    harness
        .post("/v1/messages", &claude_turn("What failed?", 2))
        .await;
    let held = || store.stats().unwrap().live_refs;
    let before = held();
    assert!(before > 0);
    store.purge_expired(u64::MAX).unwrap();
    assert_eq!(held(), 0);
    harness
        .post("/v1/messages", &claude_turn("What failed?", 2))
        .await;
    let sent = sent(&harness).await;
    assert_eq!(sent[1], sent[0]);
    assert_eq!(held(), before, "every handle in it can be fetched");
    assert_eq!(harness.state.memos().counts().rescued, 0);
}

/// At the permit limit, a request is forwarded uncompressed rather than
/// queued behind the engine, and says why on its own fail-open stage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saturated_engine_forwards_the_original_instead_of_queueing() {
    let store = StallingStore::stalling(Duration::from_millis(1_000));
    let harness = Harness::with_store(
        |config| {
            config.server.max_inflight_compressions = 1;
            config.proxy.compress_timeout = Duration::from_millis(300);
        },
        store.clone(),
    )
    .await;
    answering(&harness).await;

    let first = log_payload(400);
    let second = log_payload(401);
    let (first_body, second_body) = (chat_body(&first), chat_body(&second));
    let started = Instant::now();
    let (a, b) = tokio::join!(harness.post("/v1/chat/completions", &first_body), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        harness.post("/v1/chat/completions", &second_body).await
    });
    let took = started.elapsed();

    assert_eq!((a.status.as_u16(), b.status.as_u16()), (200, 200));
    assert!(took < Duration::from_millis(900), "nobody queued: {took:?}");
    // The first holds the only permit in its stalled write and times out; the
    // second never gets the permit at all.
    assert_eq!(harness.failopen.count(Stage::Compress), 1);
    assert_eq!(harness.failopen.count(Stage::Admission), 1);
    let bodies = harness.upstream_bodies().await;
    assert!(bodies.iter().any(|body| forwarded_whole(body, &first)));
    assert!(bodies.iter().any(|body| forwarded_whole(body, &second)));

    // The permit comes back when the abandoned work ends — not before, and
    // not never. Once the store is fast again the next request compresses.
    store.slow.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let third = log_payload(402);
    let reply = harness
        .post("/v1/chat/completions", &chat_body(&third))
        .await;
    assert_eq!(reply.status, 200);
    let bodies = harness.upstream_bodies().await;
    assert!(
        !forwarded_whole(bodies.last().expect("a third request"), &third),
        "the engine is usable again once the abandoned work has finished"
    );
    assert_eq!(harness.failopen.count(Stage::Admission), 1);
}

/// However many requests arrive at once, no more than the permit count run
/// the engine together — the store sees at most that many writes in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_never_run_more_engine_work_than_there_are_permits() {
    let store = StallingStore::stalling(Duration::from_millis(150));
    let harness = Harness::with_store(
        |config| {
            config.server.max_inflight_compressions = 2;
            config.proxy.compress_timeout = Duration::from_secs(5);
        },
        store.clone(),
    )
    .await;
    answering(&harness).await;

    // Separate tasks, as separate connections are: polled together on one
    // task, the requests would serialise themselves and prove nothing.
    let tasks: Vec<_> = (0..6)
        .map(|i| {
            let router = harness.router();
            let body = chat_body(&log_payload(400 + i)).to_string();
            tokio::spawn(async move {
                use tower::ServiceExt;
                let request = http::Request::post("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .expect("a request");
                let response = router.oneshot(request).await.expect("the router answers");
                let status = response.status();
                // drain it, as a client would
                http_body_util::BodyExt::collect(response.into_body())
                    .await
                    .expect("a body");
                status
            })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.expect("the request task").as_u16(), 200);
    }
    assert_eq!(
        store.writes.load(Ordering::SeqCst),
        6,
        "every request compressed"
    );
    assert!(
        store.most_in_flight.load(Ordering::SeqCst) <= 2,
        "{} writes ran at once against 2 permits",
        store.most_in_flight.load(Ordering::SeqCst)
    );
    assert_eq!(harness.failopen.count(Stage::Admission), 0);
    assert_eq!(harness.failopen.count(Stage::Compress), 0);
}
