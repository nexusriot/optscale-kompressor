//! A coarse throughput check over the real corpus.
//!
//! Not a benchmark harness — it exists so a change that makes the engine an
//! order of magnitude slower fails a test rather than being noticed in
//! production. Grammars are warmed before the clock starts: they load lazily,
//! and the first C-family payload otherwise charges its one-time cost to
//! whichever payload happens to sort first.

use std::io::Read;
use std::path::PathBuf;
use std::time::Instant;

use kompressor_engine::EngineOptions;
use kompressor_engine::pipeline::compress_content;
use kompressor_engine::types::Context;

#[derive(serde::Deserialize)]
struct Golden {
    records: Vec<Record>,
}
#[derive(serde::Deserialize)]
struct Record {
    role: String,
    content: String,
}

fn corpus() -> Vec<Record> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/golden.json.gz");
    let file = std::fs::File::open(path).expect("corpus readable");
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .unwrap();
    serde_json::from_str::<Golden>(&text).unwrap().records
}

/// Skipped in a debug build, where this would measure the absence of
/// optimization rather than the engine: the same corpus runs about fifteen
/// times slower unoptimized, so a threshold loose enough to pass there would
/// catch nothing worth catching. Run it with `--release`.
#[cfg_attr(
    debug_assertions,
    ignore = "timing is only meaningful in a release build"
)]
#[test]
fn the_engine_keeps_up_with_agent_traffic() {
    let records = corpus();
    let opts = EngineOptions::default();

    // warm every lazily-loaded grammar and regex before timing
    for record in records.iter().take(40) {
        let mut refs = opts.collector();
        let mut applied = Vec::new();
        let ctx = Context::for_role(&record.role);
        let _ = compress_content(
            &record.content,
            &record.role,
            &opts,
            None,
            &mut refs,
            &ctx,
            &mut applied,
        );
    }

    let total_chars: usize = records.iter().map(|r| r.content.chars().count()).sum();
    let started = Instant::now();
    for record in &records {
        let mut refs = opts.collector();
        let mut applied = Vec::new();
        let ctx = Context::for_role(&record.role);
        let _ = compress_content(
            &record.content,
            &record.role,
            &opts,
            None,
            &mut refs,
            &ctx,
            &mut applied,
        );
    }
    let elapsed = started.elapsed();
    let ms_per_kb = elapsed.as_secs_f64() * 1000.0 / (total_chars as f64 / 1024.0);
    println!(
        "compressed {} payloads, {:.1} KB, in {:.1} ms -> {:.4} ms/KB",
        records.len(),
        total_chars as f64 / 1024.0,
        elapsed.as_secs_f64() * 1000.0,
        ms_per_kb
    );
    // A deliberately generous ceiling: it still catches an order-of-magnitude
    // regression while staying stable on a loaded or shared machine, which is
    // the only way a timing assertion earns its place in a test suite.
    assert!(ms_per_kb < 0.65, "engine slowed to {ms_per_kb:.4} ms/KB");
}

/// Replay the same request with a cached prefix and an eligible tail.
#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture --test-threads=1"]
fn bench_request() {
    use kompressor_engine::messages::{Message, RequestOptions, compress_messages};
    let records = corpus();
    let input: Vec<_> = records
        .iter()
        .filter(|r| (1024..=32768).contains(&r.content.len()))
        .take(64)
        .map(|r| Message::text(&r.role, &r.content))
        .collect();
    assert_eq!(input.len(), 64);
    for (frozen, dedup) in [(64, true), (60, true), (60, false), (0, true)] {
        let opts = EngineOptions {
            enable_cross_turn_dedup: dedup,
            ..Default::default()
        };
        let req = RequestOptions {
            frozen_message_count: frozen,
            ..Default::default()
        };
        let mut times = Vec::new();
        let mut summary = None;
        for _ in 0..31 {
            let mut messages = input.clone();
            let mut refs = opts.collector();
            let started = Instant::now();
            let stats = compress_messages(&mut messages, &opts, &req, &mut refs);
            times.push(started.elapsed().as_micros());
            let result = (stats.tokens_in, stats.tokens_out, refs.pairs().len());
            assert_eq!(*summary.get_or_insert(result), result);
        }
        times.sort_unstable();
        println!(
            "BENCH frozen={frozen} dedup={dedup} tokens_in_out_refs={summary:?} p50_us={} p95_us={}",
            times[15], times[29]
        );
    }
}

/// A conversation's next turn, with and without the results of the turn
/// before it: what `proxy.message_memo` is for.
#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture --test-threads=1"]
fn bench_next_turn() {
    use kompressor_engine::messages::{
        Memo, Message, RequestOptions, compress_messages, compress_messages_from,
    };
    let records = corpus();
    let all: Vec<_> = records
        .iter()
        .filter(|r| (1024..=32768).contains(&r.content.len()))
        .map(|r| Message::text("tool", &r.content))
        .collect();
    let (opts, req) = (EngineOptions::default(), RequestOptions::default());
    for turns in [40, 80, 160] {
        let input = &all[..turns.min(all.len())];
        let (before, _) = input.split_at(input.len() - 2);
        let none = Memo {
            scope: "bench",
            remembered: &[],
        };
        let (_, remembered, _) = compress_messages_from(
            &mut before.to_vec(),
            &opts,
            &req,
            &mut opts.collector(),
            &none,
        );
        let memo = Memo {
            remembered: &remembered,
            ..none
        };
        let mut times = [Vec::new(), Vec::new()];
        let mut summary = (0, 0);
        for _ in 0..21 {
            let mut full = input.to_vec();
            let started = Instant::now();
            let stats = compress_messages(&mut full, &opts, &req, &mut opts.collector());
            times[0].push(started.elapsed().as_micros());
            let mut resumed = input.to_vec();
            let started = Instant::now();
            let (_, _, recalled) =
                compress_messages_from(&mut resumed, &opts, &req, &mut opts.collector(), &memo);
            times[1].push(started.elapsed().as_micros());
            assert_eq!((resumed, recalled), (full, before.len()));
            summary = (stats.tokens_in, stats.tokens_out);
        }
        for each in &mut times {
            each.sort_unstable();
        }
        println!(
            "BENCH messages={} tokens_in_out={summary:?} full_p50_us={} resumed_p50_us={} \
             remembered_bytes={}",
            input.len(),
            times[0][10],
            times[1][10],
            remembered
                .iter()
                .map(kompressor_engine::messages::Remembered::bytes)
                .sum::<usize>(),
        );
    }
}
