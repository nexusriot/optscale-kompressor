//! `kompressor hook status cursor`, and what else answers the same events.

use super::*;

/// The other hooks files Cursor reads besides `own`: the user's, the
/// current workspace's and the enterprise one, whichever of them `own` is not.
pub(super) fn other_hook_files(own: &Path) -> Vec<PathBuf> {
    // The same file named two ways — `~/.cursor/hooks.json` is also the
    // workspace file when the workspace is the home directory. Compared by
    // directory, because the file itself may not exist yet.
    let same = |a: &Path, b: &Path| {
        let dir = |p: &Path| p.parent().and_then(|d| std::fs::canonicalize(d).ok());
        a == b || (a.file_name() == b.file_name() && dir(a).is_some() && dir(a) == dir(b))
    };
    let mut files = Vec::new();
    if let Some(home) = crate::hook::cursor::cursor_home() {
        files.push(home.join("hooks.json"));
    }
    if let Ok(here) = std::env::current_dir() {
        files.push(here.join(".cursor").join("hooks.json"));
    }
    files.push(PathBuf::from("/etc/cursor/hooks.json"));
    let mut out: Vec<PathBuf> = Vec::new();
    for file in files {
        if !same(&file, own) && !out.iter().any(|seen| same(seen, &file)) {
            out.push(file);
        }
    }
    out
}

