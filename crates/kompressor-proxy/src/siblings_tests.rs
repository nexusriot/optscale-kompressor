use serde_json::json;

use super::*;

/// About 5,000 tokens of instructions, marked, behind a billing line that is
/// never the same twice.
fn body(words: &str, billing: u32) -> Value {
    json!({
        "model": "claude-opus-5-6",
        "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
        "system": [
            {"type": "text", "text": format!("x-anthropic-billing-header: cch={billing}")},
            {"type": "text", "text": words.repeat(20_000 / words.len()),
             "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": format!("Today is day {billing}.")}
        ],
        "messages": [{"role": "user", "content": "Go."}]
    })
}

fn headers(key: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", key.parse().unwrap());
    headers
}

fn scope<'a>(tenant: &'a str, model: &'a str, headers: &'a HeaderMap) -> Scope<'a> {
    Scope {
        tenant,
        upstream: ("anthropic", "https://api.anthropic.com"),
        model,
        headers,
    }
}

#[test]
fn an_opening_is_what_the_client_marked_and_not_its_billing_line() {
    let one = Opening::of(&body("Be careful. ", 1)).unwrap();
    assert_eq!(Some(one), Opening::of(&body("Be careful. ", 2)));
    assert_ne!(
        Some(one),
        Opening::of(&body("Be quick. ", 1)),
        "other instructions"
    );

    let mut hour = body("Be careful. ", 1);
    hour["system"][1]["cache_control"]["ttl"] = json!("1h");
    let hour = Opening::of(&hour).unwrap();
    assert_ne!(one.hash, hour.hash);
    assert_eq!(hour.lifetime.as_secs(), 3_600);

    let mut unmarked = body("Be careful. ", 1);
    unmarked["system"][1]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
    assert_eq!(Opening::of(&unmarked), None);

    let mut small = body("Be careful. ", 1);
    small["system"][1]["text"] = json!("Be careful.");
    assert_eq!(Opening::of(&small), None);

    let mut under_way = body("Be careful. ", 1);
    under_way["messages"] = json!([{"role": "user", "content": "Go."},
        {"role": "assistant", "content": "Done."}, {"role": "user", "content": "Again."}]);
    assert_eq!(Opening::of(&under_way), None);
}

#[test]
fn nobody_waits_for_another_tenant_credential_or_model() {
    let siblings = Arc::new(Siblings::default());
    let opening = Opening::of(&body("Be careful. ", 1)).unwrap();
    let (mine, theirs) = (headers("a"), headers("b"));
    let mut beta = headers("a");
    beta.insert("anthropic-beta", "context-1m".parse().unwrap());
    let mut leads = Vec::new();
    for scope in [
        scope("t", "claude-opus-5-6", &mine),
        scope("t", "claude-opus-5-6", &theirs),
        scope("t", "claude-opus-5-6", &beta),
        scope("t", "claude-opus-5-5", &mine),
        scope("u", "claude-opus-5-6", &mine),
    ] {
        match siblings.enter(&scope, opening) {
            Some(Place::First(lead)) => leads.push(lead),
            _ => panic!("each has a cache of its own"),
        }
    }
    let same = siblings.enter(&scope("t", "claude-opus-5-6", &mine), opening);
    assert!(matches!(same, Some(Place::Behind(_))));
}

#[test]
fn an_opening_answered_is_warm_and_one_that_failed_is_written_again() {
    let siblings = Arc::new(Siblings::default());
    let opening = Opening::of(&body("Be careful. ", 1)).unwrap();
    let headers = headers("a");
    let enter = || siblings.enter(&scope("t", "claude-opus-5-6", &headers), opening);
    let Some(Place::First(lead)) = enter() else {
        panic!("nobody is ahead");
    };
    lead.answered(false);
    let Some(Place::First(lead)) = enter() else {
        panic!("the first one failed, so this one writes it");
    };
    lead.answered(true);
    assert!(enter().is_none(), "warm: nobody waits");
}

#[tokio::test]
async fn a_leader_that_is_dropped_lets_everyone_go_at_once() {
    let siblings = Arc::new(Siblings::default());
    let opening = Opening::of(&body("Be careful. ", 1)).unwrap();
    let headers = headers("a");
    let enter = || siblings.enter(&scope("t", "claude-opus-5-6", &headers), opening);
    let Some(Place::First(lead)) = enter() else {
        panic!("nobody is ahead");
    };
    let mut waiting = Vec::new();
    for _ in 0..4 {
        let Some(Place::Behind(mut behind)) = enter() else {
            panic!("somebody is");
        };
        let siblings = siblings.clone();
        waiting.push(tokio::spawn(async move {
            behind.hold(&siblings, Duration::from_secs(60)).await;
            behind
        }));
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(waiting.iter().all(|one| !one.is_finished()));
    let dropped = Instant::now();
    drop(lead);
    for one in waiting {
        let behind = one.await.unwrap();
        let mut row = PrefixObservation::default();
        behind.file(&mut row);
        assert_eq!(row.sibling.as_deref(), Some("held"));
        assert!(row.sibling_wait_ms.unwrap() >= 30);
        assert!(row.sibling_opening >= 4_096);
    }
    assert!(dropped.elapsed() < Duration::from_millis(50));
    let (held, timed_out, waited) = siblings.counts();
    assert_eq!((held, timed_out), (4, 0));
    assert!(waited >= 4 * 30);
}

#[tokio::test]
async fn nobody_waits_longer_than_allowed() {
    let siblings = Arc::new(Siblings::default());
    let opening = Opening::of(&body("Be careful. ", 1)).unwrap();
    let headers = headers("a");
    let enter = || siblings.enter(&scope("t", "claude-opus-5-6", &headers), opening);
    let Some(Place::First(_lead)) = enter() else {
        panic!("nobody is ahead");
    };
    let Some(Place::Behind(mut behind)) = enter() else {
        panic!("somebody is");
    };
    let began = Instant::now();
    behind.hold(&siblings, Duration::from_millis(40)).await;
    let waited = began.elapsed();
    assert!(
        (Duration::from_millis(40)..Duration::from_millis(90)).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(siblings.counts().1, 1);
}
