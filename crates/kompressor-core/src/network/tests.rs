//! Tests for the SOCKS5 route.

use super::testing::{Outcome, SocksServer, closed_port, http_origin};
use super::*;
use tokio::net::TcpListener;

fn network(socks5: &str) -> NetworkConfig {
    NetworkConfig {
        socks5: socks5.into(),
        ..NetworkConfig::default()
    }
}

#[test]
fn nothing_configured_is_direct() {
    let route = NetworkConfig::default().outbound().unwrap();
    assert!(route.is_direct());
    assert!(!route.proxies("api.anthropic.com"));
    assert_eq!(route.describe(), None);
}

#[test]
fn the_scheme_says_who_resolves_names() {
    let remote = network("socks5h://proxy:1081").outbound().unwrap();
    assert_eq!(remote.describe().unwrap(), "socks5h://proxy:1081");
    let local = network("socks5://10.0.0.1").outbound().unwrap();
    assert_eq!(local.describe().unwrap(), "socks5://10.0.0.1:1080");
}

#[test]
fn credentials_come_from_the_url_or_the_settings_and_never_show() {
    let inline = network("socks5h://al%40ice:p%3Ass@proxy:1080")
        .outbound()
        .unwrap();
    let proxy = inline.socks5.as_ref().unwrap();
    assert_eq!(proxy.auth, Some(("al@ice".to_string(), "p:ss".to_string())));
    assert_eq!(inline.describe().unwrap(), "socks5h://proxy:1080 as al@ice");
    assert!(!format!("{inline:?}").contains("p:ss"));

    let config = NetworkConfig {
        socks5: "socks5h://old:old@proxy".into(),
        socks5_username: "bob".into(),
        socks5_password: "hunter2".into(),
        no_proxy: vec![],
    };
    let route = config.outbound().unwrap();
    assert_eq!(
        route.socks5.as_ref().unwrap().auth,
        Some(("bob".to_string(), "hunter2".to_string()))
    );
    assert!(!format!("{config:?}").contains("hunter2"));
    assert!(!format!("{config:?}").contains(":old@"));
}

#[test]
fn bad_settings_are_refused() {
    for bad in [
        "http://proxy:3128",
        "socks4://proxy",
        "proxy:1080",
        "socks5h://proxy:1080/path",
        "socks5h://:pass@proxy",
    ] {
        assert!(network(bad).outbound().is_err(), "{bad}");
    }
    let orphan = NetworkConfig {
        socks5_password: "x".into(),
        ..NetworkConfig::default()
    };
    assert!(orphan.outbound().is_err());
    let bad_bypass = NetworkConfig {
        socks5: "socks5h://proxy".into(),
        no_proxy: vec!["10.0.0.0/40".into()],
        ..NetworkConfig::default()
    };
    assert!(bad_bypass.outbound().is_err());
}

#[test]
fn loopback_and_listed_hosts_go_direct() {
    let config = NetworkConfig {
        socks5: "socks5h://proxy".into(),
        no_proxy: vec![
            ".internal".into(),
            "minio.example.com".into(),
            "10.0.0.0/8".into(),
            "fd00::/8".into(),
            "192.168.1.7".into(),
        ],
        ..NetworkConfig::default()
    };
    let route = config.outbound().unwrap();
    for direct in [
        "localhost",
        "app.localhost",
        "127.0.0.1",
        "127.8.9.10",
        "::1",
        "[::1]",
        "internal",
        "s3.internal",
        "MinIO.Example.Com",
        "eu.minio.example.com",
        "10.20.30.40",
        "[fd12::1]",
        "192.168.1.7",
    ] {
        assert!(!route.proxies(direct), "{direct} should be direct");
    }
    for proxied in [
        "api.anthropic.com",
        "notinternal",
        "example.com",
        "11.0.0.1",
        "192.168.1.8",
        "2001:db8::1",
    ] {
        assert!(route.proxies(proxied), "{proxied} should be proxied");
    }
    let everything = NetworkConfig {
        socks5: "socks5h://proxy".into(),
        no_proxy: vec!["*".into()],
        ..NetworkConfig::default()
    };
    assert!(!everything.outbound().unwrap().proxies("api.anthropic.com"));
}

#[test]
fn bypass_entries_that_are_not_hosts_are_refused() {
    for bad in [
        "",
        "a/b",
        "host:80",
        "10.0.0.1/x",
        "::1/129",
        "two words",
        "host,*",
        ".*",
    ] {
        let config = NetworkConfig {
            socks5: "socks5h://proxy".into(),
            no_proxy: vec![bad.into()],
            ..NetworkConfig::default()
        };
        assert!(config.outbound().is_err(), "{bad:?}");
    }
}

#[test]
fn credentials_longer_than_rfc_1929_allows_are_refused() {
    let config = NetworkConfig {
        socks5: "socks5h://proxy".into(),
        socks5_username: "u".repeat(256),
        socks5_password: "p".into(),
        no_proxy: vec![],
    };
    assert!(config.outbound().is_err());
}

