use super::*;

#[test]
fn a_failed_reinstall_restores_the_previous_hooks_server_and_ownership() {
    let home = Home::new();
    assert!(install(&home, &[]).status.success());
    let before = cursor_files(&home);
    let cli = home.path().join(".cursor/cli-config.json");
    std::fs::write(&cli, r#"{"permissions":{"allow":false}}"#).unwrap();
    assert!(
        !install(&home, &["--shadow", "--allow-list"])
            .status
            .success()
    );
    assert_eq!(cursor_files(&home), before);
    assert!(uninstall(&home).status.success());
    assert_eq!(cursor_files(&home), (None, None));
}

#[test]
fn malformed_servers_cannot_leave_hooks_installed_without_retrieval() {
    let home = Home::new();
    let dir = home.path().join(".cursor");
    std::fs::create_dir_all(&dir).unwrap();
    let text = r#"{"mcpServers":[]}"#;
    std::fs::write(dir.join("mcp.json"), text).unwrap();
    assert!(!install(&home, &[]).status.success());
    assert_eq!(cursor_files(&home), (None, Some(text.into())));
}

#[test]
fn a_matching_preexisting_server_belongs_to_the_user_even_after_edits() {
    let home = Home::new();
    let out = install(&home, &["--print"]);
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let dir = home.path().join(".cursor");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mcp.json");
    let mut servers = printed["mcp.json"].clone();
    std::fs::write(&path, servers.to_string()).unwrap();
    assert!(install(&home, &[]).status.success());
    servers["mcpServers"]["another"] = json!({"command":"other"});
    std::fs::write(&path, servers.to_string()).unwrap();
    assert!(uninstall(&home).status.success());
    assert_eq!(std::fs::read_to_string(path).unwrap(), servers.to_string());
}
