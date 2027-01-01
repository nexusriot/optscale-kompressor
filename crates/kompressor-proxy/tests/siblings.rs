//! `proxy.sibling_gate`, end to end: several conversations that start together
//! with one opening, in front of a provider that serves a cache entry only
//! once the response that writes it has begun.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use kompressor_core::config::{Config, SiblingGate};
use serde_json::{Value, json};
use support::{Harness, proxy_rows};
use wiremock::matchers::any;
use wiremock::{Mock, Request, ResponseTemplate};

const MESSAGES: &str = "/v1/messages";
const OPENING: u32 = 5_000;
/// How long the provider thinks before its response begins.
const THINKS: Duration = Duration::from_millis(150);

/// When each opening can be read from.
#[derive(Clone, Default)]
struct Provider {
    readable: Arc<Mutex<HashMap<String, Instant>>>,
    /// The status of every answer but a good one's.
    status: u16,
}

impl Provider {
    async fn mount(self, harness: &Harness) {
        Mock::given(any())
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let opening = format!("{}{}", body["tools"], body["system"][1]["text"]);
                let now = Instant::now();
                let mut readable = self.readable.lock().unwrap();
                let hit = readable.get(&opening).is_some_and(|from| *from <= now);
                readable.entry(opening).or_insert(now + THINKS);
                let (read, wrote) = if hit { (OPENING, 0) } else { (0, OPENING) };
                ResponseTemplate::new(self.status)
                    .set_delay(THINKS)
                    .set_body_json(json!({
                        "id": "msg_1", "type": "message", "role": "assistant",
                        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
                        "usage": {"input_tokens": 9, "output_tokens": 1,
                                  "cache_read_input_tokens": read,
                                  "cache_creation_input_tokens": wrote}
                    }))
            })
            .mount(&harness.server)
            .await;
    }
}

/// The first request of the sub-agent given `task`.
fn agent(task: usize) -> Value {
    json!({
        "model": "claude-opus-5-6", "max_tokens": 64,
        "tools": [{"name": "Bash", "description": "Run a command.",
                   "input_schema": {"type": "object"}}],
        "system": [
            {"type": "text", "text": format!("x-anthropic-billing-header: cch={task}")},
            {"type": "text", "text": "You are a careful agent. ".repeat(900),
             "cache_control": {"type": "ephemeral"}}
        ],
        "messages": [{"role": "user", "content": format!("Look into part {task}.")}]
    })
}

fn gate(gate: SiblingGate, longest: Duration) -> impl FnOnce(&mut Config) {
    move |config| {
        config.proxy.sibling_gate = gate;
        config.proxy.sibling_gate_max_wait = longest;
    }
}

const LONG: Duration = Duration::from_secs(20);

/// Start five agents at once. How many wrote the opening, and how many read it.
async fn five_starts(harness: &Harness) -> (usize, usize) {
    let agents: Vec<Value> = (0..5).map(agent).collect();
    let replies = join_all(agents.iter().map(|body| harness.post(MESSAGES, body))).await;
    let count = |field: &str| {
        replies
            .iter()
            .filter(|reply| reply.json()["usage"][field] == OPENING)
            .count()
    };
    (
        count("cache_creation_input_tokens"),
        count("cache_read_input_tokens"),
    )
}

#[tokio::test]
async fn five_parallel_starts_write_the_opening_once_and_four_read_it() {
    let harness = Harness::with(gate(SiblingGate::On, LONG)).await;
    let provider = Provider {
        status: 200,
        ..Provider::default()
    };
    provider.mount(&harness).await;
    assert_eq!(five_starts(&harness).await, (1, 4));
    let (held, timed_out, _) = harness.state.siblings().counts();
    assert_eq!((held, timed_out), (4, 0));
    let held = proxy_rows(&harness.events)
        .into_iter()
        .filter_map(|row| row.prefix)
        .filter(|seen| seen.sibling.as_deref() == Some("held"))
        .count();
    assert_eq!(held, 4);

    // The opening is in the cache now, so nobody waits for anybody.
    let began = Instant::now();
    harness.post(MESSAGES, &agent(9)).await;
    assert!(began.elapsed() < THINKS * 2);
    assert_eq!(harness.state.siblings().counts().0, 4);
}

