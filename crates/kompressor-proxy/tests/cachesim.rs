//! The simulated provider cache itself: the cases it shares with its Python
//! half, and what it does on the wire. What the proxy saves against it is
//! `tests/cachesavings.rs`.

mod support;

use serde_json::{Value, json};
use support::cachesim::CacheSim;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer};

/// One case per rule of the model. `scripts/bench/promptcache.py` runs the same
/// file, so a rule changed in one of the two fails the other. Expectations are
/// in blocks, which do not depend on how tokens are estimated.
#[test]
fn every_vector_the_python_model_is_held_to() {
    let cases: Value =
        serde_json::from_str(include_str!("../../../fixtures/cachesim-vectors.json")).unwrap();
    let cases = cases.as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let mut sim = CacheSim::new().strict();
        for (number, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            sim = sim.with_first_byte(step["first_byte_ms"].as_u64().unwrap_or(0));
            sim.at_ms(step["at_ms"].as_u64().unwrap());
            let got = match sim.try_bill(&step["body"]) {
                Ok(usage) => json!({"read_blocks": usage.read_blocks,
                                    "written_to_block": usage.written_to_block, "status": 200}),
                Err(_) => json!({"status": 400}),
            };
            assert_eq!(got, step["expect"], "{}, step {number}", case["name"]);
        }
    }
}

fn opening() -> Value {
    json!({"model": "claude-opus-5-6", "max_tokens": 16, "messages": [
        {"role": "user", "content": [{"type": "text", "text": "x".repeat(4_000),
                                      "cache_control": {"type": "ephemeral"}}]}]})
}

/// Five sessions that start at once with one opening each pay for it, and five
/// that start once the first has been answered do not.
#[tokio::test]
async fn an_entry_is_served_only_once_its_response_has_started() {
    let sim = CacheSim::new().with_first_byte(500);
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(sim.clone())
        .mount(&server)
        .await;
    let (client, body) = (reqwest::Client::new(), opening());
    let ask = || async {
        let sent = client.post(server.uri()).json(&body).send().await.unwrap();
        sent.json::<Value>().await.unwrap()["usage"]["cache_read_input_tokens"]
            .as_u64()
            .unwrap()
    };
    let began = std::time::Instant::now();
    let reads: [u64; 5] = tokio::join!(ask(), ask(), ask(), ask(), ask()).into();
    assert_eq!(
        reads, [0; 5],
        "none can read what none has been answered for"
    );
    assert!(began.elapsed() >= std::time::Duration::from_millis(500));

    let sim = CacheSim::new().with_first_byte(500);
    let usage: Vec<_> = (0..5)
        .map(|n| {
            sim.at_ms(n * 600);
            sim.bill(&body)
        })
        .collect();
    assert!(usage[0].read == 0 && usage[0].write_5m > 0);
    for later in &usage[1..] {
        assert_eq!((later.read, later.write_5m), (usage[0].frontier, 0));
    }
}

/// A saving must not look larger than it is because a model was not known.
#[test]
fn an_unknown_model_is_priced_as_the_dearest_and_a_routed_one_as_itself() {
    use support::cachesim::Prices;
    let dollars = |model: &str| {
        let prices = Prices::for_model(model);
        [prices.fresh, prices.read, prices.write_5m, prices.write_1h]
    };
    assert_eq!(dollars("claude-opus-5-6"), [4.0, 0.2, 5.0, 8.0]);
    assert_eq!(
        dollars("anthropic/claude-opus-5-6"),
        dollars("claude-opus-5-6")
    );
    assert_eq!(dollars("some-model"), [10.0, 1.0, 12.5, 20.0]);
}
