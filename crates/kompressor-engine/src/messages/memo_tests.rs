use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::super::read::{ReadLedger, read_key};
use super::super::{
    CachePricing, CompressStats, Message, MessageContent, PrefixCache, RequestOptions, TextSlot,
    compress_messages, compress_messages_from, recall_messages,
};
use super::{Memo, Remembered};
use crate::gate::{ElisionGate, GatePin, NetCostModel};
use crate::options::EngineOptions;
use crate::read_lifecycle::{ReadDecision, ReadPolicy};
use crate::refs::RefId;
use crate::types::Mode;

/// One of a few payloads that compress, fold against each other, or do not.
fn payload(shape: u8, size: usize) -> String {
    let source = |name: &str, lines: usize| {
        let mut out = format!("def {name}(ledger):\n");
        for line in 0..lines {
            out.push_str(&format!(
                "    entry_{line} = ledger.lookup('{name}', {line}) or {line}\n"
            ));
        }
        out + "    return ledger\n\n"
    };
    match shape % 6 {
        0 => (0..size * 8)
            .map(|at| {
                format!(
                    "2026-01-02T03:04:{:02}Z INFO worker heartbeat seq={at}\n",
                    at % 60
                )
            })
            .collect(),
        // Windows over one file, so that one repeats what another elided.
        1 => (0..=size % 5)
            .map(|at| source(&format!("post_entry_{at}"), 24))
            .collect(),
        2 => (0..size)
            .map(|at| format!("src/ledger/part_{at}.rs:{at}: let total = ledger.total(part);\n"))
            .collect(),
        3 => format!(
            "[{}]",
            vec![r#"{"id":1,"name":"a row","state":"ok"}"#; size].join(",")
        ),
        // The second is too long to be left inline when it is read again.
        4 if size % 2 == 0 => source("split_recipient", 30),
        4 => format!("{}# window {size}\n", source("reconcile", 160)),
        _ => format!("short answer {size}"),
    }
}

fn message(role: u8, shape: u8, size: usize, flags: u8) -> Message {
    let role = ["tool", "tool", "tool", "user", "assistant"][usize::from(role % 5)];
    let mut message = Message::text(role, payload(shape, size));
    if flags & 1 != 0 {
        let MessageContent::Text(text) = message.content else {
            unreachable!()
        };
        message.content = MessageContent::Blocks(vec![TextSlot::new(text)]);
        message.meta.one_text_block = flags & 2 != 0;
    }
    message.meta.cache_control = flags & 0b1_1100 == 0b1_1100;
    message.meta.tool_error = flags & 0b1100 == 0b0100;
    if flags & 0b10_0000 != 0 {
        message.meta.tool_name = Some("Read".to_string());
        message.meta.file_path = Some(format!("/src/{}.py", shape % 3));
    }
    message
}

/// xorshift64*: every case is named by its seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, end: usize) -> usize {
        (self.roll() >> 16) as usize % end
    }

    fn percent(&mut self, chance: usize) -> bool {
        self.below(100) < chance
    }
}

/// Everything a run answers with, comparable.
fn answer(messages: &[Message], stats: &CompressStats) -> String {
    format!("{messages:#?}\n{stats:#?}")
}

