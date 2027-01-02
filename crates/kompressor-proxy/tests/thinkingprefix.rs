//! `proxy.guard_thinking_prefix`: which of the things this proxy does to a
//! conversation change what a signed thinking block is bound to, and which do
//! not. One test for each row of the table in CACHE-SAVINGS.md §7.1; the
//! timeout's is in `admission.rs`, beside the store that causes one.

mod support;

use std::path::Path;

use kompressor_core::config::{ColdRecompact, Config, FrozenPrefix, GuardMode, ToolsOrder};
use serde_json::{Value, json};
use support::{Harness, first_handle, log_payload, proxy_rows};
use wiremock::matchers::any;
use wiremock::{Mock, Request, ResponseTemplate};

const MESSAGES: &str = "/v1/messages";
/// Checks what stands in front of a thinking block; the other does not.
const BOUND: &str = "claude-opus-5-6";
const UNBOUND: &str = "claude-opus-5";

fn answer(read: u32, written: u32) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 12, "output_tokens": 2,
                  "cache_read_input_tokens": read, "cache_creation_input_tokens": written}
    })
}

/// Answer the turns in order with these cache reads and writes, and every one
/// after them as a warm turn.
async fn answering(harness: &Harness, turns: &[(u32, u32)]) {
    for (read, written) in turns {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(answer(*read, *written)))
            .up_to_n_times(1)
            .mount(&harness.server)
            .await;
    }
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(answer(30_000, 200)))
        .mount(&harness.server)
        .await;
}

/// A thinking block as a client gets it by default: signed, its text left out.
fn thinking(n: usize) -> Value {
    json!({"type": "thinking", "thinking": "", "signature": format!("sig-{n}")})
}

/// A file read, an edit of that file, a log, and `turns` more exchanges, with
/// a thinking block in every assistant message.
fn conversation(model: &str, turns: usize) -> Value {
    let file: String = (0..300)
        .map(|line| format!("    let value_{line} = compute(input_{line}, {line});\n"))
        .collect();
    let mut messages = vec![json!({"role": "user", "content": "Fix the bug in src/a.rs."})];
    let mut step = |call: Value, result: &str| {
        let n = messages.len();
        messages.push(json!({"role": "assistant", "content": [thinking(n), call]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": call["id"], "content": result}
        ]}));
    };
    step(
        json!({"type": "tool_use", "id": "t0", "name": "Read", "input": {"file_path": "src/a.rs"}}),
        &file,
    );
    step(
        json!({"type": "tool_use", "id": "t1", "name": "Edit",
               "input": {"file_path": "src/a.rs", "old_string": "a", "new_string": "b"}}),
        "The file was updated.",
    );
    step(
        json!({"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "cat log"}}),
        &log_payload(400),
    );
    for turn in 0..turns {
        messages.push(json!({"role": "assistant", "content": [
            thinking(100 + turn), {"type": "text", "text": format!("Step {turn} is done.")}
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "text", "text": format!("Go on with step {}.", turn + 1)}
        ]}));
    }
    let last = messages.len() - 1;
    messages[last]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
    json!({
        "model": model, "max_tokens": 1024, "messages": messages,
        "tools": [
            {"name": "Bash", "description": "Run a command.", "input_schema": {"type": "object"}},
            {"name": "Read", "description": "Read a file.", "input_schema": {"type": "object"}}
        ]
    })
}

fn guarded(mode: GuardMode, also: impl FnOnce(&mut Config)) -> impl FnOnce(&mut Config) {
    move |config| {
        config.proxy.guard_thinking_prefix = mode;
        config.proxy.frozen_prefix = FrozenPrefix::FirstSeen;
        also(config);
    }
}

/// The causes on the rows since the last call, in order.
fn causes(harness: &Harness) -> Vec<String> {
    proxy_rows(&harness.events)
        .into_iter()
        .filter_map(|row| row.prefix?.thinking_prefix)
        .collect()
}

fn fingerprint(harness: &Harness) -> u64 {
    let row = proxy_rows(&harness.events).pop().expect("a row");
    u64::from_str_radix(&row.conversation.expect("a conversation"), 16).unwrap()
}

#[tokio::test]
async fn what_is_decided_once_never_trips() {
    let harness = Harness::with(guarded(GuardMode::Observe, |config| {
        config.proxy.tools_order = ToolsOrder::Pinned;
        config.proxy.tools_compact = true;
        config.proxy.retrieve_replay = true;
    }))
    .await;
    answering(&harness, &[(0, 30_000)]).await;
    // From the start, so the proxy knows all it ever sent.
    let mut opening = conversation(BOUND, 0);
    opening["messages"].as_array_mut().unwrap().truncate(1);
    harness.post(MESSAGES, &opening).await;
    for turns in 0..4 {
        harness.post(MESSAGES, &conversation(BOUND, turns)).await;
    }
    let sent = harness.upstream_bodies().await;
    assert!(
        sent[1..].iter().all(|body| body.contains("ref:k_")),
        "it was compressed, or nothing here could have tripped"
    );
    assert_eq!(causes(&harness), [""; 0]);
    assert_eq!(harness.state.guards().thinking_prefix_counts(), (0, 0));
}

