use std::time::Duration;

use kompressor_engine::gate::GatePin;

use super::TrackerRecord;
use crate::prefixcache::PrefixTracker;

/// The net-cost gate's pins and the prompt it prices against survive the
/// state file: without them a restart re-decides a message against the
/// prompt as it is then, and a flipped decision moves cached bytes.
#[test]
fn gate_pins_and_the_last_prompt_survive_a_restart() {
    let before = PrefixTracker::new(Duration::from_secs(0));
    let pin = GatePin {
        prefix_tokens: 120_000,
        write_ppm: 2_000_000,
        read_ppm: 100_000,
    };
    before.record_gate_pins(Some(7), &[(11, pin), (12, GatePin::default())]);
    before.record_prompt(7, 90_000, 0);
    let clock = crate::persist::Clock::writing();
    let record = before.snapshot(&clock, &std::collections::HashSet::new());
    let json = serde_json::to_string(&record).unwrap();
    let after = PrefixTracker::new(Duration::from_secs(0));
    after.restore(serde_json::from_str(&json).unwrap(), &clock);
    assert_eq!(after.gate_pins(Some(7)), before.gate_pins(Some(7)));
    assert_eq!(after.gate_pins(Some(7)).get(&11), Some(&pin));
    assert_eq!(after.last_prompt(7), Some(90_000));
    // A file written before these tables existed still loads.
    let old: TrackerRecord = serde_json::from_str("{}").unwrap();
    after.restore(old, &clock);
    assert!(after.gate_pins(Some(7)).is_empty());
}

/// A message the provider holds whole is compressed after a restart otherwise,
/// and everything from it on is written again.
#[test]
fn messages_left_whole_survive_a_restart_until_the_cache_is_gone() {
    let before = PrefixTracker::new(Duration::from_secs(0));
    before.leave_whole(7, [11, 12]);
    let clock = crate::persist::Clock::writing();
    let record = before.snapshot(&clock, &std::collections::HashSet::new());
    let json = serde_json::to_string(&record).unwrap();
    let after = PrefixTracker::new(Duration::from_secs(0));
    after.restore(serde_json::from_str(&json).unwrap(), &clock);
    assert_eq!(after.left_whole(Some(7)), [11, 12].into());
    assert!(after.left_whole(Some(8)).is_empty());
    after.compress_again(Some(7));
    assert!(after.left_whole(Some(7)).is_empty());
}
