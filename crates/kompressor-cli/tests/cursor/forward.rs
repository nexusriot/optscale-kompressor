//! Sending what the hooks recorded to a service: docs/DESIGN.md §14.1b,
//! against a real service on a real port.

use std::net::TcpListener;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

/// A service with a home of its own, as another account's is.
struct Service {
    home: Home,
    url: String,
    child: Option<Child>,
}

impl Service {
    fn new(extra: &str) -> Service {
        let home = Home::new();
        let (api, stats) = (free_address(), free_address());
        home.config(&format!(
            "{extra}\n[server]\nlisten = \"{api}\"\nstats_listen = \"{stats}\"\n"
        ));
        Service {
            home,
            url: format!("http://{stats}"),
            child: None,
        }
    }

    fn taking() -> Service {
        let mut service = Service::new("[stats.ingest]\nenabled = true");
        service.start();
        service
    }

    fn start(&mut self) {
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_kompressor"))
            .args(["serve", "--api", "--config"])
            .arg(self.home.config_path())
            .env("HOME", self.home.path())
            .env_remove("KOMPRESSOR_CONFIG")
            .current_dir(self.home.path())
            .stdout(std::fs::File::create(self.home.path().join("service.log")).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let address = self.url.trim_start_matches("http://").to_string();
        wait_for("the service to listen", || {
            std::net::TcpStream::connect(&address).is_ok()
        });
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn results(&self) -> i64 {
        kompressor_stats::StatsReader::open(self.home.path().join("stats.db"))
            .and_then(|reader| reader.by_tool("", 0, i64::MAX, None))
            .map(|rows| rows.iter().map(|row| row.results).sum())
            .unwrap_or(0)
    }
}

/// An address of this test run's own. Not port 0 and its answer: that is from
/// the range outgoing connections use, and another test's could take it
/// between here and the service binding it.
fn free_address() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let base = 10_000 + (std::process::id() as usize % 500) * 40;
    loop {
        let port = base + NEXT.fetch_add(1, Ordering::SeqCst);
        let address = format!("127.0.0.1:{port}");
        if TcpListener::bind(&address).is_ok() {
            return address;
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = std::fs::read_to_string(self.home.path().join("service.log"));
            eprintln!("the service said: {}", log.unwrap_or_default());
        }
        self.stop();
    }
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The configuration of hooks that send to `url`.
fn sending(url: &str) -> Home {
    let home = Home::new();
    home.config(&format!(
        "[hooks.forward]\nurl = \"{url}\"\ninterval = \"1s\"\n"
    ));
    home
}

fn mcp_result(home: &Home) {
    let event = json!({
        "hook_event_name": "postToolUse",
        "conversation_id": "a-conversation",
        "model": "m",
        "tool_name": "MCP:search",
        "tool_use_id": "t1",
        "tool_output": json!({"content": [{"type": "text",
            "text": "2026-11-25T10:00:00Z INFO compiling crate ok\n".repeat(300)}]}).to_string(),
    });
    let (_, code, _) = home.hook(event.to_string().as_bytes());
    assert_eq!(code, 0);
}

fn forward(home: &Home, args: &[&str]) -> (bool, String) {
    let out = home
        .cmd()
        .args(["stats", "forward", "--config"])
        .arg(home.config_path())
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text.into_owned())
}

/// Whatever is stopped, each row is there once.
#[test]
fn what_a_stopped_service_missed_arrives_once() {
    let mut service = Service::taking();
    let home = sending(&service.url);
    mcp_result(&home);
    let (ok, text) = forward(&home, &[]);
    assert!(ok && text.contains("1 new"), "{text}");

    service.stop();
    mcp_result(&home);
    mcp_result(&home);
    let (ok, text) = forward(&home, &[]);
    assert!(!ok && text.contains("could not reach"), "{text}");
    let status = home
        .cmd()
        .args(["hook", "status", "cursor", "--config"])
        .arg(home.config_path())
        .output()
        .unwrap();
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(status.contains("2 rows waiting"), "{status}");
    assert!(status.contains("last attempt failed"), "{status}");

    service.start();
    let (ok, text) = forward(&home, &[]);
    assert!(ok && text.contains("2 new"), "{text}");
    let (_, text) = forward(&home, &["--from-start"]);
    assert!(text.contains("0 new, 3 already there"), "{text}");
    assert_eq!(service.results(), 3);
}

/// Only `stop` connects, and a service that never answers holds it for
/// no longer than its budget.
#[test]
fn a_tool_result_never_waits_for_the_service() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let seen = connections.clone();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for stream in silent.incoming().flatten() {
            seen.fetch_add(1, Ordering::SeqCst);
            open.push(stream);
        }
    });
    let home = sending(&url);
    mcp_result(&home);
    for event in ["sessionStart", "preToolUse-Shell", "postToolUse-Shell"] {
        home.hook(&fixture(event));
    }
    assert_eq!(connections.load(Ordering::SeqCst), 0);

    let started = Instant::now();
    let (reply, code, stderr) = home.hook(&fixture("stop-desktop"));
    let took = started.elapsed();
    assert_eq!((reply, code), (json!({}), 0));
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert!(stderr.contains("statistics were not sent"), "{stderr}");
    assert!(took < Duration::from_secs(3), "{took:?}");
}

/// The proxy a Claude Code setup exports is not used.
#[test]
fn a_proxy_in_the_environment_is_not_used() {
    let service = Service::taking();
    let home = sending(&service.url);
    mcp_result(&home);
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", trap.local_addr().unwrap());
    let mut command = home.cmd();
    for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env(name, &proxy);
    }
    let out = command
        .args(["stats", "forward", "--config"])
        .arg(home.config_path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(trap.accept().is_err(), "the proxy was dialled");
    assert_eq!(service.results(), 1);
}