/// Three warm turns and one that finds the cache gone. Returns the last two
/// bodies sent, and the causes filed.
async fn a_lapse(model: &str, mode: GuardMode) -> (Harness, [Value; 2], Vec<String>) {
    let harness = Harness::with(guarded(mode, |config| {
        config.proxy.cold_recompact = ColdRecompact::Observed;
        config.proxy.state_path = String::new();
    }))
    .await;
    answering(&harness, &[(0, 30_000), (30_000, 200), (0, 0), (0, 31_000)]).await;
    for turns in 0..3 {
        harness.post(MESSAGES, &conversation(model, turns)).await;
    }
    causes(&harness);
    harness.post(MESSAGES, &conversation(model, 3)).await;
    let mut sent = harness.upstream_json().await;
    let last = sent.pop().unwrap();
    let before = sent.pop().unwrap();
    let causes = causes(&harness);
    (harness, [before, last], causes)
}

fn the_read(body: &Value) -> &str {
    body["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap()
}

#[tokio::test]
async fn a_recompaction_trips_and_enforce_does_not_make_it() {
    let (_, [before, after], causes) = a_lapse(BOUND, GuardMode::Observe).await;
    assert_ne!(the_read(&before), the_read(&after));
    assert_eq!(causes, ["recompaction"]);

    let (harness, [before, after], causes) = a_lapse(BOUND, GuardMode::Enforce).await;
    let sent = before["messages"].as_array().unwrap().len() - 1;
    assert_eq!(
        before["messages"].as_array().unwrap()[..sent],
        after["messages"].as_array().unwrap()[..sent],
        "every message sent before goes out as it did"
    );
    assert_eq!(causes, [""; 0]);
    assert_eq!(harness.state.guards().thinking_prefix_counts().1, 1);

    // No such check on this model, so nothing to lose.
    let (harness, [before, after], causes) = a_lapse(UNBOUND, GuardMode::Enforce).await;
    assert_ne!(the_read(&before), the_read(&after));
    assert_eq!(causes, [""; 0]);
    assert_eq!(harness.state.guards().thinking_prefix_counts(), (0, 0));
}

/// The file goes out behind a marker and is fetched in three requests.
async fn a_fetched_fragment(mode: GuardMode) -> (Harness, [String; 2]) {
    let harness = Harness::with(guarded(mode, |config| {
        config.proxy.keep_inline_max_percent = 0;
    }))
    .await;
    answering(&harness, &[(0, 30_000)]).await;
    let mut opening = conversation(BOUND, 0);
    opening["messages"].as_array_mut().unwrap().truncate(1);
    harness.post(MESSAGES, &opening).await;
    harness.post(MESSAGES, &conversation(BOUND, 0)).await;
    let body = harness.upstream_json().await[1]["messages"].to_string();
    let handle = first_handle(&body).expect("the file is behind a marker");
    let conversation_id = fingerprint(&harness);
    for turns in 1..4 {
        harness.state.prefixes().record_retrieved(
            conversation_id,
            &format!("req-{turns}"),
            &[kompressor_engine::refs::RefId::parse(&handle).expect("a handle")],
        );
        harness.post(MESSAGES, &conversation(BOUND, turns)).await;
    }
    let sent = harness.upstream_json().await;
    let [first, last] = [&sent[1], &sent[4]].map(|body| the_read(body).to_string());
    (harness, [first, last])
}

#[tokio::test]
async fn a_promotion_trips_and_enforce_leaves_the_marker() {
    let (harness, [first, last]) = a_fetched_fragment(GuardMode::Observe).await;
    assert!(
        first.contains("ref:k_") && !last.contains("ref:k_"),
        "{last}"
    );
    assert_eq!(causes(&harness), ["promotion"], "once: it stays inline");

    let (harness, [first, last]) = a_fetched_fragment(GuardMode::Enforce).await;
    assert_eq!(first, last);
    assert_eq!(causes(&harness), [""; 0]);
    assert!(harness.state.guards().thinking_prefix_counts().1 > 0);
}

/// A model that fetches the log before it answers, and the turn after.
async fn a_retrieve_round(replay: bool) -> Vec<String> {
    let harness = Harness::with(guarded(GuardMode::Observe, |config| {
        config.proxy.retrieve_replay = replay;
    }))
    .await;
    Mock::given(any())
        .respond_with(|request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let messages = body["messages"].to_string();
            let reply = match first_handle(&messages) {
                Some(handle) if !messages.contains("toolu_r1") => json!({
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "tool_use", "id": "toolu_r1",
                                 "name": "optscale_kompressor_retrieve", "input": {"ref": handle}}],
                    "stop_reason": "tool_use",
                    "usage": {"input_tokens": 1000, "output_tokens": 20}
                }),
                _ => answer(0, 0),
            };
            ResponseTemplate::new(200).set_body_json(reply)
        })
        .mount(&harness.server)
        .await;
    let mut opening = conversation(BOUND, 0);
    opening["messages"].as_array_mut().unwrap().truncate(1);
    harness.post(MESSAGES, &opening).await;
    harness.post(MESSAGES, &conversation(BOUND, 0)).await;
    assert_eq!(harness.upstream_bodies().await.len(), 3, "one hidden round");
    causes(&harness);
    harness.post(MESSAGES, &conversation(BOUND, 1)).await;
    causes(&harness)
}