#[test]
fn an_ipv6_proxy_is_written_with_brackets() {
    let route = network("socks5h://[2001:db8::1]:1081").outbound().unwrap();
    assert_eq!(route.describe().unwrap(), "socks5h://[2001:db8::1]:1081");
    assert_eq!(host_port("::1", 80), "[::1]:80");
    assert_eq!(host_port("example.com", 80), "example.com:80");
}

#[test]
fn percent_escapes_decode_and_anything_else_is_kept() {
    assert_eq!(percent_decode("a%40b%3a"), b"a@b:");
    assert_eq!(percent_decode("100%"), b"100%");
    assert_eq!(percent_decode("%zz%4"), b"%zz%4");
}

#[test]
fn a_password_in_a_url_is_redacted_for_display() {
    assert_eq!(
        redact_url_password("socks5h://u:secret@proxy:1080"),
        "socks5h://u:<redacted>@proxy:1080"
    );
    assert_eq!(redact_url_password("socks5h://proxy"), "socks5h://proxy");
    assert_eq!(redact_url_password(""), "");
}

fn through(server: &SocksServer) -> Outbound {
    network(&server.url()).outbound().unwrap()
}

#[tokio::test]
async fn connects_through_the_proxy_with_a_password_and_remote_dns() {
    let origin = http_origin("hello through socks");
    let server = SocksServer::with_password("alice", "s3cret");
    let route = NetworkConfig {
        socks5: server.url(),
        socks5_username: "alice".into(),
        socks5_password: "s3cret".into(),
        no_proxy: vec![],
    }
    .outbound()
    .unwrap();
    let mut stream = route.connect("origin.test", origin).await.unwrap().unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: origin.test\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.ends_with("hello through socks"), "{reply}");
    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].methods, vec![0, 2], "no-auth and username/password");
    assert_eq!(
        seen[0].credentials,
        Some(("alice".to_string(), "s3cret".to_string()))
    );
    // The name, not an address: the proxy resolved it.
    assert_eq!(seen[0].target, format!("origin.test:{origin}"));
}

#[tokio::test]
async fn without_credentials_only_no_auth_is_offered() {
    let origin = http_origin("ok");
    let server = SocksServer::open();
    let mut stream = through(&server)
        .connect("origin.test", origin)
        .await
        .unwrap()
        .unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.ends_with("ok"), "{reply}");
    assert_eq!(server.seen()[0].methods, vec![0]);
    assert_eq!(server.seen()[0].credentials, None);
}

#[tokio::test]
async fn socks5_without_h_resolves_here_and_sends_an_address() {
    // The handshake itself, since `connect` never proxies a name that
    // resolves on this machine without a resolver of its own: loopback.
    let server = SocksServer::open();
    let proxy = Socks5 {
        host: "127.0.0.1".into(),
        port: server
            .address()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap(),
        remote_dns: false,
        auth: None,
    };
    let origin = http_origin("ok");
    let mut stream = TcpStream::connect(server.address()).await.unwrap();
    // "localhost" may resolve to ::1 first, where the origin is not
    // listening; either way what went over the wire is an address.
    let _ = handshake(&mut stream, &proxy, "localhost", origin).await;
    let target = &server.seen()[0].target;
    let host = target.rsplit_once(':').unwrap().0.trim_matches(['[', ']']);
    assert!(
        host.parse::<IpAddr>().is_ok(),
        "sent {target}, not an address"
    );
}

#[tokio::test]
async fn a_wrong_password_says_so() {
    let server = SocksServer::with_password("alice", "s3cret");
    let route = network(&format!("socks5h://alice:wrong@{}", server.address()))
        .outbound()
        .unwrap();
    let error = route
        .connect("origin.test", 443)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(
        error.to_string().contains("rejected the username"),
        "{error}"
    );
    assert_eq!(server.seen()[0].outcome, Outcome::AuthRejected);
}

#[tokio::test]
async fn a_proxy_that_wants_credentials_we_lack_says_so() {
    let server = SocksServer::with_password("alice", "s3cret");
    let error = through(&server)
        .connect("origin.test", 443)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("requires a username"), "{error}");
    assert_eq!(server.seen()[0].methods, vec![0]);
}

#[tokio::test]
async fn an_unreachable_origin_is_reported_from_the_proxy() {
    let server = SocksServer::open();
    let port = closed_port();
    let error = through(&server)
        .connect("origin.test", port)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    assert!(
        error
            .to_string()
            .contains(&format!("could not connect to origin.test:{port}")),
        "{error}"
    );
    assert_eq!(server.seen()[0].outcome, Outcome::Unreachable);
}

#[tokio::test]
async fn an_unreachable_proxy_is_an_error_not_a_direct_connection() {
    let origin = http_origin("ok");
    let route = network(&format!("socks5h://127.0.0.1:{}", closed_port()))
        .outbound()
        .unwrap();
    // An address that is not loopback but that this machine can reach
    // directly would show a fallback; there is none, so the error is
    // what is asserted: it names the proxy, not the origin.
    let error = route
        .connect("origin.test", origin)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("could not reach the SOCKS5 proxy"),
        "{error}"
    );
}

