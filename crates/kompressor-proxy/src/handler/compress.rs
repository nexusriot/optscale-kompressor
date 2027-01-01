//! Compression under a deadline, and with a read ledger.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use kompressor_core::auth::Identity;
use kompressor_core::{RequestInfo, Retained};
use kompressor_engine::estimate_tokens;
use kompressor_engine::messages::{
    CompressStats, Message, PrefixCache, ReadLedger, RequestOptions, read_key, recall_messages,
};
use kompressor_engine::read_lifecycle::{ReadDecision, ReadPolicy};
use kompressor_engine::refs::RefId;
use kompressor_stats::events::Surface;
use kompressor_wire::{ApiFamily, Walk};
use serde_json::Value;

use crate::ProxyState;
use crate::failopen::Stage;
use crate::memo::Turn;

/// Run the engine off the runtime, with a deadline.
///
/// A timeout, a panic and an error are one case: the original body is what gets
/// forwarded. The blocking task is left to finish on its own — it cannot be
/// cancelled, and abandoning it is cheaper than making every request wait for a
/// pathological payload.
/// The prompt a request carries outside its messages — system prompt,
/// instructions, tool schemas — in estimated tokens.
///
/// Every retrieve round re-sends it, so the engine prices a round with it. On
/// Claude Code it is ~13,600 tokens before the first message, and leaving it out
/// made a 23,000-token prompt read as 9,347: a fragment fetched in three
/// consecutive requests was refused twice for a rewrite it would have repaid.
pub(super) fn outside_tokens(body: &Value) -> u32 {
    ["system", "instructions", "tools"]
        .iter()
        .filter_map(|key| body.get(*key))
        .filter(|value| !value.is_null())
        .map(|value| estimate_tokens(&value.to_string(), "system"))
        .fold(0, u32::saturating_add)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compress_with_deadline(
    state: &ProxyState,
    identity: &Identity,
    messages: Vec<Message>,
    frozen_message_count: usize,
    prefix_cache: PrefixCache,
    options: &kompressor_engine::EngineOptions,
    request_id: &str,
    family: ApiFamily,
    model: Option<&str>,
    provider: &str,
    keep_inline: Vec<RefId>,
    fetches: Vec<(RefId, u32)>,
    cache_hit_per_mille: u32,
    outside_tokens: u32,
    cache_pricing: Option<kompressor_engine::messages::CachePricing>,
    conversation: Option<u64>,
    timeout: Duration,
) -> Option<(Vec<Message>, u32)> {
    let given = Given {
        options: options.clone(),
        frozen_message_count,
        prefix_cache,
        keep_inline,
        fetches,
        cache_hit_per_mille,
        outside_tokens,
        cache_pricing,
        ledger: None,
        left_whole: BTreeSet::new(),
    };
    let request = RequestInfo {
        request_id,
        api_family: Some(family.as_str()),
        model,
        provider: Some(provider),
    };
    compress_with_ledger(
        state,
        identity,
        messages,
        given,
        &request,
        conversation,
        timeout,
        None,
    )
    .await
    .map(|(messages, saved, _)| (messages, saved))
}

async fn admitted(
    state: &ProxyState,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    // Admission. Without it every request spawned its own blocking task, and
    // a timed-out task is not cancelled: a burst of large histories queued
    // and ran without limit, each holding a full copy of its messages after
    // its caller had already fallen open. The permit is shared with the API
    // and MCP surfaces, and saturation is a fail-open like any other: the
    // request goes upstream as it arrived. (F2.)
    match tokio::time::timeout_at(deadline, state.core.engine_slots().clone().acquire_owned()).await
    {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(closed)) => {
            state.failopen.record(Stage::Admission, &closed);
            None
        }
        Err(_) => {
            state.failopen.record(
                Stage::Admission,
                &"every engine permit was busy until the compression deadline",
            );
            None
        }
    }
}

