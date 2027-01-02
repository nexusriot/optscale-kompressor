//! `kompressor hook install | uninstall | status cursor`, and the plugin
//! directory `wrap cursor-agent` hands one session.
//!
//! The editor is not launched by `wrap`, so there is no command line to put a
//! flag on: the registration has to be durable. It is made as small and as
//! owned as it can be (docs/design/CURSOR.md, "Desktop"):
//!
//! * `~/.cursor/hooks.json` gains four entries — `sessionStart`,
//!   `preToolUse` on `Shell`, `postToolUse` on `MCP:` (every tool in shadow
//!   mode) and `stop`;
//! * `~/.cursor/mcp.json` gains one server, `optscale_kompressor`, unless
//!   shadowing, when there are no markers to resolve.
//!
//! Ownership is a sidecar under `$KOMPRESSOR_HOME/installed/` listing exactly
//! the entries written, the bytes each file held before, and the bytes this
//! wrote. Uninstall puts a file back byte for byte when nobody has touched it
//! since; otherwise it removes exactly the entries it owns, and reports and
//! leaves any the user has edited. Unlike the claims in `wrap/settings.rs` an
//! install has no owning process — it is meant to outlive this one.

use std::path::{Path, PathBuf};

use kompressor_core::config::Config;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{CliError, CliResult};

mod changes;
mod forward;
mod remove;
mod status;

use self::changes::Changes;
pub(crate) use self::forward::installed_config;
use self::remove::remove;
#[cfg(test)]
use self::remove::remove_entry;
pub(crate) use self::remove::uninstall;
use self::status::{hook_entries_in, other_hook_files};
pub(crate) use self::status::{installed_for_user, status};

/// The hook timeout written into `hooks.json`, in seconds. The handler's own
/// deadline (`hooks.cursor.deadline`, 2 s by default) stays below it.
pub(crate) const TIMEOUT_S: u64 = 5;

/// The events registered, with the matcher each carries.
fn events(shadow: bool) -> Vec<(&'static str, Option<&'static str>)> {
    vec![
        ("sessionStart", None),
        ("preToolUse", Some("^Shell$")),
        // Every tool in shadow mode, which is what sizes Read, Grep and Shell.
        ("postToolUse", Some(if shadow { "" } else { "^MCP:" })),
        ("stop", None),
    ]
}

/// Arguments of `hook install cursor`.
pub(crate) struct InstallArgs {
    pub(crate) project: bool,
    pub(crate) print: bool,
    pub(crate) shadow: bool,
    pub(crate) force: bool,
    pub(crate) allow_list: bool,
    /// The service to send statistics to; empty for none, `None` for what the
    /// install before this one said.
    pub(crate) forward: Option<String>,
    pub(crate) config: Option<PathBuf>,
}

/// Where one install lives.
struct Scope {
    /// `~/.cursor`, or `<workspace>/.cursor`.
    cursor_dir: PathBuf,
    /// The sidecar recording what was written.
    sidecar: PathBuf,
    /// Where a pinned configuration is written when one has to be.
    pinned_config: PathBuf,
    label: String,
}

fn scope(project: bool) -> Result<Scope, CliError> {
    let state = super::state_dir();
    if project {
        let workspace = std::env::current_dir()
            .map_err(|e| CliError::runtime("could not read the working directory", e))?;
        let key = fnv(&workspace.display().to_string());
        Ok(Scope {
            cursor_dir: workspace.join(".cursor"),
            sidecar: state.join(format!("cursor-project-{key}.json")),
            pinned_config: state.join(format!("cursor-project-{key}.toml")),
            label: format!("project {}", workspace.display()),
        })
    } else {
        let cursor_dir = super::cursor::cursor_home().ok_or_else(|| {
            CliError::Usage(
                "no home directory: HOME is not set, so ~/.cursor cannot be found".into(),
            )
        })?;
        Ok(Scope {
            cursor_dir,
            sidecar: state.join("cursor.json"),
            pinned_config: state.join("cursor.toml"),
            label: "user".into(),
        })
    }
}