/// Every hook entry in a hooks file, with its event. Empty when the file is
/// absent or unreadable.
pub(super) fn hook_entries_in(path: &Path) -> Vec<(String, Value)> {
    read_text(path)
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|doc| doc.get("hooks").and_then(Value::as_object).cloned())
        .map(|hooks| {
            hooks
                .into_iter()
                .filter_map(|(event, list)| Some((event, list.as_array()?.clone())))
                .flat_map(|(event, list)| list.into_iter().map(move |e| (event.clone(), e)))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether hooks of ours are registered where a session started here would
/// read them — at user level or in this workspace, by an install or by hand:
/// a `wrap` session would then get every hook twice.
pub(crate) fn installed_for_user() -> bool {
    if let Ok(here) = std::env::current_dir()
        && hook_entries_in(&here.join(".cursor").join("hooks.json"))
            .iter()
            .any(|(_, e)| is_ours(e))
    {
        return true;
    }
    let Ok(scope) = scope(false) else {
        return false;
    };
    if scope.sidecar.exists() {
        return true;
    }
    read_text(&scope.cursor_dir.join("hooks.json"))
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|doc| doc.get("hooks").cloned())
        .and_then(|hooks| hooks.as_object().cloned())
        .is_some_and(|hooks| {
            hooks
                .values()
                .filter_map(Value::as_array)
                .flatten()
                .any(is_ours)
        })
}

/// Run `kompressor hook status cursor`.
pub(crate) fn status(project: bool, config: Option<&Path>) -> CliResult {
    let scope = scope(project)?;
    let sidecar = load_sidecar(&scope.sidecar)?;
    println!(
        "Cursor hooks ({}, {})",
        scope.label,
        scope.cursor_dir.display()
    );
    match &sidecar {
        None => println!("  installed     no"),
        Some(s) => println!(
            "  installed     yes, {}{}",
            crate::hook::ago(s.installed_ms),
            if s.shadow {
                " (shadow: measuring only)"
            } else {
                ""
            }
        ),
    }
    if let Some(sidecar) = &sidecar {
        for claim in &sidecar.files {
            let doc = read_text(&claim.path)?
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let states: Vec<String> = claim
                .entries
                .iter()
                .map(|owned| {
                    let present = match owned.section.as_str() {
                        "hooks" => doc
                            .get("hooks")
                            .and_then(|h| h.get(&owned.key))
                            .and_then(Value::as_array)
                            .is_some_and(|l| l.contains(&owned.value)),
                        _ => {
                            doc.get(&owned.section).and_then(|s| s.get(&owned.key))
                                == Some(&owned.value)
                        }
                    };
                    format!(
                        "{} {}",
                        owned.key,
                        if present { "ok" } else { "MISSING or edited" }
                    )
                })
                .collect();
            println!("  {:<13} {}", file_name(&claim.path), claim.path.display());
            println!("                {}", states.join(", "));
        }
    }

    let own_file = scope.cursor_dir.join("hooks.json");
    for path in other_hook_files(&own_file) {
        if hook_entries_in(&path).iter().any(|(_, e)| is_ours(e)) {
            println!(
                "  ALSO HERE     {}: Kompressor's hooks are installed there too, so each \
                 event runs both and every result is counted twice",
                path.display()
            );
        }
    }
    // What else answers the same events. The last reply wins (design/CURSOR.md, "Hooks").
    let mut sources = vec![
        scope.cursor_dir.join("hooks.json"),
        PathBuf::from("/etc/cursor/hooks.json"),
    ];
    if !project && let Ok(here) = std::env::current_dir() {
        sources.push(here.join(".cursor").join("hooks.json"));
    }
    let mut rivals = Vec::new();
    for source in sources {
        if let Ok(Some(text)) = read_text(&source)
            && let Ok(doc) = serde_json::from_str::<Value>(&text)
            && let Some(hooks) = doc.get("hooks").and_then(Value::as_object)
        {
            for (event, command) in others(hooks) {
                rivals.push(format!("{}: {event}: {command}", source.display()));
            }
        }
    }
    if rivals.is_empty() {
        println!("  other hooks   none on sessionStart, preToolUse, postToolUse or stop");
    } else {
        println!("  other hooks   on the same events (the last reply wins):");
        for rival in rivals {
            println!("                {rival}");
        }
    }

    let config_path = config
        .map(Path::to_path_buf)
        .or_else(|| sidecar.as_ref().and_then(|s| s.config.clone()));
    match Config::load(config_path.as_deref()) {
        Err(error) => println!("  config        cannot be loaded: {error}"),
        Ok(config) => {
            let hooks = &config.hooks.cursor;
            println!(
                "  config        {}",
                config_path
                    .as_deref()
                    .or(config.source.as_deref())
                    .map_or("(built-in defaults)".to_string(), |p| p
                        .display()
                        .to_string())
            );
            println!(
                "  compression   {}; MCP results {}; shell output {}",
                if !hooks.enabled {
                    "OFF (hooks.cursor.enabled = false)"
                } else if hooks.shadow || sidecar.as_ref().is_some_and(|s| s.shadow) {
                    "shadow (measuring, nothing changed)"
                } else {
                    "on"
                },
                if hooks.mcp.enabled { "on" } else { "off" },
                if !hooks.shell.enabled {
                    "off (hooks.cursor.shell.enabled)"
                } else if hooks.shell.only_when_approved
                    && !crate::hook::exe().is_some_and(|exe| shell_would_run(&exe))
                {
                    "on, but idle: the CLI would refuse the rewrite (add Shell(kompressor) to \
                     its allow-list, or `hook install cursor --allow-list`)"
                } else {
                    "on"
                }
            );
            match kompressor_core::build_ref_store(&config) {
                Ok(_) => println!("  store         {} (reachable)", config.refs.path.display()),
                Err(error) => println!(
                    "  store         {} NOT reachable: {error}",
                    config.refs.path.display()
                ),
            }
            println!("  statistics    {}", config.stats.path.display());
            crate::forward::print_status(&config);
        }
    }
    print_last_call();
    Ok(())
}

/// When a hook last ran, or that none ever has.
fn print_last_call() {
    let last = std::fs::read_to_string(crate::hook::last_call_file("cursor"))
        .ok()
        .and_then(|t| {
            let mut parts = t.split_whitespace();
            Some((
                parts.next()?.parse::<i64>().ok()?,
                parts.next()?.to_string(),
            ))
        });
    match last {
        Some((ms, event)) => println!("  last call     {} ({event})", crate::hook::ago(ms)),
        None => println!(
            "  last call     never. If hooks are installed and a session has run, Cursor is \
             not calling them: a team policy may disable user hooks."
        ),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
