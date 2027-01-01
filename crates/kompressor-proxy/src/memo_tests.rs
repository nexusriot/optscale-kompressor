use std::sync::Arc;

use kompressor_engine::EngineOptions;
use kompressor_engine::messages::{Message, Remembered, RequestOptions, compress_messages_from};

use super::{Memos, Turn};

/// Compress `text` as a conversation of one message, as the proxy would.
fn compress(turn: &Turn, text: &str) -> (Vec<Remembered>, usize) {
    let opts = EngineOptions::default();
    let (_, results, taken) = compress_messages_from(
        &mut [Message::text("tool", text)],
        &opts,
        &RequestOptions::default(),
        &mut opts.collector(),
        &turn.memo(turn.remembered().len()),
    );
    (results, taken)
}

fn text(conversation: u64) -> String {
    format!("row of conversation {conversation}\n").repeat(2)
}

fn go(memos: &Arc<Memos>, conversation: u64, scope: &str, limit: usize) -> usize {
    let turn = memos.turn(conversation, scope.to_string(), limit);
    let (results, taken) = compress(&turn, &text(conversation));
    turn.file(results, taken);
    taken
}

#[test]
fn two_thousand_conversations_stay_within_the_bound() {
    let memos = Arc::new(Memos::default());
    go(&memos, 0, "a", usize::MAX);
    let one = memos.counts().bytes;
    let limit = one * 100;
    for conversation in 1..=2_000 {
        go(&memos, conversation, "a", limit);
        assert!(memos.counts().bytes <= limit);
    }
    let counts = memos.counts();
    assert!((80..=100).contains(&counts.conversations), "{counts:?}");
    // The least recently used went first.
    assert_eq!(go(&memos, 2_000, "a", limit), 1);
    assert_eq!(go(&memos, 1, "a", limit), 0);
}

#[test]
fn a_conversation_larger_than_the_bound_is_not_held() {
    let memos = Arc::new(Memos::default());
    go(&memos, 7, "a", 10);
    let counts = memos.counts();
    assert_eq!((counts.conversations, counts.bytes), (0, 0));
}

#[test]
fn another_tenants_scope_takes_nothing() {
    let memos = Arc::new(Memos::default());
    assert_eq!(go(&memos, 7, "a", usize::MAX), 0);
    assert_eq!(go(&memos, 7, "b", usize::MAX), 0);
    assert_eq!(go(&memos, 7, "b", usize::MAX), 1);
}

#[test]
fn an_abandoned_turn_does_not_replace_a_later_one() {
    let memos = Arc::new(Memos::default());
    let abandoned = memos.turn(7, "a".to_string(), usize::MAX);
    assert_eq!(go(&memos, 7, "a", usize::MAX), 0);
    let (results, taken) = compress(&abandoned, "something the later turn does not say");
    abandoned.file(results, taken);
    assert_eq!(go(&memos, 7, "a", usize::MAX), 1, "the later turn's");
}