fn fnv(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// What an install wrote, so that uninstall removes exactly that.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Sidecar {
    scope: String,
    installed_ms: i64,
    files: Vec<FileClaim>,
    /// The configuration the hooks run under.
    config: Option<PathBuf>,
    /// Whether that configuration was written by the install.
    config_written: bool,
    /// The CLI configuration `Shell(kompressor)` was added to, if it was.
    allow_list: Option<PathBuf>,
    /// The entries added to it, removed again on uninstall.
    #[serde(default)]
    allow_entries: Vec<String>,
    shadow: bool,
    /// The service `--forward` named.
    #[serde(default)]
    forward: Option<String>,
    /// The file that says so, when the configuration is the user's own: an
    /// overlay beside it, so the user's file is not edited.
    #[serde(default)]
    forward_overlay: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileClaim {
    path: PathBuf,
    /// The file as it was; `None` when it did not exist.
    original: Option<String>,
    /// The file as this wrote it.
    written: String,
    entries: Vec<Owned>,
}

/// One entry, by where it lives: an element of `hooks.<event>`, or the value
/// of `mcpServers.<name>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Owned {
    /// `hooks` or `mcpServers`.
    section: String,
    /// The event or the server name.
    key: String,
    value: Value,
}

/// Quote a path for the command line Cursor runs a hook with.
fn shell_word(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// The hook command for an install.
pub(crate) fn hook_command(exe: &Path, config: Option<&Path>, shadow: bool) -> String {
    let mut command = format!("{} hook cursor", shell_word(exe));
    if let Some(config) = config {
        command.push_str(&format!(" --config {}", shell_word(config)));
    }
    if shadow {
        command.push_str(" --shadow");
    }
    command
}

/// The `hooks` object an install adds.
pub(crate) fn hook_entries(command: &str, shadow: bool) -> Vec<(String, Value)> {
    events(shadow)
        .into_iter()
        .map(|(event, matcher)| {
            let mut entry = json!({ "command": command, "timeout": TIMEOUT_S });
            if let Some(matcher) = matcher {
                entry["matcher"] = Value::String(matcher.to_string());
            }
            (event.to_string(), entry)
        })
        .collect()
}

/// The `optscale_kompressor` server registration.
pub(crate) fn mcp_entry(exe: &Path, config: Option<&Path>) -> Value {
    let mut args = vec![json!("mcp"), json!("serve")];
    if let Some(config) = config {
        args.push(json!("--config"));
        args.push(json!(config.display().to_string()));
    }
    // `env` names nothing: a credential copied here would be a second copy
    // on disk.
    json!({ "command": exe.display().to_string(), "args": args, "env": {} })
}

/// Resolve the configuration the hooks will run under, and whether it has to
/// be written as a pinned copy.
///
/// The hook, `emit` and the tool server are three processes started from three
/// working directories, so the store has to be named absolutely. A file whose
/// `refs.path` and `stats.path` are already absolute is referenced where it
/// is — edits to it then reach every later hook. Otherwise the configuration
/// is written out with both paths made absolute: against the working
/// directory when a file named them, against `$KOMPRESSOR_HOME` when there was
/// no file at all.
fn resolve_config(explicit: Option<&Path>) -> Result<(Config, Option<PathBuf>), CliError> {
    let config = Config::load(explicit).map_err(|e| CliError::Usage(e.to_string()))?;
    let absolute = config.refs.path.is_absolute() && config.stats.path.is_absolute();
    if absolute && let Some(source) = config.source.clone() {
        return Ok((config, Some(source)));
    }
    let base = if config.source.is_some() {
        std::env::current_dir()
            .map_err(|e| CliError::runtime("could not read the working directory", e))?
    } else {
        crate::wrap::paths::Paths::from_env()
            .run_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    };
    let mut pinned = config.clone();
    if pinned.refs.path.is_relative() {
        pinned.refs.path = base.join(&pinned.refs.path);
    }
    if pinned.stats.path.is_relative() {
        pinned.stats.path = base.join(&pinned.stats.path);
    }
    Ok((pinned, None))
}

/// A configuration for one session or one install, with its paths pinned.
pub(crate) fn write_pinned(config: &Config, path: &Path) -> Result<(), CliError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::runtime(&format!("could not create {}", parent.display()), e))?;
    }
    let text = toml::to_string_pretty(config)
        .map_err(|e| CliError::runtime("could not serialise the configuration", e))?;
    crate::wrap::paths::write_private(path, &text)
        .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
}

fn read_text(path: &Path) -> Result<Option<String>, CliError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::runtime(
            &format!("could not read {}", path.display()),
            e,
        )),
    }
}

