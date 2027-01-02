//! What Anthropic says about a request's prefix and thinking, end to end: read
//! onto the statistics row, streamed or not, with every byte of the answer
//! still the client's.

mod support;

use kompressor_stats::context::PrefixObservation;
use kompressor_stats::{StatsConfig, StatsWriter};
use serde_json::{Value, json};
use support::{Harness, log_payload, proxy_rows};
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

const MESSAGES: &str = "/v1/messages";

/// Words no statistic may hold.
const PRIVATE: &str = "marmalade-telescope";

fn body(stream: bool) -> Value {
    json!({
        "model": "claude-opus-5-6",
        "max_tokens": 1024,
        "stream": stream,
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.316.777;"},
            {"type": "text", "text": format!("You are careful. {PRIVATE}")}
        ],
        "tools": [{"name": "mcp__acme__lookup", "description": PRIVATE,
                   "input_schema": {"type": "object"}}],
        "thinking": {"type": "adaptive",
                     "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
        "diagnostics": {"previous_message_id": "msg_0"},
        "messages": [
            {"role": "user", "content": format!("Read this. {PRIVATE}")},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_0", "name": "read_file",
                 "input": {"path": PRIVATE}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0", "content": log_payload(400)}]}
        ]
    })
}

fn message(diagnostics: &Value) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-6",
        "content": [{"type": "text", "text": "Done."}],
        "stop_reason": "end_turn",
        "diagnostics": diagnostics,
        "input_transformations": [
            {"type": "thinking_dropped", "path": "messages.1.content.0",
             "reason": "prefix_binding_mismatch"}],
        "usage": {"input_tokens": 900, "output_tokens": 12}
    })
}

/// The answer as the provider sends it. The odd spacing is on purpose: a
/// re-serialised answer would lose it.
fn answer(stream: bool, diagnostics: &Value) -> String {
    if !stream {
        return format!("{}  \n", message(diagnostics));
    }
    let mut opening = message(diagnostics);
    opening["content"] = json!([]);
    let frames = [
        (
            "message_start",
            json!({"type": "message_start", "message": opening}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "Done."}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": 12}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    frames
        .iter()
        .map(|(event, data)| format!("event:  {event}\ndata:  {data}\n\n"))
        .collect()
}

async fn answering(harness: &Harness, stream: bool, body: &str) {
    let kind = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_string(), kind))
        .mount(&harness.server)
        .await;
}

fn observed(harness: &Harness) -> PrefixObservation {
    let mut rows = proxy_rows(&harness.events);
    assert_eq!(rows.len(), 1);
    rows.remove(0).prefix.expect("an observation")
}

#[tokio::test]
async fn the_providers_verdict_reaches_the_row_and_its_bytes_reach_the_client() {
    let miss =
        |kind: &str| json!({"cache_miss_reason": {"type": kind, "cache_missed_input_tokens": 512}});
    let cases = [
        (json!(null), Some("match"), None),
        (miss("system_changed"), Some("system_changed"), Some(512)),
        (miss("tools_changed"), Some("tools_changed"), Some(512)),
        (miss("model_changed"), Some("model_changed"), Some(512)),
        (
            miss("messages_changed"),
            Some("messages_changed"),
            Some(512),
        ),
        (json!({"cache_miss_reason": null}), Some("pending"), None),
        (
            json!({"cache_miss_reason": {"type": "previous_message_not_found"}}),
            Some("not_found"),
            None,
        ),
        (
            json!({"cache_miss_reason": {"type": "unavailable"}}),
            Some("unavailable"),
            None,
        ),
        // Malformed: nothing is filed and nothing is lost.
        (json!({"cache_miss_reason": [1, {"type": 3}]}), None, None),
        (json!("nonsense"), None, None),
    ];
    for stream in [false, true] {
        for (diagnostics, diff, missed) in &cases {
            let harness = Harness::new().await;
            let sent = answer(stream, diagnostics);
            answering(&harness, stream, &sent).await;
            let reply = harness.post(MESSAGES, &body(stream)).await;
            assert_eq!(reply.status, 200);
            assert_eq!(reply.text(), sent, "stream {stream}: {diagnostics}");

            let seen = observed(&harness);
            assert!(seen.provider_asked);
            assert_eq!(
                seen.provider_diff.as_deref(),
                *diff,
                "stream {stream}: {diagnostics}"
            );
            assert_eq!(seen.provider_missed, *missed);
            assert_eq!(
                (seen.thinking_dropped, seen.thinking_mismatched),
                (Some(1), Some(0))
            );
            assert_eq!(seen.mismatch_policy.as_deref(), Some("drop_block"));
        }
    }
}

/// The names and sizes of tools are recorded only when asked for, and nothing
/// recorded either way holds what was said.
#[tokio::test]
async fn no_message_text_reaches_the_database() {
    for record in [false, true] {
        let harness = Harness::with(|config| config.proxy.record_tool_sizes = record).await;
        answering(&harness, false, &answer(false, &json!(null))).await;
        harness.post(MESSAGES, &body(false)).await;
        harness.post(MESSAGES, &body(false)).await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stats.db");
        let mut writer = StatsWriter::open(&StatsConfig {
            path: path.clone(),
            ..StatsConfig::default()
        })
        .unwrap();
        assert!(writer.write_batch(&harness.events.drain()).unwrap() > 0);
        drop(writer);

        let stored: Vec<u8> = std::fs::read_dir(dir.path())
            .unwrap()
            .flat_map(|file| std::fs::read(file.unwrap().path()).unwrap())
            .collect();
        let holds = |text: &str| {
            stored
                .windows(text.len())
                .filter(|window| *window == text.as_bytes())
                .count()
        };
        assert!(holds("provider_diff") > 0, "the rows are really there");
        for private in [PRIVATE, "You are careful", "Done.", "msg_0", "cc_version"] {
            assert_eq!(holds(private), 0, "{private:?} is stored");
        }
        assert_eq!(holds("mcp__acme__lookup") > 0, record);
    }
}