/// However a conversation goes, taking results from the turn before gives what
/// going through all of it gives.
fn a_resumed_run_answers_what_a_full_one_does(seeds: std::ops::Range<u64>) {
    let (mut taken, mut seen) = (0, 0);
    for seed in seeds {
        let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut client: Vec<Message> = (0..4 + dice.below(14))
            .map(|_| {
                message(
                    dice.roll() as u8,
                    dice.roll() as u8,
                    1 + dice.below(60),
                    dice.roll() as u8,
                )
            })
            .collect();
        let (gated, ledgered, lossless) = (dice.percent(50), dice.percent(50), dice.percent(10));
        let frozen = dice.below(2);
        let mut opts = EngineOptions {
            mode: if lossless {
                Mode::Lossless
            } else {
                Mode::Recoverable
            },
            ..EngineOptions::default()
        };
        let mut remembered: Vec<Remembered> = Vec::new();
        let mut pins: BTreeMap<u64, GatePin> = BTreeMap::new();
        let mut decided: BTreeMap<u64, ReadDecision> = BTreeMap::new();
        let mut left_whole: BTreeSet<u64> = BTreeSet::new();
        let mut elided: Vec<RefId> = Vec::new();
        let mut upto = 1;
        for turn in 0..2 + dice.below(5) {
            upto = (upto + 1 + dice.below(4)).min(client.len());
            if dice.percent(10) {
                client[dice.below(upto)] = Message::text("tool", payload(2, dice.below(50)));
            }
            let sent = &client[..upto];
            if dice.percent(15) {
                let at = dice.below(upto);
                left_whole.insert(read_key(at, &sent[at]));
            }
            if gated {
                let mut gate = ElisionGate::new(
                    Arc::new(NetCostModel::default()),
                    GatePin {
                        prefix_tokens: 1_000 + dice.below(400_000) as u32,
                        write_ppm: 1_250_000,
                        read_ppm: 100_000,
                    },
                );
                gate.pinned = Arc::new(pins.clone());
                opts.elision_gate = Some(gate);
            }
            let mut fetches: Vec<(RefId, u32)> = Vec::new();
            if !elided.is_empty() {
                for _ in 0..dice.below(3) {
                    let id = elided[dice.below(elided.len())];
                    let times = [1, 2, 4, u32::MAX][dice.below(4)];
                    if fetches.iter().all(|(other, _)| *other != id) {
                        fetches.push((id, times));
                    }
                }
            }
            let keep_inline: Vec<RefId> = fetches.iter().map(|(id, _)| *id).collect();
            let req = RequestOptions {
                frozen_message_count: frozen,
                prefix_cache: if dice.percent(10) {
                    PrefixCache::Cold
                } else {
                    PrefixCache::Warm
                },
                keep_inline: &keep_inline,
                fetches: &fetches,
                cache_pricing: Some(CachePricing::from_hit_rate(dice.below(1_000) as u32)),
                read_ledger: ledgered.then_some(ReadLedger {
                    decided: &decided,
                    decide: dice.percent(50).then_some(ReadPolicy {
                        superseded: true,
                        matured: None,
                    }),
                }),
                left_whole: &left_whole,
                ..RequestOptions::default()
            };

            let mut full = sent.to_vec();
            let mut full_refs = opts.collector();
            let full_stats = compress_messages(&mut full, &opts, &req, &mut full_refs);

            let memo = Memo {
                scope: "here",
                remembered: &remembered,
            };
            let mut resumed = sent.to_vec();
            let mut refs = opts.collector();
            let (stats, results, recalled) =
                compress_messages_from(&mut resumed, &opts, &req, &mut refs, &memo);
            assert_eq!(
                answer(&resumed, &stats),
                answer(&full, &full_stats),
                "seed {seed}, turn {turn}"
            );
            taken += recalled;
            seen += upto;

            // Between them, the store is asked to hold every fragment.
            let mut held: Vec<RefId> = results[..recalled]
                .iter()
                .flat_map(|each| each.handles().map(|(id, _)| id))
                .collect();
            held.extend(refs.pairs().iter().map(|(id, _)| *id));
            let all: Vec<RefId> = full_refs.pairs().iter().map(|(id, _)| *id).collect();
            assert_eq!(&held, &all);
            assert_eq!(results.len(), upto);

            // What a request out of time would send is the same as far as it goes.
            let mut late = sent.to_vec();
            let (_, kept) = recall_messages(&mut late, &opts, &req, &memo);
            assert_eq!(kept, recalled);
            assert_eq!(&late[..kept], &full[..kept]);
            assert_eq!(&late[kept..], &sent[kept..]);

            // Asked again with nothing changed, all of it is remembered.
            if fetches.is_empty() && !gated {
                let memo = Memo {
                    scope: "here",
                    remembered: &results,
                };
                let mut again = sent.to_vec();
                let mut refs = opts.collector();
                let (_, _, recalled) =
                    compress_messages_from(&mut again, &opts, &req, &mut refs, &memo);
                assert_eq!(recalled, upto);
                assert!(refs.is_empty());
            }

            for (key, pin) in &full_stats.gate_pins {
                pins.entry(*key).or_insert(*pin);
            }
            decided.extend(full_stats.read_decisions.iter().copied());
            elided.extend(all);
            remembered = results;
        }
    }
    assert!(
        taken * 5 > seen,
        "mostly misses proves little: {taken} of {seen}"
    );
}

macro_rules! shards {
    ($($name:ident: $seeds:expr,)*) => {$(
        #[test]
        fn $name() {
            a_resumed_run_answers_what_a_full_one_does($seeds);
        }
    )*};
}

mod a_resumed_run_answers_what_a_full_one_does {
    use super::a_resumed_run_answers_what_a_full_one_does;

    shards! {
        one: 1..16,
        two: 16..31,
        three: 31..46,
        four: 46..61,
    }

    /// `cargo test --release -p kompressor-engine --lib -- --ignored many_more`
    #[test]
    #[ignore = "a minute in a release build"]
    fn many_more() {
        std::thread::scope(|scope| {
            for shard in 0..8 {
                let first = 1_000 + shard * 500;
                scope.spawn(move || a_resumed_run_answers_what_a_full_one_does(first..first + 500));
            }
        });
    }
}

/// One conversation, remembered, and how much of it a run then takes.
struct Kept {
    messages: Vec<Message>,
    opts: EngineOptions,
    remembered: Vec<Remembered>,
}

fn kept() -> Kept {
    let messages: Vec<Message> = (0..5)
        .map(|at| Message::text("tool", payload(at, 40)))
        .collect();
    let opts = EngineOptions::default();
    let mut kept = Kept {
        messages,
        opts,
        remembered: Vec::new(),
    };
    kept.remembered = kept.run("a", &RequestOptions::default()).1;
    kept
}

impl Kept {
    fn run(&self, scope: &str, req: &RequestOptions) -> (usize, Vec<Remembered>) {
        let mut refs = self.opts.collector();
        let memo = Memo {
            scope,
            remembered: &self.remembered,
        };
        let (_, results, recalled) = compress_messages_from(
            &mut self.messages.clone(),
            &self.opts,
            req,
            &mut refs,
            &memo,
        );
        (recalled, results)
    }
}