fn parse_object(path: &Path, text: Option<&str>) -> Result<Map<String, Value>, CliError> {
    match text {
        None => Ok(Map::new()),
        Some(t) if t.trim().is_empty() => Ok(Map::new()),
        Some(t) => match serde_json::from_str::<Value>(t) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(CliError::Usage(format!(
                "{} is not a JSON object; not touching it",
                path.display()
            ))),
            Err(e) => Err(CliError::Usage(format!(
                "{} is not valid JSON ({e}); not touching it",
                path.display()
            ))),
        },
    }
}

fn render(map: &Map<String, Value>) -> String {
    serde_json::to_string_pretty(&Value::Object(map.clone())).unwrap_or_default() + "\n"
}

/// Whether a hook entry is one of ours: it runs `hook cursor`.
fn is_ours(entry: &Value) -> bool {
    entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.ends_with(" hook cursor") || c.contains(" hook cursor --"))
}

/// Whether a `preToolUse` entry would see `Shell` calls. A matcher is a
/// regular expression over the tool name; an absent or empty one matches
/// every tool.
fn matches_shell(entry: &Value) -> bool {
    match entry.get("matcher").and_then(Value::as_str) {
        None | Some("") => true,
        Some(pattern) => regex::Regex::new(pattern)
            .map(|re| re.is_match("Shell"))
            .unwrap_or_else(|_| pattern.contains("Shell")),
    }
}

/// Other tools' hooks on the events this registers, as `(event, command)`.
fn others(hooks: &Map<String, Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (event, _) in events(true) {
        if let Some(Value::Array(entries)) = hooks.get(event) {
            for entry in entries.iter().filter(|e| !is_ours(e)) {
                let command = entry
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("(no command)")
                    .to_string();
                out.push((event.to_string(), command));
            }
        }
    }
    out
}

/// Run `kompressor hook install cursor`.
pub(crate) fn install(args: InstallArgs) -> CliResult {
    let scope = scope(args.project)?;
    let exe =
        super::exe().ok_or_else(|| CliError::Runtime("could not find this executable".into()))?;
    let (mut config, source) = resolve_config(args.config.as_deref())?;
    let forward = forward::resolve(args.forward.as_deref(), &scope, &mut config)?;

    if args.print {
        // Nothing written. A configuration that would need pinning is named
        // as the file it came from, or left out.
        let config_path = source.as_deref().or(config.source.as_deref());
        let command = hook_command(&exe, config_path, args.shadow);
        let hooks: Map<String, Value> = hook_entries(&command, args.shadow)
            .into_iter()
            .map(|(event, entry)| (event, Value::Array(vec![entry])))
            .collect();
        let mut out = json!({ "hooks.json": { "version": 1, "hooks": hooks } });
        if !args.shadow {
            out["mcp.json"] = json!({ "mcpServers": {
                crate::wrap::mcp::SERVER_NAME: mcp_entry(&exe, config_path)
            }});
        }
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return Ok(());
    }

    Changes::run(|changes| install_files(args, scope, exe, config, source, forward, changes))
}

