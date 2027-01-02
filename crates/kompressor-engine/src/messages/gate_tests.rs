use super::compress::compress_messages;
use super::outcome::CompressStats;
use super::*;
use crate::options::EngineOptions;
use std::collections::BTreeMap;

fn log_payload(lines: usize) -> String {
    (0..lines)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker heartbeat seq={i}",
                i % 60
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn run(messages: &mut [Message], opts: &EngineOptions, req: RequestOptions) -> CompressStats {
    let mut refs = opts.collector();
    compress_messages(messages, opts, &req, &mut refs)
}

fn tool_result(text: String, tool_name: &str, tool_error: bool) -> Message {
    Message {
        role: "tool".into(),
        content: MessageContent::Text(text),
        meta: MessageMeta {
            tool_name: Some(tool_name.into()),
            tool_error,
            ..Default::default()
        },
    }
}

/// A short failure reaches the model whole, however low the size gate is
/// set; the same text without the flag, or past the limit, compresses.
#[test]
fn a_short_tool_error_is_never_compressed() {
    let opts = EngineOptions {
        min_compress_chars: 1,
        ..EngineOptions::default()
    };
    let payload = log_payload(30);
    assert!(payload.chars().count() <= opts.protect_tool_error_chars);
    let mut messages = vec![
        tool_result(payload.clone(), "Bash", true),
        tool_result(payload.clone(), "Bash", false),
    ];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(messages[0].content, MessageContent::Text(payload.clone()));
    assert_ne!(messages[1].content, MessageContent::Text(payload.clone()));
    assert_eq!(stats.protected_by_reason.get("tool_error"), Some(&1));
    assert_eq!(
        stats.skipped_by_reason.get("protected:tool_error"),
        Some(&1)
    );

    // past the limit it is an ordinary payload
    let long = log_payload(400);
    assert!(long.chars().count() > opts.protect_tool_error_chars);
    let mut messages = vec![tool_result(long.clone(), "Bash", true)];
    run(&mut messages, &opts, RequestOptions::default());
    assert_ne!(messages[0].content, MessageContent::Text(long));

    // and 0 turns the protection off
    let off = EngineOptions {
        protect_tool_error_chars: 0,
        ..opts
    };
    let mut messages = vec![tool_result(payload.clone(), "Bash", true)];
    run(&mut messages, &off, RequestOptions::default());
    assert_ne!(messages[0].content, MessageContent::Text(payload));
}

/// What the retrieve tool handed back is never compressed again, under
/// its own name or the prefixed one an MCP client gives it.
#[test]
fn retrieve_tool_output_is_excluded_from_compression() {
    let opts = EngineOptions::default();
    let payload = log_payload(400);
    for name in [
        "optscale_kompressor_retrieve",
        "mcp__optscale_kompressor__optscale_kompressor_retrieve",
    ] {
        let mut messages = vec![
            tool_result(payload.clone(), name, false),
            tool_result(payload.clone(), "Bash", false),
        ];
        let stats = run(&mut messages, &opts, RequestOptions::default());
        assert_eq!(messages[0].content, MessageContent::Text(payload.clone()));
        assert_ne!(messages[1].content, MessageContent::Text(payload.clone()));
        assert_eq!(stats.protected_by_reason.get("retrieve_result"), Some(&1));
    }
}

fn gate_at(prefix_tokens: u32, pinned: BTreeMap<u64, crate::gate::GatePin>) -> EngineOptions {
    EngineOptions {
        elision_gate: Some(crate::gate::ElisionGate {
            model: std::sync::Arc::new(crate::gate::NetCostModel::default()),
            current: crate::gate::GatePin {
                prefix_tokens,
                write_ppm: 1_250_000,
                read_ppm: 50_000,
            },
            pinned: std::sync::Arc::new(pinned),
        }),
        ..EngineOptions::default()
    }
}

#[test]
fn a_message_compresses_the_same_however_much_follows_it_under_the_net_cost_gate() {
    // The same property with the gate on, where it is no longer free: the
    // gate reads the prompt size, which grows with every message that
    // follows. Turn one decides against a small prompt and pins it; every
    // later turn arrives with a far larger one and must replay the pin.
    let payload = log_payload(200);
    let compress_with = |extra: usize, opts: &EngineOptions| {
        let mut messages = vec![
            Message::text("user", "the opening turn".to_string()),
            Message::text("tool", payload.clone()),
        ];
        for i in 0..extra {
            messages.push(Message::text("tool", log_payload(120 + i)));
        }
        let stats = run(&mut messages, opts, RequestOptions::default());
        let MessageContent::Text(text) = &messages[1].content else {
            panic!("text in, text out");
        };
        (text.clone(), stats.gate_pins)
    };

    let (alone, pins) = compress_with(0, &gate_at(2_000, BTreeMap::new()));
    assert!(alone.len() < payload.len(), "turn one has to compress");
    assert_eq!(
        pins.len(),
        1,
        "and the gate's inputs are reported for pinning"
    );
    let pinned: BTreeMap<u64, crate::gate::GatePin> = pins.into_iter().collect();

    for (extra, prefix_tokens) in [(1, 50_000), (5, 400_000), (20, 10_000_000)] {
        let (text, new_pins) = compress_with(extra, &gate_at(prefix_tokens, pinned.clone()));
        assert_eq!(
            text, alone,
            "message one must not change because {extra} more messages followed it"
        );
        assert!(
            !new_pins.iter().any(|(key, _)| pinned.contains_key(key)),
            "a pinned message is never re-pinned"
        );
    }
    // Non-vacuous: without its pin, the largest prompt ships it whole.
    let (unpinned, _) = compress_with(20, &gate_at(10_000_000, BTreeMap::new()));
    assert_eq!(unpinned, payload, "the pin is what holds the decision");
}

#[test]
fn the_net_cost_gate_ships_whole_what_the_fixed_gate_would_not_and_counts_it() {
    let payload = log_payload(200);
    let mut messages = vec![Message::text("tool", payload.clone())];
    let stats = run(
        &mut messages,
        &gate_at(10_000_000, BTreeMap::new()),
        RequestOptions::default(),
    );
    assert_eq!(messages[0].content, MessageContent::Text(payload));
    assert_eq!(stats.compressed_messages, 0);
    assert_eq!(
        stats.gate_pins.len(),
        1,
        "a refusal is a decision too, and pinned"
    );
}