/// [`compress_with_deadline`], with the conversation's read ledger: what has
/// been decided about its file reads, and what this run may decide. Also
/// returns the decisions the run acted on. See [`crate::recompact`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn compress_with_ledger(
    state: &ProxyState,
    identity: &Identity,
    messages: Vec<Message>,
    given: Given,
    request: &RequestInfo<'_>,
    // Which conversation to pin a promotion against. `None` for a transport
    // with no conversation of its own, which then keeps nothing pinned.
    conversation: Option<u64>,
    timeout: Duration,
    // What the turn before made of these messages, with `proxy.message_memo`.
    memo: Option<Turn>,
) -> Option<(Vec<Message>, u32, Vec<(u64, ReadDecision)>)> {
    // Everything below shares one deadline: waiting for a permit, waiting
    // for a blocking thread, computing, and retaining in the store. The
    // timeout used to cover the computation alone, after which `publish` ran
    // its SQLite write on this async worker — a store behind its 5-second busy
    // timeout then held the worker, the unrelated streams sharing it, and the
    // very timers meant to bound it. (2026-11-11 review, F1.)
    let began = tokio::time::Instant::now();
    let deadline = began + timeout;

    // Sized before the messages move into the task, which keeps them if the
    // deadline wins.
    let unread = CompressStats::timed_out(&messages, given.options.mode);
    let record_timeout = |stats: &CompressStats| {
        let waited = began.elapsed();
        state
            .core
            .record_timed_out(identity, stats, request, Surface::Proxy, waited);
    };
    let given = Arc::new(given);
    let messages = Arc::new(messages);
    // Out of time. What is remembered of the history can still go out as the
    // provider cached it, and only what is new goes as it arrived.
    let arrived = memo.is_some().then(|| messages.clone());
    let out_of_time = || {
        let rescued = arrived
            .as_ref()
            .zip(memo.as_ref())
            .and_then(|(arrived, memo)| send_what_is_remembered(state, arrived, &given, memo));
        record_timeout(rescued.as_ref().map_or(&unread, |(_, stats)| stats));
        let (messages, stats) = rescued?;
        let saved = stats.tokens_in.saturating_sub(stats.tokens_out);
        Some((messages, saved, stats.read_decisions))
    };

    let Some(permit) = admitted(state, deadline).await else {
        if tokio::time::Instant::now() >= deadline {
            return out_of_time();
        }
        return None;
    };

    // Compute and retain. A `spawn_blocking` task cannot be cancelled, so when
    // the deadline below wins this one still runs to completion. What it can
    // leave behind is bounded to fragments in the store that no forwarded
    // request names — content-addressed, re-used or expired like any other.
    // The saving, the optimization event and the promotion state are filed
    // only after the race is decided, by `file` below, so an abandoned result
    // still records nothing: it filed savings for an output never forwarded
    // and promoted handles that rewrote later prompts before that split. What
    // is filed for it is that it timed out (`record_timeout`).
    let task = Task {
        core: state.core.clone(),
        identity: identity.clone(),
        request_id: request.request_id.to_string(),
        given: given.clone(),
        memo: memo.clone(),
        deadline,
        _permit: permit,
    };
    let work = move || task.run(messages);

    match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(Some((mut messages, retained, recalled)))) => {
            // The commit point: nothing a timeout discarded reaches the stats
            // or the promotion state. Filing does not block.
            let outcome = state.core.file(
                identity,
                &mut messages,
                retained,
                request,
                &given.options,
                Surface::Proxy,
            );
            pin_decisions(state, conversation, &outcome.stats);
            if given.prefix_cache == PrefixCache::Cold {
                state.prefixes.compress_again(conversation);
            }
            if recalled > 0
                && let Some((turn, arrived)) = memo.zip(arrived)
                && turn.is_to_be_checked()
            {
                check_in_full(
                    state,
                    turn,
                    request.request_id,
                    arrived,
                    given,
                    messages.clone(),
                );
            }
            let saved = outcome
                .stats
                .tokens_in
                .saturating_sub(outcome.stats.tokens_out);
            Some((messages, saved, outcome.stats.read_decisions))
        }
        // Queued past the deadline: the closure declined to start. A deadline
        // that ran out is a timeout wherever it ran out, so it is counted with
        // the others; `admission` is kept for a permit that never came free.
        Ok(Ok(None)) => {
            gave_up(
                state,
                &"the compression deadline passed before the engine task started",
            );
            out_of_time()
        }
        // a panicked engine is a fail-open, not a 500: the invariant is that
        // compression subtracts tokens, never availability
        Ok(Err(error)) => {
            gave_up(state, &error);
            None
        }
        Err(elapsed) => {
            gave_up(state, &elapsed);
            out_of_time()
        }
    }
}

