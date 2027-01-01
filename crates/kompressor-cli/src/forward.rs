//! Sending hook statistics to a service on this machine
//! (docs/DESIGN.md §14.1b).
//!
//! The hooks write to a database of the user's own, as they always did, and
//! this copies what is new in it. Nothing here runs before a hook has
//! answered: `mcp serve`, which Cursor keeps open, sends every
//! `hooks.forward.interval`; the `stop` hook sends once its reply is out; and
//! `kompressor stats forward` sends when asked.
//!
//! What was sent is remembered only after the service has said it is
//! committed, so any of them may be cut off at any point.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kompressor_core::config::{Config, ForwardToolNames};
use kompressor_stats::agents::outbox::{Batch, Outbox, ToolNames};
use kompressor_stats::agents::{Answer, Document, MAX_ROWS, VERSION};

use crate::error::{CliError, CliResult};

/// What the `stop` hook may spend, reply already given.
const HOOK_BUDGET: Duration = Duration::from_millis(300);
/// What a pass between turns may spend; the rest waits for the next one.
const PASS_BUDGET: Duration = Duration::from_secs(20);
/// What `mcp serve` may spend on its way out.
const EXIT_BUDGET: Duration = Duration::from_secs(1);
/// One request. Longer than the service waits for its own writer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

const FIRST_RETRY: Duration = Duration::from_secs(30);
const LAST_RETRY: Duration = Duration::from_secs(15 * 60);

/// How one pass went.
#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    /// Everything, or what the budget allowed.
    Sent(Answer),
    /// Another process is sending.
    Busy,
    /// The last attempt failed and it is too early for another.
    NotYet,
}

/// Whether `config` sends anything.
pub(crate) fn is_on(config: &Config) -> bool {
    config.stats.enabled && !config.hooks.forward.url.is_empty()
}

/// Send what is new, spending about `budget`. `asked` goes ahead even when
/// the last failure was a moment ago.
pub(crate) fn pass(config: &Config, budget: Duration, asked: bool) -> Result<Outcome, String> {
    let started = Instant::now();
    let path = &config.stats.path;
    // Nothing recorded yet. Opening would create the file.
    if !path.exists() {
        return Ok(Outcome::Sent(Answer::default()));
    }
    // Two senders would do no harm, only the work twice.
    let lock = lock_file(path).map_err(|e| format!("could not make a lock file: {e}"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(Outcome::Busy),
        Err(std::fs::TryLockError::Error(e)) => return Err(format!("could not lock: {e}")),
    }
    let outbox = Outbox::open(path).map_err(|e| e.to_string())?;
    let state = outbox.state().map_err(|e| e.to_string())?;
    if !asked
        && state
            .retry_after_ms
            .is_some_and(|at| crate::hook::now_ms() < at)
    {
        return Ok(Outcome::NotYet);
    }

    let mut client = None;
    let mut total = Answer::default();
    let mut size = MAX_ROWS;
    loop {
        let batch = next(&outbox, config, size).map_err(|e| e.to_string())?;
        if batch.document.rows() == 0 {
            // Rows that are not a hook's may have gone by.
            if batch.upto != state.sent {
                outbox
                    .sent(batch.upto, crate::hook::now_ms())
                    .map_err(|e| e.to_string())?;
            }
            return Ok(Outcome::Sent(total));
        }
        let left = budget.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(Outcome::Sent(total));
        }
        // Made here, not above: most passes have nothing to send.
        let client = match &client {
            Some(client) => client,
            None => client.insert(new_client()?),
        };
        match post(client, config, &batch.document, left.min(REQUEST_TIMEOUT)) {
            Ok(answer) => {
                outbox
                    .sent(batch.upto, crate::hook::now_ms())
                    .map_err(|e| e.to_string())?;
                total.accepted += answer.accepted;
                total.duplicate += answer.duplicate;
                total.refused.extend(answer.refused);
                if !batch.more {
                    return Ok(Outcome::Sent(total));
                }
            }
            Err(failure) if failure.status == Some(413) && size > 1 => size /= 2,
            Err(failure) => {
                let now = crate::hook::now_ms();
                let wait = failure.retry_in(state.failures).as_millis() as i64;
                let _ = outbox.failed(&failure.message, now, now + wait);
                return Err(failure.message);
            }
        }
    }
}

