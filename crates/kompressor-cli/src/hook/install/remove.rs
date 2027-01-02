//! `kompressor hook uninstall cursor`: undo exactly what the sidecar records.

use super::*;

/// Run `kompressor hook uninstall cursor`.
pub(crate) fn uninstall(project: bool) -> CliResult {
    let scope = scope(project)?;
    if !scope.sidecar.exists() {
        eprintln!(
            "kompressor: no Cursor install of ours ({}); nothing to remove",
            scope.label
        );
        return Ok(());
    }
    let overlay = load_sidecar(&scope.sidecar)?.and_then(|s| s.forward_overlay);
    Changes::run(|changes| remove(&scope, false, changes))?;
    // The directory was made for the one file; with others in it this fails.
    if let Some(dir) = overlay.as_deref().and_then(Path::parent) {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// Undo what the sidecar records. `quiet` for a reinstall.
pub(super) fn remove(scope: &Scope, quiet: bool, changes: &mut Changes) -> CliResult {
    let Some(sidecar) = load_sidecar(&scope.sidecar)? else {
        return Ok(());
    };
    let mut left = Vec::new();
    for claim in &sidecar.files {
        let current = read_text(&claim.path)?;
        match current {
            Some(ref text) if *text == claim.written => match &claim.original {
                Some(original) => changes.write(&claim.path, original)?,
                None => {
                    changes.delete(&claim.path, false)?;
                }
            },
            None => {}
            Some(text) => {
                // Edited since: remove exactly our entries.
                let mut doc = parse_object(&claim.path, Some(&text))?;
                for owned in &claim.entries {
                    if !remove_entry(&mut doc, owned) {
                        left.push(format!(
                            "{}: {}.{}",
                            claim.path.display(),
                            owned.section,
                            owned.key
                        ));
                    }
                }
                changes.write(&claim.path, &render(&doc))?;
            }
        }
    }
    if let Some(cli) = &sidecar.allow_list {
        // A record from before the entries were listed added the one.
        let entries = if sidecar.allow_entries.is_empty() {
            vec![ALLOW_ENTRY.to_string()]
        } else {
            sidecar.allow_entries.clone()
        };
        remove_allow(cli, &entries, changes)?;
    }
    if sidecar.config_written
        && let Some(config) = &sidecar.config
    {
        changes.delete(config, true)?;
    }
    if let Some(overlay) = &sidecar.forward_overlay {
        changes.delete(overlay, true)?;
    }
    changes.delete(&scope.sidecar, true)?;
    if !quiet {
        eprintln!("kompressor: Cursor hooks removed ({})", scope.label);
    }
    for entry in &left {
        eprintln!(
            "kompressor: left in place, edited since it was installed: {entry}. Remove it by hand \
             if it is no longer wanted."
        );
    }
    Ok(())
}

/// Remove one owned entry if it is still exactly as written.
pub(super) fn remove_entry(doc: &mut Map<String, Value>, owned: &Owned) -> bool {
    let Some(section) = doc.get_mut(&owned.section).and_then(Value::as_object_mut) else {
        return false;
    };
    match owned.section.as_str() {
        "hooks" => {
            let Some(list) = section.get_mut(&owned.key).and_then(Value::as_array_mut) else {
                return false;
            };
            let Some(at) = list.iter().position(|v| *v == owned.value) else {
                return false;
            };
            list.remove(at);
            if list.is_empty() {
                section.remove(&owned.key);
            }
            true
        }
        _ => {
            if section.get(&owned.key) == Some(&owned.value) {
                section.remove(&owned.key);
                true
            } else {
                false
            }
        }
    }
}