/// The part of a compression that runs off the runtime.
struct Task {
    core: Arc<kompressor_core::AppCore>,
    identity: Identity,
    request_id: String,
    given: Arc<Given>,
    memo: Option<Turn>,
    deadline: tokio::time::Instant,
    /// Held until the work ends, not until the caller stops waiting.
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Task {
    /// The compressed messages with their fragments stored, and how many of
    /// them were remembered. `None` when it started too late to be of use.
    fn run(self, messages: Arc<Vec<Message>>) -> Option<(Vec<Message>, Retained, usize)> {
        // A blocking pool with every thread busy can start this long after it
        // was submitted. Nobody is waiting for it any more; do nothing.
        if tokio::time::Instant::now() >= self.deadline {
            return None;
        }
        let options = &self.given.options;
        let mut messages = Arc::unwrap_or_clone(messages);
        let memo = self
            .memo
            .as_ref()
            .map(|turn| turn.memo(self.core.still_held(&self.identity, turn.remembered())));
        let computed =
            self.core
                .compress_only(&mut messages, options, &self.given.request(), memo.as_ref());
        let mut retained = self
            .core
            .retain(&self.identity, computed, &self.request_id, options);
        // Kept whether or not anybody is still waiting: see `crate::memo`.
        let mut recalled = 0;
        if let Some((turn, (results, taken))) = self.memo.zip(retained.take_remembered()) {
            turn.file(results, taken);
            recalled = taken;
        }
        Some((messages, retained, recalled))
    }
}

/// Everything the engine is told about a request beside its messages.
pub(super) struct Given {
    pub(super) options: kompressor_engine::EngineOptions,
    pub(super) frozen_message_count: usize,
    /// Whether the provider is still serving that prefix from cache. Decided by
    /// the caller from what the provider reported last time; see
    /// `prefixcache`.
    pub(super) prefix_cache: PrefixCache,
    /// Handles this conversation has already fetched back; the engine keeps
    /// their content inline instead of eliding it again.
    pub(super) keep_inline: Vec<RefId>,
    pub(super) fetches: Vec<(RefId, u32)>,
    pub(super) cache_hit_per_mille: u32,
    /// What the provider bills outside the messages; see [`outside_tokens`].
    pub(super) outside_tokens: u32,
    /// The provider's prices for a promotion; `None` prices it from the rate.
    pub(super) cache_pricing: Option<kompressor_engine::messages::CachePricing>,
    pub(super) ledger: Option<(
        std::collections::BTreeMap<u64, ReadDecision>,
        Option<ReadPolicy>,
    )>,
    /// Messages to send as they arrive; see `PrefixTracker::leave_whole`.
    pub(super) left_whole: BTreeSet<u64>,
}

impl Given {
    fn request(&self) -> RequestOptions<'_> {
        RequestOptions {
            frozen_message_count: self.frozen_message_count,
            context: "",
            prefix_cache: self.prefix_cache,
            keep_inline: &self.keep_inline,
            fetches: &self.fetches,
            cache_hit_per_mille: self.cache_hit_per_mille,
            outside_tokens: self.outside_tokens,
            cache_pricing: self.cache_pricing,
            read_ledger: self.ledger.as_ref().map(|(decided, decide)| ReadLedger {
                decided,
                decide: *decide,
            }),
            left_whole: &self.left_whole,
        }
    }
}

