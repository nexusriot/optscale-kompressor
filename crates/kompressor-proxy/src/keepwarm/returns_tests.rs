use super::*;

const INTERVAL: Duration = Duration::from_secs(270);
/// Claude Opus 5.5 with five-minute entries: a ping must beat about 4.2%.
const OPUS: Odds = Odds {
    read_ppm: 50_000,
    write_ppm: 1_250_000,
};

fn after(seconds: u64) -> Option<Duration> {
    Some(Duration::from_secs(seconds))
}

#[test]
fn with_nothing_counted_every_ping_up_to_the_cap_is_sent() {
    let returns = Returns::default();
    for ping in 1..=11 {
        assert!(
            returns.worth_sending(WaitKind::Tool, ping, 11, OPUS),
            "{ping}"
        );
    }
    assert!(
        !returns.worth_sending(WaitKind::Tool, 12, 11, OPUS),
        "past the cap"
    );
    assert!(!returns.worth_sending(WaitKind::Tool, 0, 11, OPUS));
}

#[test]
fn a_wait_is_filed_by_the_pings_due_before_its_client_came_back() {
    let mut returns = Returns::default();
    // Back before the first ping was due: nothing a ping could have done.
    returns.record(WaitKind::Tool, INTERVAL, after(20));
    assert_eq!(returns.tool.outlived[0], 0);
    // Back between the second ping and the third.
    returns.record(WaitKind::Tool, INTERVAL, after(600));
    assert_eq!(&returns.tool.outlived[..3], &[1, 1, 0]);
    assert_eq!(&returns.tool.returned[..3], &[0, 1, 0]);
    // Never back: it outlived every ping that is counted.
    returns.record(WaitKind::Tool, INTERVAL, None);
    assert_eq!(returns.tool.outlived[0], 2);
    assert_eq!(returns.tool.outlived[TRACKED - 1], 1);
    assert_eq!(returns.tool.returned.iter().sum::<u32>(), 1);
    // And a background wait is counted apart.
    assert_eq!(returns.background.outlived[0], 0);
}

#[test]
fn pings_nobody_comes_back_behind_stop_being_sent_and_the_early_ones_go_on() {
    let mut returns = Returns::default();
    // The shape measured live: most waits that reach a ping end within four,
    // and the ones that outlast four never come back.
    for _ in 0..30 {
        returns.record(WaitKind::Tool, INTERVAL, after(400));
        returns.record(WaitKind::Tool, INTERVAL, after(700));
    }
    for _ in 0..20 {
        returns.record(WaitKind::Tool, INTERVAL, after(1_000));
        returns.record(WaitKind::Tool, INTERVAL, None);
    }
    for ping in 1..=3 {
        assert!(
            returns.worth_sending(WaitKind::Tool, ping, 11, OPUS),
            "{ping}"
        );
    }
    for ping in 4..=11 {
        assert!(
            !returns.worth_sending(WaitKind::Tool, ping, 11, OPUS),
            "{ping}"
        );
    }
    // The other kind of wait has no evidence against it.
    assert!(returns.worth_sending(WaitKind::Background, 9, 11, OPUS));
}

#[test]
fn a_ping_not_worth_its_own_price_is_sent_for_the_returns_behind_the_next() {
    let mut returns = Returns::default();
    // Nobody comes back behind the first ping; half come back behind the
    // second. Stopping at the first would lose them.
    for _ in 0..40 {
        returns.record(WaitKind::Tool, INTERVAL, after(600));
        returns.record(WaitKind::Tool, INTERVAL, None);
    }
    assert!(returns.chance(WaitKind::Tool, 1, OPUS) < OPUS.break_even());
    assert!(returns.worth_sending(WaitKind::Tool, 1, 11, OPUS));
    assert!(returns.worth_sending(WaitKind::Tool, 2, 11, OPUS));
    assert!(!returns.worth_sending(WaitKind::Tool, 3, 11, OPUS));
    // With a cap of one, the second ping cannot be reached, so the first is
    // not worth sending either.
    assert!(!returns.worth_sending(WaitKind::Tool, 1, 1, OPUS));
}

#[test]
fn a_dearer_lapse_buys_more_pings() {
    let mut returns = Returns::default();
    // Three waits in a hundred come back behind the fifth ping: under the
    // 4.2% a five-minute write needs, over the 2.6% a one-hour write does.
    for n in 0..100 {
        let back = (n < 3).then_some(Duration::from_secs(5 * 270 + 10));
        returns.record(WaitKind::Tool, INTERVAL, back);
    }
    let one_hour = Odds {
        write_ppm: 2_000_000,
        ..OPUS
    };
    assert!(!returns.worth_sending(WaitKind::Tool, 5, 5, OPUS));
    assert!(returns.worth_sending(WaitKind::Tool, 5, 5, one_hour));
}

#[test]
fn no_ping_is_sent_past_what_is_counted() {
    let returns = Returns::default();
    let last = TRACKED as u32;
    assert!(returns.worth_sending(WaitKind::Tool, last, 100, OPUS));
    assert!(!returns.worth_sending(WaitKind::Tool, last + 1, 100, OPUS));
}

/// `scripts/harbor/keepwarm-replay.py` carries a port of this rule, so that a
/// replay prices what the service does. Both are held to the same vectors: a
/// change here that is not made there fails that script's tests, and the
/// reverse fails this one.
#[test]
fn the_rule_agrees_with_the_vectors_its_port_is_held_to() {
    let cases: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../fixtures/keepwarm-returns-vectors.json"
    ))
    .unwrap();
    let kind = |name: &serde_json::Value| match name.as_str() {
        Some("tool") => WaitKind::Tool,
        Some("background") => WaitKind::Background,
        other => panic!("unknown kind {other:?}"),
    };
    let whole = |value: &serde_json::Value| u32::try_from(value.as_u64().unwrap()).unwrap();
    for case in cases.as_array().unwrap() {
        let mut returns = Returns::default();
        for record in case["records"].as_array().unwrap() {
            returns.record(
                kind(&record[0]),
                Duration::from_secs_f64(record[1].as_f64().unwrap()),
                record[2].as_f64().map(Duration::from_secs_f64),
            );
        }
        for ask in case["asks"].as_array().unwrap() {
            let odds = Odds {
                read_ppm: whole(&ask[3]),
                write_ppm: whole(&ask[4]),
            };
            assert_eq!(
                returns.worth_sending(kind(&ask[0]), whole(&ask[1]), whole(&ask[2]), odds),
                ask[5].as_bool().unwrap(),
                "{}: {ask}",
                case["name"]
            );
        }
    }
}