#[test]
fn the_stop_hook_sends_the_turn_and_its_usage() {
    let service = Service::taking();
    let home = sending(&service.url);
    mcp_result(&home);
    home.hook(&fixture("stop-desktop"));
    let report = kompressor_stats::StatsReader::open(service.home.path().join("stats.db"))
        .unwrap()
        .cursor("", 0, i64::MAX, None)
        .unwrap();
    assert_eq!(report.tools[0].tool, "MCP:search");
    assert_eq!(report.conversations[0].input_tokens, 103_689);
    assert_eq!(report.conversations[0].conversation.len(), 16);
}

#[test]
fn the_tool_server_sends_while_it_runs_and_once_more_on_its_way_out() {
    let service = Service::taking();
    let home = sending(&service.url);
    let mut server = std::process::Command::new(env!("CARGO_BIN_EXE_kompressor"))
        .args(["mcp", "serve", "--config"])
        .arg(home.config_path())
        .env("HOME", home.path())
        .env_remove("KOMPRESSOR_CONFIG")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "t", "version": "0"}}});
    writeln!(server.stdin.as_mut().unwrap(), "{hello}").unwrap();
    mcp_result(&home);
    wait_for("the background sender", || service.results() == 1);
    mcp_result(&home);
    drop(server.stdin.take());
    server.wait().unwrap();
    assert_eq!(service.results(), 2);
}

#[test]
fn hooks_that_share_the_services_database_are_not_counted_twice() {
    let service = Service::taking();
    let home = Home::new();
    std::fs::write(
        home.config_path(),
        format!(
            "[refs]\npath = {:?}\n[stats]\npath = {:?}\n[hooks.forward]\nurl = {:?}\n",
            home.path().join("refs.db").display().to_string(),
            service.home.path().join("stats.db").display().to_string(),
            service.url,
        ),
    )
    .unwrap();
    mcp_result(&home);
    let (ok, text) = forward(&home, &[]);
    assert!(
        !ok && text.contains("already in this service's own database"),
        "{text}"
    );
    assert_eq!(service.results(), 1);
}

#[test]
fn a_dry_run_prints_the_document_and_sends_nothing() {
    let service = Service::taking();
    let home = sending(&service.url);
    mcp_result(&home);
    let (ok, text) = forward(&home, &["--dry-run"]);
    assert!(ok && text.contains("\"MCP:search\""), "{text}");
    assert!(
        !text.contains("a-conversation") && !text.contains("compiling crate"),
        "{text}"
    );
    assert_eq!(service.results(), 0);
    assert!(forward(&home, &[]).1.contains("1 new"));
}

fn install(home: &Home, args: &[&str]) -> (bool, String) {
    let out = home
        .cmd()
        .args(["hook", "install", "cursor", "--config"])
        .arg(home.config_path())
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn install_keeps_the_address_beside_the_users_file_and_uninstall_removes_it() {
    let service = Service::taking();
    let home = Home::new();
    let before = std::fs::read(home.config_path()).unwrap();
    let overlay = home.path().join("kompressor.d/90-hooks-forward.toml");

    let (ok, text) = install(&home, &["--forward", &service.url]);
    assert!(ok && text.contains("statistics are sent to"), "{text}");
    assert!(overlay.exists());
    assert_eq!(std::fs::read(home.config_path()).unwrap(), before);
    mcp_result(&home);
    // No --config: the install knows which one.
    let out = home.cmd().args(["stats", "forward"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("1 new"),
        "{out:?}"
    );

    assert!(install(&home, &[]).0);
    assert!(overlay.exists(), "a reinstall keeps sending");
    assert!(install(&home, &["--forward", ""]).0);
    assert!(!overlay.exists());
    assert!(install(&home, &["--forward", &service.url]).0);
    let out = home.cmd().args(["hook", "uninstall", "cursor"]).output();
    assert!(out.unwrap().status.success());
    assert!(!overlay.parent().unwrap().exists());
    assert_eq!(std::fs::read(home.config_path()).unwrap(), before);
}

#[test]
fn install_refuses_an_address_that_would_not_work() {
    let mut off = Service::new("");
    off.start();
    let home = Home::new();
    for (url, why) in [
        (off.url.as_str(), "stats.ingest.enabled is off"),
        ("http://127.0.0.1:1", "could not reach"),
        ("http://192.0.2.1:8818", "loopback"),
        ("https://example.com", "loopback"),
    ] {
        let (ok, text) = install(&home, &["--forward", url]);
        assert!(!ok && text.contains(why), "{url}: {text}");
    }
    assert!(!home.path().join(".cursor/hooks.json").exists());
    assert!(!home.path().join("kompressor.d").exists());
}

/// An open listener without a key would let the network write statistics.
#[test]
fn an_open_service_without_keys_does_not_start_taking_them() {
    let home = Home::new();
    let check = |extra: &str| {
        home.config(extra);
        let out = home
            .cmd()
            .arg("check-config")
            .arg("--config")
            .arg(home.config_path())
            .output()
            .unwrap();
        (
            out.status.success(),
            (String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr))
                .into_owned(),
        )
    };
    let (ok, text) = check("[stats.ingest]\nenabled = true\n[server]\nlisten = \"0.0.0.0:8790\"\n");
    assert!(!ok && text.contains("listen on loopback"), "{text}");
    let (ok, text) = check("[hooks.forward]\nkey = \"sk-very-secret\"\n");
    assert!(ok && !text.contains("sk-very-secret"), "{text}");
}