#[tokio::test]
async fn observe_holds_nobody_and_files_what_the_wait_would_have_been() {
    let harness = Harness::with(gate(SiblingGate::Observe, LONG)).await;
    let provider = Provider {
        status: 200,
        ..Provider::default()
    };
    provider.mount(&harness).await;
    assert_eq!(five_starts(&harness).await, (5, 0));
    assert_eq!(harness.state.siblings().counts(), (0, 0, 0));
    let rows: Vec<_> = proxy_rows(&harness.events)
        .into_iter()
        .filter_map(|row| Some((row.cache_write_tokens, row.prefix?)))
        .filter(|(_, seen)| seen.sibling.as_deref() == Some("would_hold"))
        .collect();
    assert_eq!(rows.len(), 4);
    for (wrote, seen) in rows {
        assert_eq!(wrote, Some(OPENING), "missed, beside what it was worth");
        assert!(seen.sibling_opening > 4_096);
        // Unless its own answer came first, by a hair.
        assert!(seen.sibling_wait_ms.is_none_or(|wait| wait <= 1_000));
    }
}

#[tokio::test]
async fn a_failed_leader_lets_the_others_go() {
    let harness = Harness::with(gate(SiblingGate::On, LONG)).await;
    let provider = Provider {
        status: 529,
        ..Provider::default()
    };
    provider.mount(&harness).await;
    let began = Instant::now();
    five_starts(&harness).await;
    assert!(began.elapsed() < LONG / 4, "{:?}", began.elapsed());
    assert_eq!(harness.state.siblings().counts().1, 0);
}

#[tokio::test]
async fn a_leader_whose_client_hangs_up_lets_the_others_go() {
    let harness = Harness::with(gate(SiblingGate::On, LONG)).await;
    Mock::given(any())
        .respond_with(|request: &Request| {
            // The leader is never answered.
            let mine = String::from_utf8_lossy(&request.body).contains("part 0.");
            let wait = if mine { LONG * 3 } else { Duration::ZERO };
            ResponseTemplate::new(200)
                .set_delay(wait)
                .set_body_json(json!({"type": "message", "content": [], "usage": {}}))
        })
        .mount(&harness.server)
        .await;
    let (leader, follower) = (agent(0), agent(1));
    let hang_up = Duration::from_millis(300);
    let began = Instant::now();
    let abandoned = tokio::time::timeout(hang_up, harness.post(MESSAGES, &leader));
    let waiting = async {
        tokio::time::sleep(hang_up / 3).await;
        harness.post(MESSAGES, &follower).await;
        began.elapsed()
    };
    let (abandoned, answered) = tokio::join!(abandoned, waiting);
    assert!(abandoned.is_err(), "the leader's client gave up");
    assert!(
        (hang_up..hang_up + Duration::from_secs(2)).contains(&answered),
        "{answered:?}"
    );
    assert_eq!(harness.state.siblings().counts().0, 1);
}

#[tokio::test]
async fn a_later_turn_is_never_held() {
    let harness = Harness::with(gate(SiblingGate::On, LONG)).await;
    let provider = Provider {
        status: 200,
        ..Provider::default()
    };
    provider.mount(&harness).await;
    let mut later = agent(1);
    later["messages"] = json!([
        {"role": "user", "content": "Look into part 1."},
        {"role": "assistant", "content": "Nothing there."},
        {"role": "user", "content": "Look again."}
    ]);
    let first = agent(0);
    let began = Instant::now();
    let turn = async {
        tokio::time::sleep(THINKS / 3).await;
        harness.post(MESSAGES, &later).await;
    };
    tokio::join!(harness.post(MESSAGES, &first), turn);
    assert!(began.elapsed() < THINKS * 2 + Duration::from_millis(400));
    assert_eq!(harness.state.siblings().counts().0, 0);
}
