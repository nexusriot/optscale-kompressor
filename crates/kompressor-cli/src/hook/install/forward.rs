//! `hook install cursor --forward URL`: where the hooks' statistics are sent.

use super::*;

/// The service to send to: the one asked for, else what the install before
/// this one said. Checked, and put into `config`.
pub(super) fn resolve(
    asked: Option<&str>,
    scope: &Scope,
    config: &mut Config,
) -> Result<Option<String>, CliError> {
    let forward = match asked {
        Some(url) => Some(url.trim().to_string()),
        None => load_sidecar(&scope.sidecar)?.and_then(|s| s.forward),
    }
    .filter(|url| !url.is_empty());
    if asked.is_some() || forward.is_some() {
        config.hooks.forward.url = forward.clone().unwrap_or_default();
        config
            .validate()
            .map_err(|e| CliError::Usage(e.to_string()))?;
    }
    // Asked for now, so it has to work now. One kept from before may be down.
    if asked.is_some() && forward.is_some() {
        crate::forward::probe(config).map_err(|error| {
            CliError::Runtime(format!(
                "--forward: {error}. Nothing was installed. The service takes statistics with \
                 stats.ingest.enabled = true, on its server.stats_listen address; when it asks \
                 for a key, that goes in hooks.forward.key of the hooks' configuration"
            ))
        })?;
    }
    Ok(forward)
}

/// Write the setting `--forward` stands for beside a configuration that is
/// the user's own. A pinned copy, which has no `config` here, says it itself.
pub(super) fn write_overlay(
    config: Option<&Path>,
    url: Option<&str>,
    changes: &mut Changes,
) -> Result<Option<PathBuf>, CliError> {
    let (Some(config), Some(url)) = (config, url) else {
        return Ok(None);
    };
    let dir = kompressor_core::config::overlay_dir(config);
    std::fs::create_dir_all(&dir)
        .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
    let path = dir.join("90-hooks-forward.toml");
    let text = format!(
        "# Written by `kompressor hook install cursor --forward`; removed by `hook uninstall`.\n\
         [hooks.forward]\nurl = {}\n",
        toml::Value::String(url.to_string())
    );
    changes.change(&path, true, || {
        crate::wrap::paths::write_private(&path, &text)
            .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
    })?;
    Ok(Some(path))
}

/// The configuration the hooks run under, when they are installed: for the
/// user, or else in this workspace. An install refuses to be the second.
pub(crate) fn installed_config() -> Option<PathBuf> {
    [false, true].into_iter().find_map(|project| {
        let scope = scope(project).ok()?;
        let config = load_sidecar(&scope.sidecar).ok().flatten()?.config?;
        config.is_file().then_some(config)
    })
}

/// Say what leaves the account, and when.
pub(super) fn report(sidecar: &Sidecar) {
    if let Some(url) = &sidecar.forward {
        eprintln!(
            "  statistics are sent to {url}: counts, times, tool and model names. \
             `kompressor stats forward --dry-run` prints them"
        );
        // Shadow mode registers no tool server, which is what sends between turns.
        if sidecar.shadow {
            eprintln!(
                "  (at the end of each turn in the desktop, or by `kompressor stats forward`)"
            );
        }
    }
}