#[test]
fn each_input_that_changes_is_a_miss() {
    let whole = RequestOptions::default();
    let kept = self::kept();
    assert_eq!(kept.run("a", &whole).0, 5, "nothing changed");
    assert_eq!(kept.run("b", &whole).0, 0, "another conversation's scope");

    let mut changed = self::kept();
    changed.messages[2] = Message::text("tool", payload(2, 41));
    assert_eq!(changed.run("a", &whole).0, 2, "a message, and all after it");

    let mut changed = self::kept();
    changed.messages[3].meta.tool_error = true;
    assert_eq!(changed.run("a", &whole).0, 3, "what came with a message");

    let mut changed = self::kept();
    changed.opts.keep_tail_lines += 1;
    assert_eq!(changed.run("a", &whole).0, 0, "a setting");

    let mut changed = self::kept();
    changed.opts.mode = Mode::Lossless;
    assert_eq!(changed.run("a", &whole).0, 0, "the mode");

    let frozen = RequestOptions {
        frozen_message_count: 1,
        ..RequestOptions::default()
    };
    assert_eq!(kept.run("a", &frozen).0, 0, "the freeze");

    let decided = BTreeMap::from([(read_key(1, &kept.messages[1]), ReadDecision::Matured)]);
    let ledger = RequestOptions {
        read_ledger: Some(ReadLedger {
            decided: &decided,
            decide: None,
        }),
        ..RequestOptions::default()
    };
    assert_eq!(kept.run("a", &ledger).0, 1, "a file read's decision");

    let left = BTreeSet::from([read_key(4, &kept.messages[4])]);
    let left_whole = RequestOptions {
        left_whole: &left,
        ..RequestOptions::default()
    };
    assert_eq!(kept.run("a", &left_whole).0, 4, "a message left whole");
}

/// Without the grammars no source is elided, and there is nothing to ask for.
#[cfg(feature = "code-aware")]
#[test]
fn a_fragment_kept_inline_is_a_miss_once() {
    let kept = self::kept();
    let (elided, _) = kept.remembered[1].handles().next().expect("source, elided");
    let asked = [(elided, u32::MAX)];
    let inline = RequestOptions {
        keep_inline: &[elided],
        fetches: &asked,
        ..RequestOptions::default()
    };
    let (recalled, results) = kept.run("a", &inline);
    assert_eq!(recalled, 1, "a fragment kept inline");
    let kept = Kept {
        remembered: results,
        ..kept
    };
    assert_eq!(kept.run("a", &inline).0, 5, "and it stays inline");
}

#[test]
fn a_gate_pin_that_changes_is_a_miss() {
    let gate = |prefix_tokens, pinned: BTreeMap<u64, GatePin>| {
        let mut gate = ElisionGate::new(
            Arc::new(NetCostModel::default()),
            GatePin {
                prefix_tokens,
                write_ppm: 1_250_000,
                read_ppm: 100_000,
            },
        );
        gate.pinned = Arc::new(pinned);
        Some(gate)
    };
    let whole = RequestOptions::default();
    let mut kept = kept();
    kept.opts.elision_gate = gate(1_000, BTreeMap::new());
    kept.remembered = kept.run("a", &whole).1;
    let pins: BTreeMap<u64, GatePin> = kept
        .remembered
        .iter()
        .flat_map(|each| each.0.made.stats.gate_pins.clone())
        .collect();
    assert!(!pins.is_empty(), "the gate was asked");
    // The prompt has grown, and what was decided is pinned.
    kept.opts.elision_gate = gate(90_000, pins);
    assert_eq!(kept.run("a", &whole).0, 5);
    // The pins were lost, so today's price decides.
    kept.opts.elision_gate = gate(90_000, BTreeMap::new());
    assert!(kept.run("a", &whole).0 < 5);
}

/// The same function printed twice, with something else around it.
#[cfg(feature = "code-aware")]
#[test]
fn a_fragment_an_earlier_run_stashed_is_stashed_once() {
    let window = |note: &str| Message::text("tool", format!("# {note}\n{}", payload(4, 41)) + note);
    let messages = [window("first look"), window("another look")];
    let opts = EngineOptions::default();
    let req = RequestOptions::default();
    let run = |messages: &[Message], remembered: &[Remembered]| {
        let mut refs = opts.collector();
        let memo = Memo {
            scope: "a",
            remembered,
        };
        let (stats, results, _) =
            compress_messages_from(&mut messages.to_vec(), &opts, &req, &mut refs, &memo);
        (stats.refs_emitted, refs.len(), results)
    };
    let (first, _, remembered) = run(&messages[..1], &[]);
    assert_eq!(first, 1, "the body is elided");
    let (whole, stashed, _) = run(&messages, &[]);
    assert_eq!((whole, stashed), (1, 1), "and once, over both messages");
    let (resumed, stashed, _) = run(&messages, &remembered);
    assert_eq!((resumed, stashed), (1, 0));
}