/// The remembered part of a history as it was sent before, with the rest as it
/// arrived, for a request that ran out of time. `None` when nothing of it is
/// remembered, or there is no cached prefix to keep.
///
/// Neither waits for the store: its handles were live when the turn before was
/// sent, and asking could take as long as what has just run out.
fn send_what_is_remembered(
    state: &ProxyState,
    arrived: &[Message],
    given: &Given,
    turn: &Turn,
) -> Option<(Vec<Message>, CompressStats)> {
    let deciding = given
        .ledger
        .as_ref()
        .is_some_and(|(_, decide)| decide.is_some());
    if given.prefix_cache == PrefixCache::Cold || deciding || turn.remembered().is_empty() {
        return None;
    }
    let mut messages = arrived.to_vec();
    let memo = turn.memo(turn.remembered().len());
    let (stats, recalled) = recall_messages(&mut messages, &given.options, &given.request(), &memo);
    if recalled == 0 {
        return None;
    }
    pin_decisions(state, Some(turn.conversation()), &stats);
    state.prefixes.leave_whole(
        turn.conversation(),
        arrived
            .iter()
            .enumerate()
            .skip(recalled)
            .map(|(index, message)| read_key(index, message)),
    );
    turn.rescued();
    tracing::info!(
        recalled,
        whole = arrived.len() - recalled,
        "out of time; sending the history as remembered and the rest as it arrived"
    );
    Some((messages, stats))
}

/// Compress a turn that took results from the memo again without them, and
/// file whether it comes out the same. Nobody waits for it, and it does not
/// run where that would make a request wait for a permit.
fn check_in_full(
    state: &ProxyState,
    turn: Turn,
    request_id: &str,
    arrived: Arc<Vec<Message>>,
    given: Arc<Given>,
    sent: Vec<Message>,
) {
    let Ok(permit) = state.core.engine_slots().clone().try_acquire_owned() else {
        return;
    };
    let (core, request_id) = (state.core.clone(), request_id.to_string());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut full = Arc::unwrap_or_clone(arrived);
        core.compress_only(&mut full, &given.options, &given.request(), None);
        turn.checked(
            &request_id,
            full.iter().zip(&sent).position(|(full, sent)| full != sent),
        );
    });
}

/// Keep what a forwarded turn decided, for every later turn to repeat.
fn pin_decisions(state: &ProxyState, conversation: Option<u64>, stats: &CompressStats) {
    // Pinned before anything else can re-decide it. The rewrite this
    // promotion paid for is spent; weighing it again next turn, against a bar
    // that will have moved, is how a promoted fragment gets re-elided and
    // loses the prefix a second time.
    state
        .prefixes
        .record_inlined(conversation, &stats.kept_inline_refs);
    // Likewise the net-cost gate's first decisions: replayed on every later
    // turn, so the message's bytes never follow the prompt.
    state
        .prefixes
        .record_gate_pins(conversation, &stats.gate_pins);
}

/// Count a compression that came to nothing.
fn gave_up(state: &ProxyState, why: &dyn std::fmt::Display) {
    state.failopen.record(Stage::Compress, why);
}

/// Σ estimate_tokens over the slots the engine is allowed to touch.
pub(crate) fn compressible_tokens(walk: &Walk) -> u32 {
    walk.origins
        .iter()
        .filter(|origin| !origin.protected)
        .map(|origin| {
            let role = walk
                .messages
                .get(origin.message)
                .map(|message| message.role.as_str())
                .unwrap_or("");
            let text = walk.current_text(origin).unwrap_or(&origin.original);
            estimate_tokens(text, role)
        })
        .fold(0u32, |total, tokens| total.saturating_add(tokens))
}