fn install_files(
    args: InstallArgs,
    scope: Scope,
    exe: PathBuf,
    config: Config,
    source: Option<PathBuf>,
    forward: Option<String>,
    changes: &mut Changes,
) -> CliResult {
    let needs_copy = source.is_none();
    let hooks_path = scope.cursor_dir.join("hooks.json");
    let mcp_path = scope.cursor_dir.join("mcp.json");

    // A previous install of ours is replaced, not stacked.
    if scope.sidecar.exists() {
        remove(&scope, true, changes)?;
    }

    // Check everything before writing anything.
    let hooks_text = read_text(&hooks_path)?;
    let mut hooks_doc = parse_object(&hooks_path, hooks_text.as_deref())?;
    check_hooks(&hooks_path, &hooks_doc, args.force)?;
    let mcp_text = if args.shadow {
        None
    } else {
        read_text(&mcp_path)?
    };
    let mut mcp_doc = parse_object(&mcp_path, mcp_text.as_deref())?;
    let server = mcp_entry(
        &exe,
        if needs_copy {
            Some(scope.pinned_config.as_path())
        } else {
            source.as_deref()
        },
    );
    if mcp_doc.get("mcpServers").is_some_and(|v| !v.is_object()) {
        return Err(CliError::Usage(format!(
            "{}: mcpServers must be an object",
            mcp_path.display()
        )));
    }
    let registered = mcp_doc
        .get("mcpServers")
        .and_then(|s| s.get(crate::wrap::mcp::SERVER_NAME));
    let add_server = !args.shadow && registered.is_none();
    if registered.is_some_and(|present| present != &server) {
        return Err(CliError::Usage(format!(
            "{} already registers a server named {} that this did not write; nothing was \
             written. Remove or rename it first.",
            mcp_path.display(),
            crate::wrap::mcp::SERVER_NAME
        )));
    }

    // Now write. The statistics database first: see `prepare_stats`.
    super::prepare_stats(&config);
    let config_path = if needs_copy {
        changes.change(&scope.pinned_config, true, || {
            write_pinned(&config, &scope.pinned_config)
        })?;
        Some(scope.pinned_config.clone())
    } else {
        source.clone()
    };
    let forward_overlay = forward::write_overlay(source.as_deref(), forward.as_deref(), changes)?;
    std::fs::create_dir_all(&scope.cursor_dir).map_err(|e| {
        CliError::runtime(
            &format!("could not create {}", scope.cursor_dir.display()),
            e,
        )
    })?;

    let command = hook_command(&exe, config_path.as_deref(), args.shadow);
    let owned_hooks = merge_hooks(&mut hooks_doc, &hooks_path, &command, args.shadow)?;
    let hooks_written = render(&hooks_doc);

    let mut sidecar = Sidecar {
        scope: scope.label.clone(),
        installed_ms: super::now_ms(),
        files: Vec::new(),
        config: config_path.clone(),
        config_written: needs_copy,
        allow_list: None,
        allow_entries: Vec::new(),
        shadow: args.shadow,
        forward,
        forward_overlay,
    };

    changes.write(&hooks_path, &hooks_written)?;
    sidecar.files.push(FileClaim {
        path: hooks_path.clone(),
        original: hooks_text,
        written: hooks_written,
        entries: owned_hooks,
    });

    if add_server {
        let servers = mcp_doc
            .entry("mcpServers")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(servers) = servers {
            servers.insert(crate::wrap::mcp::SERVER_NAME.into(), server.clone());
        }
        let written = render(&mcp_doc);
        changes.write(&mcp_path, &written)?;
        sidecar.files.push(FileClaim {
            path: mcp_path.clone(),
            original: mcp_text,
            written,
            entries: vec![Owned {
                section: "mcpServers".into(),
                key: crate::wrap::mcp::SERVER_NAME.into(),
                value: server,
            }],
        });
    }

    if args.allow_list
        && let Some(home) = super::cursor::cursor_home()
    {
        let cli = home.join("cli-config.json");
        let added = add_allow(&cli, &allow_entries(&exe), changes)?;
        if !added.is_empty() {
            eprintln!(
                "  allow-list: added {} to {}",
                added.join(", "),
                cli.display()
            );
            sidecar.allow_list = Some(cli);
            sidecar.allow_entries = added;
        }
    }

    save_sidecar(&scope.sidecar, &sidecar)?;

    report_install(&scope, &sidecar, &config, &exe);
    Ok(())
}

fn report_install(scope: &Scope, sidecar: &Sidecar, config: &Config, exe: &Path) {
    eprintln!(
        "kompressor: Cursor hooks installed ({}{})",
        scope.label,
        if sidecar.shadow {
            ", shadow: measuring only"
        } else {
            ""
        }
    );
    eprintln!("  {}", scope.cursor_dir.join("hooks.json").display());
    if !sidecar.shadow {
        eprintln!(
            "  {}  (server {})",
            scope.cursor_dir.join("mcp.json").display(),
            crate::wrap::mcp::SERVER_NAME
        );
    }
    if let Some(config) = &sidecar.config {
        eprintln!("  configuration: {}", config.display());
    }
    forward::report(sidecar);
    if config.hooks.cursor.shell.enabled
        && config.hooks.cursor.shell.only_when_approved
        && !shell_would_run(exe)
    {
        eprintln!(
            "  shell output: idle until the Cursor CLI would run the rewritten command. Its \
             allow-list judges the command word literally: add {} to it, or rerun with \
             --allow-list to have them added (or set approvalMode to unrestricted). A \
             workspace .cursor/cli.json that sets permissions.allow replaces the global \
             list, so the entries belong there too.",
            allow_entries(exe).join(", ")
        );
    }
    eprintln!("  `kompressor hook status cursor` shows when a hook last ran.");
}

