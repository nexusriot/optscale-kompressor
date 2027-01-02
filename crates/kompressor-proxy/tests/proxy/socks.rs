//! Provider requests on a network whose way out is a SOCKS5 proxy.
//!
//! The upstream is put on a name only the test SOCKS5 server resolves
//! (`api.test`), so an answer at all proves the request went through it.

use kompressor_core::config::{Config, NetworkConfig};
use kompressor_core::network::testing::{Outcome, SocksServer};
use kompressor_proxy::UpstreamClient;
use serde_json::{Value, json};

use crate::support::{Harness, answering, anthropic_body, chat_body, responses_body};

/// The client `serve` builds: every provider's requests through `[network]`.
fn client(network: &NetworkConfig) -> UpstreamClient {
    network
        .outbound()
        .expect("a valid [network]")
        .apply(reqwest::Client::builder())
        .and_then(|builder| builder.build())
        .expect("an upstream client")
        .into()
}

async fn behind_socks(network: NetworkConfig) -> Harness {
    let upstream = client(&network);
    Harness::with_client(
        move |config: &mut Config| {
            config.proxy.allow_insecure_upstream = true;
            config.network = network;
            let upstream = &mut config.proxy.upstreams[0];
            upstream.base_url = upstream.base_url.replace("127.0.0.1", "api.test");
        },
        upstream,
    )
    .await
}

fn with_password(socks: &SocksServer, password: &str) -> NetworkConfig {
    NetworkConfig {
        socks5: socks.url(),
        socks5_username: "alice".into(),
        socks5_password: password.into(),
        no_proxy: vec![],
    }
}

/// One request in each shape the proxy serves: OpenAI Chat and Responses,
/// Anthropic Messages, Gemini `generateContent`, and Bedrock InvokeModel and
/// Converse. They share one upstream client, and this holds them to it: a
/// family given a client of its own would go direct and never be seen here.
#[tokio::test]
async fn every_provider_family_goes_through_the_socks5_proxy_with_its_password() {
    let gemini = json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]});
    let converse = json!({"messages": [{"role": "user", "content": [{"text": "hello"}]}]});
    let bedrock = json!({
        "anthropic_version": "bedrock-2023-05-31", "max_tokens": 64,
        "messages": [{"role": "user", "content": "hello"}]
    });
    let requests: [(&str, Value); 6] = [
        ("/v1/chat/completions", chat_body("a short tool result")),
        ("/v1/responses", responses_body("a short tool result")),
        ("/v1/messages", anthropic_body("a short tool result")),
        ("/v1beta/models/gemini-2.5-pro:generateContent", gemini),
        ("/model/anthropic.claude-sonnet-4-5/invoke", bedrock),
        ("/model/amazon.nova-pro-v1:0/converse", converse),
    ];
    for (path, body) in requests {
        let socks = SocksServer::with_password("alice", "s3cret");
        let harness = behind_socks(with_password(&socks, "s3cret")).await;
        answering(&harness).await;

        let reply = harness.post(path, &body).await;

        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
        assert_eq!(harness.upstream_bodies().await.len(), 1, "{path}");
        let port = harness.server.address().port();
        let seen = socks.seen();
        assert!(!seen.is_empty(), "{path} did not go through the proxy");
        for connection in seen {
            assert_eq!(connection.target, format!("api.test:{port}"), "{path}");
            assert_eq!(connection.outcome, Outcome::Connected, "{path}");
            assert_eq!(
                connection.credentials,
                Some(("alice".to_string(), "s3cret".to_string())),
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn a_rejected_socks5_password_is_a_502_and_nothing_reaches_the_provider() {
    let socks = SocksServer::with_password("alice", "s3cret");
    let harness = behind_socks(with_password(&socks, "wrong")).await;
    answering(&harness).await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body("a short tool result"))
        .await;

    assert_eq!(reply.status, 502, "{}", reply.text());
    assert!(harness.upstream_bodies().await.is_empty());
    assert_eq!(socks.seen()[0].outcome, Outcome::AuthRejected);
}

#[tokio::test]
async fn a_loopback_provider_is_reached_directly_with_a_socks5_proxy_set() {
    let socks = SocksServer::open();
    let network = NetworkConfig {
        socks5: socks.url(),
        ..NetworkConfig::default()
    };
    let upstream = client(&network);
    let harness = Harness::with_client(|config| config.network = network, upstream).await;
    answering(&harness).await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body("a short tool result"))
        .await;

    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(socks.seen().is_empty(), "{:?}", socks.seen());
}