/// The `stop` hook's pass. On a thread, so the budget also covers the disk: a
/// stalled one is cut off when the process ends, and what was not recorded as
/// sent is sent again.
pub(crate) fn after_reply(config: Config) -> Result<(), String> {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("kompressor-forward".into())
        .spawn(move || {
            let _ = done.send(pass(&config, HOOK_BUDGET, false));
        })
        .map_err(|e| e.to_string())?;
    result
        .recv_timeout(HOOK_BUDGET + Duration::from_millis(50))
        .map_err(|_| "it took too long; the next pass sends them".to_string())?
        .map(|_| ())
}

fn next(
    outbox: &Outbox,
    config: &Config,
    size: usize,
) -> Result<Batch, kompressor_stats::StatsError> {
    let names = match config.hooks.forward.tool_names {
        ForwardToolNames::Full => ToolNames::Full,
        ForwardToolNames::Kind => ToolNames::Kind,
    };
    let mut batch = outbox.next(size, names)?;
    batch.document.label = config.hooks.forward.label.clone();
    Ok(batch)
}

fn lock_file(stats: &Path) -> std::io::Result<std::fs::File> {
    let mut path = stats.as_os_str().to_owned();
    path.push(".forward.lock");
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(path))
}

/// No proxy: a Claude Code setup exports `HTTPS_PROXY` naming this very
/// product, and statistics must not travel through what they describe. No
/// redirects: the address was checked to be this machine, a redirect's is not.
fn new_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("could not make an HTTP client: {e}"))
}

#[derive(Debug)]
struct Failure {
    status: Option<u16>,
    message: String,
}

impl Failure {
    fn retry_in(&self, failures: u32) -> Duration {
        match self.status {
            // Not taking statistics, or never going to take these: an upgrade
            // or a change of settings away, not a moment.
            Some(404 | 409) => LAST_RETRY,
            _ => FIRST_RETRY
                .saturating_mul(1 << failures.min(5))
                .min(LAST_RETRY),
        }
    }
}

fn post(
    client: &reqwest::blocking::Client,
    config: &Config,
    document: &Document,
    timeout: Duration,
) -> Result<Answer, Failure> {
    let forward = &config.hooks.forward;
    let url = format!("{}/v1/stats/ingest", forward.url.trim_end_matches('/'));
    let mut request = client.post(&url).timeout(timeout).json(document);
    if !forward.key.is_empty() {
        request = request.header("x-kompressor-key", &forward.key);
    }
    let response = request.send().map_err(|error| Failure {
        status: None,
        message: if error.is_timeout() {
            format!("{} did not answer in time", forward.url)
        } else {
            format!("could not reach {}: {}", forward.url, root_cause(&error))
        },
    })?;
    let status = response.status();
    let failure = |message: String| Failure {
        status: Some(status.as_u16()),
        message,
    };
    if status.is_success() {
        return response
            .json()
            .map_err(|_| failure(format!("{} is not a Kompressor service", forward.url)));
    }
    let said = response
        .json::<serde_json::Value>()
        .ok()
        .and_then(|body| Some(body.get("error")?.get("message")?.as_str()?.to_owned()))
        .map(|text| {
            let text: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
            format!(": {text}")
        })
        .unwrap_or_default();
    Err(failure(format!(
        "{} answered {}{said}",
        forward.url,
        status.as_u16()
    )))
}

/// The innermost reason, "connection refused" rather than the layers above it
/// that each say a request failed.
fn root_cause(error: &dyn std::error::Error) -> String {
    let mut cause = error;
    while let Some(inner) = cause.source() {
        cause = inner;
    }
    cause.to_string()
}

/// Ask the service whether it would take statistics, sending none.
pub(crate) fn probe(config: &Config) -> Result<(), String> {
    let document = Document {
        v: VERSION,
        agent: "cursor".into(),
        source: "0".repeat(16),
        build: env!("CARGO_PKG_VERSION").into(),
        ..Default::default()
    };
    post(&new_client()?, config, &document, REQUEST_TIMEOUT)
        .map(|_| ())
        .map_err(|failure| failure.message)
}

/// The sender inside `mcp serve`: a thread of its own, since everything it
/// does blocks.
pub(crate) struct Background {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Background {
    /// Start sending, if `config` says to.
    pub(crate) fn start(config: &Config) -> Option<Background> {
        if !is_on(config) {
            return None;
        }
        let config = config.clone();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("kompressor-forward".into())
            .spawn(move || {
                let mut last = String::new();
                loop {
                    report(pass(&config, PASS_BUDGET, false), &mut last);
                    let wait = stopped.recv_timeout(config.hooks.forward.interval);
                    if !matches!(wait, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                        report(pass(&config, EXIT_BUDGET, false), &mut last);
                        return;
                    }
                }
            })
            .ok()?;
        Some(Background { stop, thread })
    }

