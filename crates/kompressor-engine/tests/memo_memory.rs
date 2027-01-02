//! What a remembered message is said to hold against what it takes from the
//! allocator: `proxy.message_memo_bytes` is only a bound if the two agree.
//!
//! One test, alone in its binary, because the allocator counts everything.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use kompressor_engine::EngineOptions;
use kompressor_engine::messages::{
    Memo, Message, Remembered, RequestOptions, compress_messages_from,
};

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HELD.fetch_add(layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// One conversation: a log, a file, a short answer and a question.
fn conversation(number: usize) -> Vec<Message> {
    let log: String = (0..80)
        .map(|at| format!("2026-01-02T03:04:{at:02}Z INFO worker {number} heartbeat seq={at}\n"))
        .collect();
    let code: String = (0..60)
        .map(|at| format!("    row_{at} = ledger.lookup({number}, {at}) or {at}\n"))
        .collect();
    vec![
        Message::text("user", format!("Look into case {number}.")),
        Message::text("tool", log),
        Message::text("assistant", "Now the code."),
        Message::text("tool", format!("def post_{number}(ledger):\n{code}")),
        Message::text("tool", "ok"),
    ]
}

#[test]
fn what_is_remembered_takes_no_more_than_it_says() {
    let (opts, req) = (EngineOptions::default(), RequestOptions::default());
    let remember = |number| {
        let memo = Memo {
            scope: "a",
            remembered: &[],
        };
        let mut messages = conversation(number);
        compress_messages_from(&mut messages, &opts, &req, &mut opts.collector(), &memo).1
    };
    // Whatever the engine builds once is built.
    drop(remember(usize::MAX));

    let before = HELD.load(Relaxed);
    let held: Vec<Vec<Remembered>> = (0..200).map(remember).collect();
    let taken = HELD.load(Relaxed) - before;
    let said: usize = held.iter().flatten().map(Remembered::bytes).sum();
    println!("said {said}, taken {taken}");
    assert!(
        taken <= said + said / 10,
        "{taken} bytes held, and {said} admitted to"
    );
    assert!(
        said <= taken * 2,
        "nor does it waste the bound: {said} for {taken}"
    );
}