fn check_hooks(hooks_path: &Path, hooks_doc: &Map<String, Value>, force: bool) -> CliResult {
    let existing_hooks = hooks_doc
        .get("hooks")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !force {
        // Our own hooks in another file Cursor reads: both sets would run on
        // every event. Measured on CLI 2026.11.22 with a user and a project
        // install at once — each MCP result was recorded twice, and the
        // losing shell rewrite left its capture file behind.
        let elsewhere: Vec<String> = other_hook_files(hooks_path)
            .into_iter()
            .filter(|path| hook_entries_in(path).iter().any(|(_, e)| is_ours(e)))
            .map(|path| path.display().to_string())
            .collect();
        if !elsewhere.is_empty() {
            return Err(CliError::Usage(format!(
                "Kompressor's hooks are already installed in {}. Cursor runs every hooks file \
                 it finds, so both sets would answer each event and every result would be \
                 counted twice; nothing was written. Uninstall that one first \
                 (`kompressor hook uninstall cursor`, with --project for a workspace), or \
                 pass --force.",
                elsewhere.join(", ")
            )));
        }
        let mut rival: Vec<String> = existing_hooks
            .get("preToolUse")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|e| !is_ours(e) && matches_shell(e))
            .map(|e| {
                e.get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string()
            })
            .collect();
        // The other files Cursor reads count as well: a rewriter in the
        // workspace or the enterprise file collides just the same.
        for path in other_hook_files(hooks_path) {
            for (event, entry) in hook_entries_in(&path) {
                if event == "preToolUse" && !is_ours(&entry) && matches_shell(&entry) {
                    let command = entry.get("command").and_then(Value::as_str).unwrap_or("?");
                    rival.push(format!("{command} (in {})", path.display()));
                }
            }
        }
        if !rival.is_empty() {
            return Err(CliError::Usage(format!(
                "{} already has a preToolUse hook on Shell: {}. Two hooks rewriting one \
                 command overwrite each other (the last reply wins), so nothing was written. \
                 Pass --force to install beside it anyway.",
                hooks_path.display(),
                rival.join(", ")
            )));
        }
    }
    Ok(())
}

fn merge_hooks(
    hooks_doc: &mut Map<String, Value>,
    hooks_path: &Path,
    command: &str,
    shadow: bool,
) -> Result<Vec<Owned>, CliError> {
    let mut owned_hooks = Vec::new();
    hooks_doc.entry("version").or_insert(json!(1));
    let hooks = hooks_doc
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(hooks) = hooks else {
        return Err(CliError::Usage(format!(
            "{}: `hooks` is not an object; not touching it",
            hooks_path.display()
        )));
    };
    for (event, entry) in hook_entries(command, shadow) {
        let list = hooks.entry(event.clone()).or_insert_with(|| json!([]));
        let Value::Array(list) = list else {
            return Err(CliError::Usage(format!(
                "{}: hooks.{event} is not an array; not touching it",
                hooks_path.display()
            )));
        };
        list.push(entry.clone());
        owned_hooks.push(Owned {
            section: "hooks".into(),
            key: event,
            value: entry,
        });
    }
    Ok(owned_hooks)
}

fn save_sidecar(path: &Path, sidecar: &Sidecar) -> CliResult {
    let text = serde_json::to_string_pretty(sidecar)
        .map_err(|e| CliError::runtime("could not render the install record", e))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::runtime(&format!("could not create {}", parent.display()), e))?;
    }
    // Owner-only: it holds a copy of files from ~/.cursor.
    crate::wrap::paths::write_private(path, &text)
        .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
}

fn load_sidecar(path: &Path) -> Result<Option<Sidecar>, CliError> {
    match read_text(path)? {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| CliError::Runtime(format!("{} is damaged: {e}", path.display()))),
    }
}

/// Whether the CLI, from this directory, would approve a rewrite naming this
/// binary as a hook started with this process's `PATH` would name it.
fn shell_would_run(exe: &Path) -> bool {
    let path = std::env::var_os("PATH");
    let here: Vec<PathBuf> = std::env::current_dir().into_iter().collect();
    super::shell::program_word(exe, path.as_deref())
        .is_some_and(|word| super::cursor::cli_approves(&word, &here))
}