    /// Send what is left and stop.
    pub(crate) fn finish(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

/// Log what is new: a service that is down for a day is one line, not
/// thousands.
fn report(result: Result<Outcome, String>, last: &mut String) {
    match result {
        Ok(Outcome::Sent(answer)) => {
            last.clear();
            if let Some(first) = answer.refused.first() {
                tracing::warn!(
                    rows = answer.refused.len(),
                    reason = %first.reason,
                    "the service refused some hook statistics; they are not sent again"
                );
            }
        }
        Ok(Outcome::Busy | Outcome::NotYet) => {}
        Err(error) => {
            if *last != error {
                tracing::warn!(%error, "hook statistics were not sent; trying again later");
            }
            *last = error;
        }
    }
}

/// Arguments of `kompressor stats forward`.
pub(crate) struct ForwardArgs {
    pub(crate) config: Option<PathBuf>,
    pub(crate) stats_path: Option<PathBuf>,
    pub(crate) dry_run: bool,
    pub(crate) from_start: bool,
}

/// Run `kompressor stats forward`.
pub(crate) fn run(args: ForwardArgs) -> CliResult {
    // The hooks' own configuration, which is rarely where the search path
    // looks: the install knows it.
    let path = args.config.or_else(crate::hook::install::installed_config);
    let mut config = Config::load(path.as_deref()).map_err(|e| CliError::Usage(e.to_string()))?;
    if let Some(stats) = args.stats_path {
        config.stats.path = stats;
    }
    let from = config
        .source
        .as_ref()
        .map_or("the built-in defaults".into(), |p| p.display().to_string());
    if !config.stats.path.exists() {
        return Err(CliError::Runtime(format!(
            "no statistics at {} (from {from})",
            config.stats.path.display()
        )));
    }
    let failed = |e: kompressor_stats::StatsError| CliError::runtime("reading statistics", e);

    if args.dry_run {
        let outbox = Outbox::open(&config.stats.path).map_err(failed)?;
        let batch = next(&outbox, &config, MAX_ROWS).map_err(failed)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&batch.document).unwrap_or_default()
        );
        let waiting = outbox.waiting().map_err(failed)?;
        eprintln!(
            "kompressor: nothing was sent. {waiting} rows wait in {}{}",
            config.stats.path.display(),
            if batch.more {
                "; the first of them are above"
            } else {
                ""
            }
        );
        return Ok(());
    }
    if !is_on(&config) {
        return Err(CliError::Usage(format!(
            "nowhere to send to: hooks.forward.url is not set, or statistics are off, in {from}. \
             `kompressor hook install cursor --forward URL` sets it"
        )));
    }
    if args.from_start {
        Outbox::open(&config.stats.path)
            .and_then(|outbox| outbox.restart())
            .map_err(failed)?;
    }
    match pass(&config, Duration::from_secs(600), true) {
        Ok(Outcome::Sent(answer)) => {
            println!(
                "sent to {}: {} new, {} already there, {} refused",
                config.hooks.forward.url,
                answer.accepted,
                answer.duplicate,
                answer.refused.len()
            );
            for row in answer.refused.iter().take(10) {
                println!("  {} {}: {}", row.record, row.id, row.reason);
            }
            Ok(())
        }
        Ok(Outcome::Busy | Outcome::NotYet) => {
            println!("another process is sending right now");
            Ok(())
        }
        Err(error) => Err(CliError::Runtime(format!(
            "hook statistics were not sent: {error}"
        ))),
    }
}

/// The forwarding lines of `kompressor hook status`.
pub(crate) fn print_status(config: &Config) {
    let forward = &config.hooks.forward;
    if forward.url.is_empty() {
        println!("  forwarding    off (`hook install cursor --forward URL` sends to a service)");
        return;
    }
    if !config.stats.enabled {
        println!("  forwarding    off: stats.enabled is false");
        return;
    }
    println!("  forwarding    to {}", forward.url);
    if !config.stats.path.exists() {
        return;
    }
    let read = || -> Result<_, kompressor_stats::StatsError> {
        let outbox = Outbox::open(&config.stats.path)?;
        Ok((outbox.state()?, outbox.waiting()?))
    };
    match read() {
        Err(error) => println!("                cannot be read: {error}"),
        Ok((state, waiting)) => {
            println!(
                "                {waiting} rows waiting; last sent {}",
                state.last_ok_ms.map_or("never".into(), crate::hook::ago)
            );
            if let (Some(error), Some(at)) = (state.last_error, state.last_error_ms) {
                println!(
                    "                last attempt failed {}: {error}",
                    crate::hook::ago(at)
                );
            }
        }
    }
}
