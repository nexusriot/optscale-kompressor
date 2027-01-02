use super::*;

#[test]
fn the_shell_matcher_reads_as_a_regular_expression() {
    assert!(matches_shell(&json!({"command": "x"})));
    assert!(matches_shell(&json!({"command": "x", "matcher": ""})));
    assert!(matches_shell(
        &json!({"command": "x", "matcher": "^Shell$"})
    ));
    assert!(matches_shell(
        &json!({"command": "x", "matcher": "Shell|Read"})
    ));
    assert!(!matches_shell(&json!({"command": "x", "matcher": "^MCP:"})));
    assert!(!matches_shell(&json!({"command": "x", "matcher": "Read"})));
}

#[test]
fn shadow_mode_watches_every_tool_and_compressing_mode_only_mcp() {
    let shadow = hook_entries("k hook cursor", true);
    let post = shadow.iter().find(|(e, _)| e == "postToolUse").unwrap();
    assert_eq!(post.1["matcher"], "");
    let live = hook_entries("k hook cursor", false);
    let post = live.iter().find(|(e, _)| e == "postToolUse").unwrap();
    assert_eq!(post.1["matcher"], "^MCP:");
    for (_, entry) in live {
        assert_eq!(entry["timeout"], TIMEOUT_S);
        assert!(entry.get("failClosed").is_none(), "never fail closed");
    }
}

#[test]
fn the_command_names_the_binary_and_its_configuration_absolutely() {
    let command = hook_command(Path::new("/opt/k"), Some(Path::new("/etc/c.toml")), false);
    if cfg!(windows) {
        assert_eq!(command, "\"/opt/k\" hook cursor --config \"/etc/c.toml\"");
    } else {
        assert_eq!(command, "'/opt/k' hook cursor --config '/etc/c.toml'");
    }
}

#[test]
fn an_entry_edited_since_install_is_not_removed() {
    let owned = Owned {
        section: "hooks".into(),
        key: "stop".into(),
        value: json!({"command": "a hook cursor", "timeout": 5}),
    };
    let mut doc: Map<String, Value> = serde_json::from_value(json!({
        "hooks": {"stop": [{"command": "a hook cursor", "timeout": 9}]}
    }))
    .unwrap();
    assert!(!remove_entry(&mut doc, &owned));
    assert_eq!(doc["hooks"]["stop"][0]["timeout"], 9);
}