#[tokio::test]
async fn something_that_is_not_a_socks5_proxy_is_reported_as_such() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
    });
    let error = network(&format!("socks5h://127.0.0.1:{port}"))
        .outbound()
        .unwrap()
        .connect("origin.test", 80)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(
        error.to_string().contains("not answer as SOCKS5"),
        "{error}"
    );
}

#[tokio::test]
async fn loopback_is_left_to_the_caller() {
    let route = network("socks5h://127.0.0.1:9").outbound().unwrap();
    assert!(route.connect("127.0.0.1", 80).await.is_none());
    assert!(route.connect("localhost", 80).await.is_none());
    assert!(route.connect("[::1]", 80).await.is_none());
    assert!(
        Outbound::direct()
            .connect("example.com", 80)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn an_http_client_goes_through_the_proxy_with_its_password() {
    let origin = http_origin("via reqwest");
    let server = SocksServer::with_password("alice", "s3cret");
    let route = NetworkConfig {
        socks5: server.url(),
        socks5_username: "alice".into(),
        socks5_password: "s3cret".into(),
        no_proxy: vec![],
    }
    .outbound()
    .unwrap();
    let client = route
        .apply(reqwest::Client::builder())
        .unwrap()
        .build()
        .unwrap();
    let body = client
        .get(format!("http://origin.test:{origin}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "via reqwest");
    assert_eq!(server.connected(), [format!("origin.test:{origin}")]);
    assert_eq!(
        server.seen()[0].credentials,
        Some(("alice".to_string(), "s3cret".to_string()))
    );
}

#[tokio::test]
async fn an_http_client_reaches_loopback_directly() {
    let origin = http_origin("direct");
    let server = SocksServer::open();
    let client = through(&server)
        .apply(reqwest::Client::builder())
        .unwrap()
        .build()
        .unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let body = client
            .get(format!("http://{host}:{origin}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "direct");
    }
    assert!(server.seen().is_empty(), "{:?}", server.seen());
}

#[tokio::test]
async fn an_http_client_with_a_wrong_password_fails_rather_than_going_direct() {
    let origin = http_origin("should not be reached");
    let server = SocksServer::with_password("alice", "s3cret");
    let route = network(&format!("socks5h://alice:wrong@{}", server.address()))
        .outbound()
        .unwrap();
    let client = route
        .apply(reqwest::Client::builder())
        .unwrap()
        .build()
        .unwrap();
    let error = client
        .get(format!("http://origin.test:{origin}/"))
        .send()
        .await
        .unwrap_err();
    assert!(error.is_connect(), "{error:?}");
    assert_eq!(server.seen()[0].outcome, Outcome::AuthRejected);
}

#[test]
fn a_blocking_http_client_goes_through_the_proxy() {
    let origin = http_origin("via blocking");
    let server = SocksServer::with_password("alice", "s3cret");
    let route = network(&format!("socks5h://alice:s3cret@{}", server.address()))
        .outbound()
        .unwrap();
    let client = route
        .apply_blocking(reqwest::blocking::Client::builder())
        .unwrap()
        .build()
        .unwrap();
    let body = client
        .get(format!("http://origin.test:{origin}/"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(body, "via blocking");
    assert_eq!(server.connected(), [format!("origin.test:{origin}")]);
}

#[test]
fn a_direct_route_leaves_a_client_builder_alone() {
    Outbound::direct()
        .apply(reqwest::Client::builder())
        .unwrap()
        .build()
        .unwrap();
    Outbound::direct()
        .apply_blocking(reqwest::blocking::Client::builder())
        .unwrap()
        .build()
        .unwrap();
}

#[tokio::test]
async fn http_bypass_honors_absolute_dns_names_and_bracketed_networks() {
    let origin = http_origin("direct");
    let server = SocksServer::open();
    let route = NetworkConfig {
        socks5: server.url(),
        no_proxy: vec![".INTERNAL.".into(), "[::1]/128".into()],
        ..NetworkConfig::default()
    }
    .outbound()
    .unwrap();
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
    for name in ["service.internal", "service.internal.", "localhost."] {
        builder = builder.resolve(name, ([127, 0, 0, 1], origin).into());
    }
    let client = route.apply(builder).unwrap().build().unwrap();
    for host in ["service.internal", "service.internal.", "localhost."] {
        let response = client
            .get(format!("http://{host}:{origin}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "direct");
    }
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn http_wildcard_and_bracketed_ipv6_bypass_literal_ips() {
    // Bind locally, and use a mapped address so this never needs external DNS.
    let origin = http_origin("direct");
    let server = SocksServer::open();
    for entry in ["*", "[::ffff:127.0.0.1]/128"] {
        let route = NetworkConfig {
            socks5: server.url(),
            no_proxy: vec![entry.into()],
            ..NetworkConfig::default()
        }
        .outbound()
        .unwrap();
        let client = route
            .apply(reqwest::Client::builder())
            .unwrap()
            .build()
            .unwrap();
        let response = client
            .get(format!("http://[::ffff:127.0.0.1]:{origin}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "direct");
        assert!(server.seen().is_empty(), "{entry}");
    }
}