/// The allow-list entries that approve this binary as a rewrite names it.
///
/// Cursor matches the command word literally (`shell::program_word`): the
/// bare name when `PATH` finds this binary, the unquoted absolute path
/// otherwise. Which of the two a hook writes depends on the `PATH` Cursor
/// gives it, which the desktop and the CLI need not share, so both are added.
///
/// And the retrieval tool, `Mcp(*:optscale_kompressor_retrieve)`: under an
/// allow-list every MCP tool call needs approval too, and a refused retrieval
/// leaves the model a marker it cannot resolve. `*` because the server is
/// `optscale_kompressor` when installed and `plugin-kompressor-…` under
/// `wrap`. It reads back fragments and nothing else.
fn allow_entries(exe: &Path) -> Vec<String> {
    let mut entries = vec![
        ALLOW_ENTRY.to_string(),
        "Mcp(*:optscale_kompressor_retrieve)".to_string(),
    ];
    if let Some(word) = super::shell::program_word(exe, None)
        && !word.starts_with('\'')
    {
        entries.push(format!("Shell({word})"));
    }
    entries
}

/// Add `entries` to the CLI's allow-list; the ones that were not there yet.
fn add_allow(
    path: &Path,
    entries: &[String],
    changes: &mut Changes,
) -> Result<Vec<String>, CliError> {
    let text = read_text(path)?;
    let mut doc = parse_object(path, text.as_deref())?;
    let permissions = doc
        .entry("permissions")
        .or_insert_with(|| json!({ "allow": [], "deny": [] }));
    let Some(allow) = permissions
        .as_object_mut()
        .map(|p| p.entry("allow").or_insert_with(|| json!([])))
        .and_then(Value::as_array_mut)
    else {
        return Err(CliError::Usage(format!(
            "{}: expected permissions.allow to be an array",
            path.display()
        )));
    };
    let added: Vec<String> = entries
        .iter()
        .filter(|entry| !allow.iter().any(|v| v == entry.as_str()))
        .cloned()
        .collect();
    if added.is_empty() {
        return Ok(added);
    }
    allow.extend(added.iter().map(|entry| json!(entry)));
    changes.write(path, &render(&doc))?;
    Ok(added)
}

const ALLOW_ENTRY: &str = "Shell(kompressor)";

/// Remove exactly the entries an install added.
fn remove_allow(path: &Path, entries: &[String], changes: &mut Changes) -> CliResult {
    let Some(text) = read_text(path)? else {
        return Ok(());
    };
    let mut doc = parse_object(path, Some(&text))?;
    if let Some(allow) = doc
        .get_mut("permissions")
        .and_then(|p| p.get_mut("allow"))
        .and_then(Value::as_array_mut)
    {
        let before = allow.len();
        allow.retain(|v| !entries.iter().any(|entry| v == entry.as_str()));
        if allow.len() != before {
            changes.write(path, &render(&doc))?;
        }
    }
    Ok(())
}

/// Write the plugin directory `wrap cursor-agent` passes with `--plugin-dir`.
///
/// ```text
/// <dir>/.cursor-plugin/plugin.json   name, version, "mcpServers": "./mcp.json"
/// <dir>/hooks/hooks.json             sessionStart, preToolUse, postToolUse, stop
/// <dir>/mcp.json                     optscale_kompressor -> kompressor mcp serve
/// ```
///
/// The plugin's name is part of what the model sees — its server is offered as
/// `plugin-<name>-<server>` — so it is kept short.
pub(crate) fn write_plugin(
    dir: &Path,
    exe: &Path,
    config: &Path,
    shadow: bool,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir.join(".cursor-plugin"))?;
    std::fs::create_dir_all(dir.join("hooks"))?;
    let mut manifest = json!({
        "name": "kompressor",
        "displayName": "kompressor",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "OptScale Kompressor: compresses tool output for this session",
    });
    if !shadow {
        manifest["mcpServers"] = json!("./mcp.json");
    }
    let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_default() + "\n";
    std::fs::write(
        dir.join(".cursor-plugin").join("plugin.json"),
        pretty(&manifest),
    )?;
    let command = hook_command(exe, Some(config), shadow);
    let hooks: Map<String, Value> = hook_entries(&command, shadow)
        .into_iter()
        .map(|(event, entry)| (event, Value::Array(vec![entry])))
        .collect();
    std::fs::write(
        dir.join("hooks").join("hooks.json"),
        pretty(&json!({ "version": 1, "hooks": hooks })),
    )?;
    if !shadow {
        std::fs::write(
            dir.join("mcp.json"),
            pretty(&json!({ "mcpServers": {
                crate::wrap::mcp::SERVER_NAME: mcp_entry(exe, Some(config))
            }})),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