#[tokio::test]
async fn a_hidden_round_trips_unless_it_is_replayed() {
    assert_eq!(a_retrieve_round(false).await, ["retrieve_round"]);
    assert_eq!(a_retrieve_round(true).await, [""; 0]);
}

async fn a_restart(state: Option<&Path>) -> Vec<String> {
    let path = state.map_or(String::new(), |path| path.to_str().unwrap().to_string());
    let harness = Harness::with(guarded(GuardMode::Observe, |config| {
        config.proxy.state_path = path;
    }))
    .await;
    answering(&harness, &[(0, 30_000)]).await;
    let mut opening = conversation(BOUND, 0);
    opening["messages"].as_array_mut().unwrap().truncate(1);
    harness.post(MESSAGES, &opening).await;
    harness.post(MESSAGES, &conversation(BOUND, 0)).await;
    assert_eq!(causes(&harness), [""; 0]);
    let harness = harness.restart();
    harness.post(MESSAGES, &conversation(BOUND, 1)).await;
    let sent = harness.upstream_json().await;
    let the_log = |body: &Value| body["messages"][6]["content"][0]["content"].clone();
    assert_eq!(the_log(&sent[1]) == the_log(&sent[2]), state.is_some());
    causes(&harness)
}

#[tokio::test]
async fn a_restart_trips_unless_the_state_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(a_restart(None).await, ["restart"]);
    assert_eq!(a_restart(Some(&dir.path().join("state"))).await, [""; 0]);
}

/// A conversation that comes to a new process as it left the old one: the
/// provider's answer to its first request there, and what is counted.
async fn a_restart_answered(status: u16, reply: Value) -> (Vec<String>, u64) {
    let harness = Harness::with(guarded(GuardMode::Observe, |_| {})).await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status).set_body_json(reply))
        .mount(&harness.server)
        .await;
    let mut body = conversation(BOUND, 1);
    body["diagnostics"] = json!({"previous_message_id": "msg_0"});
    harness.post(MESSAGES, &body).await;
    let trips = harness.state.guards().thinking_prefix_counts().0;
    (causes(&harness), trips)
}

#[tokio::test]
async fn a_restart_that_changed_nothing_is_not_counted() {
    let quiet = (Vec::new(), 0);
    let counted = (vec!["restart".to_string()], 1);
    let with = |read, written, key: &str, value: Value| {
        let mut reply = answer(read, written);
        reply[key] = value;
        reply
    };
    let dropped = json!([{"type": "thinking_dropped", "reason": "prefix_binding_mismatch"}]);
    // The provider finds the prompt it had, or every block in place, or serves
    // all that stands in front of the last one.
    for reply in [
        with(0, 30_000, "diagnostics", Value::Null),
        with(0, 30_000, "input_transformations", json!([])),
        answer(30_000, 5),
    ] {
        assert_eq!(a_restart_answered(200, reply).await, quiet);
    }
    let missing = json!({"cache_miss_reason": {"type": "previous_message_not_found"}});
    for reply in [
        answer(0, 30_000),
        with(0, 30_000, "input_transformations", dropped),
        with(0, 30_000, "diagnostics", missing),
    ] {
        assert_eq!(a_restart_answered(200, reply).await, counted);
    }
    // Refused for it, and not answered at all.
    let error =
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "no"}});
    assert_eq!(a_restart_answered(400, error.clone()).await, counted);
    assert_eq!(a_restart_answered(503, error).await, quiet);
}

#[tokio::test]
async fn switched_off_nothing_is_counted() {
    let (harness, _, causes) = a_lapse(BOUND, GuardMode::Off).await;
    assert_eq!(causes, [""; 0]);
    assert_eq!(harness.state.guards().thinking_prefix_counts(), (0, 0));
}
