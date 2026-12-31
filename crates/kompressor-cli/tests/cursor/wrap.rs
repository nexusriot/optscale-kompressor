//! `kompressor wrap cursor-agent`, against a stub agent.

use std::path::{Path, PathBuf};

use super::{Home, install};

/// A stub `cursor-agent` that records its arguments and what the plugin
/// directory held while it ran.
fn stub(home: &Home, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join("cursor-agent");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// AC-2.6: the stub gets `--plugin-dir <dir>` first, the directory holds the
/// plugin with absolute paths, no proxy is started, and the directory is gone
/// afterwards.
#[test]
fn wrap_hands_one_session_a_plugin_and_starts_no_proxy() {
    let home = Home::new();
    let log = home.path().join("stub.log");
    let bin = stub(
        &home,
        &format!(
            "echo \"$@\" > '{l}'; find \"$2\" -type f | sort >> '{l}'; cat \"$2/hooks/hooks.json\" >> '{l}'; exit 4",
            l = log.display()
        ),
    );
    let out = home
        .cmd()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .args(["wrap", "cursor-agent", "--config"])
        .arg(home.config_path())
        .args(["--", "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "the agent's status is ours");
    let recorded = std::fs::read_to_string(&log).unwrap();
    let first = recorded.lines().next().unwrap();
    assert!(first.starts_with("--plugin-dir /"), "{first}");
    assert!(first.ends_with(" -p hello"), "{first}");
    let dir = first.split_whitespace().nth(1).unwrap();
    for file in [".cursor-plugin/plugin.json", "hooks/hooks.json", "mcp.json"] {
        assert!(
            recorded.contains(&format!("{dir}/{file}")),
            "{file}: {recorded}"
        );
    }
    assert!(recorded.contains(" hook cursor --config '/"), "{recorded}");
    assert!(!Path::new(dir).exists(), "removed after the agent exits");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("proxy"), "no proxy: {stderr}");
    assert!(
        !home.path().join("k/logs").exists(),
        "no proxy log was opened"
    );
}

/// AC-2.8: with an install present, no second set of hooks is passed.
#[test]
fn wrap_adds_no_plugin_beside_an_install() {
    let home = Home::new();
    assert!(install(&home, &[]).status.success());
    let log = home.path().join("stub.log");
    let bin = stub(&home, &format!("echo \"$@\" > '{}'", log.display()));
    let out = home
        .cmd()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .args(["wrap", "cursor-agent", "--", "-p", "x"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "-p x");
    assert!(String::from_utf8_lossy(&out.stderr).contains("already installed"));
}

/// Cursor's updater can leave Grok Build under the name `cursor-agent`. It is
/// still started, and the session is told that nothing will be compressed.
#[test]
fn wrap_warns_when_cursor_agent_is_grok_build() {
    for (version, warned) in [
        ("grok 2.0.31 (6601fc1d2a9d) [unified]", true),
        ("2026.12.29-c9d2c23", false),
    ] {
        let home = Home::new();
        let bin = stub(
            &home,
            &format!("[ \"$1\" = --version ] && {{ echo '{version}'; exit 0; }}\nexit 4"),
        );
        let out = home
            .cmd()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .args(["wrap", "cursor-agent", "--", "-p", "x"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "started all the same: {stderr}");
        assert_eq!(stderr.contains("is Grok Build"), warned, "{stderr}");
    }
}
