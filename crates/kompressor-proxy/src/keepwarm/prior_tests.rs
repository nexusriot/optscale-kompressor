use std::time::{Duration, Instant};

use super::Prior;
use crate::keepwarm::KeepWarm;

#[test]
fn the_prior_holds_back_only_below_a_third_after_two_scored() {
    let prior = |back, gone| Prior { back, gone }.holds_back();
    assert!(!prior(0, 0), "nothing scored: pinged as before");
    assert!(!prior(0, 1), "one wait does not decide (1/3 is not below)");
    assert!(prior(0, 2), "two gone, none back: 1/4");
    assert!(!prior(1, 2), "one back beside them: 2/5");
    assert!(!prior(1, 3), "2/6 is a third, not below it");
    assert!(prior(1, 4), "2/7");
    assert!(!prior(5, 5));
    assert!(prior(0, u32::MAX), "no overflow at the extreme");
    assert!(!prior(u32::MAX, u32::MAX));
}

#[test]
fn a_background_wait_is_scored_at_the_conversation_next_request() {
    let keepwarm = KeepWarm::default();
    let t0 = Instant::now();
    let until = t0 + Duration::from_secs(1_350);
    // The first wait is armed, with nothing scored.
    assert!(keepwarm.background_wait(7, 10, until));
    assert_eq!(keepwarm.background_prior(7), Some((0, 0)));
    // A shorter request is another conversation that opened the same way.
    keepwarm.score_pending(7, Some(3), t0 + Duration::from_secs(60));
    assert_eq!(keepwarm.background_prior(7), Some((0, 0)));
    // Back while the cache lived.
    keepwarm.score_pending(7, Some(12), t0 + Duration::from_secs(1_300));
    assert_eq!(keepwarm.background_prior(7), Some((1, 0)));
    // Scored once: a later request has nothing pending.
    keepwarm.score_pending(7, Some(14), t0 + Duration::from_secs(9_000));
    assert_eq!(keepwarm.background_prior(7), Some((1, 0)));
    // Back after it lapsed.
    assert!(keepwarm.background_wait(7, 14, until));
    keepwarm.score_pending(7, None, until + Duration::from_secs(1));
    assert_eq!(keepwarm.background_prior(7), Some((1, 1)));
}

#[test]
fn waits_that_never_come_back_stop_being_pinged_and_one_that_does_restarts_it() {
    let keepwarm = KeepWarm::default();
    let t0 = Instant::now();
    let gone = |at: u64| t0 + Duration::from_secs(at);
    let arm = |at: u64| keepwarm.background_wait(1, 1, gone(at) + Duration::from_secs(1_350));
    assert!(arm(0), "the first background wait is pinged");
    keepwarm.score_pending(1, None, gone(5_000));
    assert!(
        arm(5_000),
        "one wait that did not come back does not decide"
    );
    keepwarm.score_pending(1, None, gone(10_000));
    assert!(!arm(10_000), "two did, and none came back");
    // Held back, but scored all the same: this one came back in time.
    keepwarm.score_pending(1, None, gone(10_100));
    assert_eq!(keepwarm.background_prior(1), Some((1, 2)));
    assert!(arm(10_200), "2/5 is not below a third");
}

#[test]
fn the_priors_are_bounded_by_the_tracker() {
    let keepwarm = KeepWarm::default();
    let until = Instant::now();
    for conversation in 0..crate::prefixcache::REMEMBER as u64 + 10 {
        keepwarm.background_wait(conversation, 1, until);
    }
    assert_eq!(keepwarm.priors_held(), crate::prefixcache::REMEMBER);
    assert_eq!(keepwarm.background_prior(0), None, "the oldest went first");
    assert!(
        keepwarm
            .background_prior(crate::prefixcache::REMEMBER as u64 + 9)
            .is_some()
    );
}
