//! Turning what the client sent into what goes upstream.

use super::prefix::{cold_turn, history_is_bound, observe_prefix, prefix_identity};
use super::rewrite::{Request, rewrite};
use super::tools::{compact_tool_schemas, defer_tool_schemas, pin_tool_order, shape_output};
use super::{Identified, Prepared};
use crate::failopen::Stage;
use crate::mode::ProxyMode;
use crate::route::Route;
use crate::{ProxyState, retention};
use bytes::Bytes;
use http::{HeaderMap, Method};
use kompressor_core::auth::Identity;
use kompressor_core::config::{CacheTtl, PromptCacheKey, PromptCacheRetention, ToolsOrder};
use kompressor_engine::options::EngineOptionsPatch;
use kompressor_wire::ApiFamily;
use serde_json::Value;

/// Ask OpenAI to keep this prompt's cache entry for a day, when
/// `proxy.prompt_cache_retention = "24h"` and the request is one that field is
/// known to be understood on. See [`crate::retention`].
///
/// Returns what the sender needs to take the field back out should the
/// upstream refuse it, or `None` when it was not added.
pub(super) fn ask_for_retention(
    state: &ProxyState,
    family: Option<ApiFamily>,
    upstream: &str,
    origin: &str,
    subscription: bool,
    prepared: &mut Prepared,
) -> Option<retention::Guard> {
    if subscription || !retention::family_supported(family) {
        return None;
    }
    let config = state.core.config_for(family.map(ApiFamily::provider));
    if !retention::upstream_is_openai(upstream, origin) {
        return None;
    }
    let model = prepared.model.clone()?;
    let retain = config.proxy.prompt_cache_retention == PromptCacheRetention::Extended
        && retention::model_supported(&model)
        && !state.retention.refused(upstream, &model);
    // `proxy.prompt_cache_key = "conversation"`: named from the opening, which
    // is the same on every turn, so every turn is routed alike.
    let route = (config.proxy.prompt_cache_key == PromptCacheKey::Conversation
        && !state
            .retention
            .refused_field(upstream, &model, retention::KEY_FIELD))
    .then_some(prepared.opening)
    .flatten();
    if !retain && route.is_none() {
        return None;
    }
    let mut parsed = None;
    let value = match prepared.json.as_mut() {
        Some(value) => value,
        None => parsed.insert(serde_json::from_slice::<Value>(&prepared.body).ok()?),
    };
    let mut added = Vec::new();
    if retain && retention::extend(value) {
        added.push(retention::FIELD);
    }
    // A request that continues a response stored at the provider carries
    // only this turn's items: its opening is not the conversation's, and a
    // key derived from it would name a different route every turn.
    let continues_stored = value
        .get("previous_response_id")
        .is_some_and(|id| !id.is_null());
    if let Some(opening) = route.filter(|_| !continues_stored)
        && retention::name_cache_route(value, opening)
    {
        added.push(retention::KEY_FIELD);
    }
    if added.is_empty() {
        return None;
    }
    // As for the Anthropic TTL: re-serializing changes JSON bytes, never the
    // prompt the provider keys its cache on.
    prepared.body = Bytes::from(serde_json::to_vec(value).ok()?);
    tracing::debug!(model = %model, fields = ?added, "added prompt-cache fields");
    Some(
        retention::Guard::new(
            state.retention.clone(),
            upstream,
            &model,
            config.proxy.max_body_bytes,
        )
        .for_fields(added),
    )
}

/// Leave out the reasoning of turns that are over, for a model the operator
/// named in `proxy.reasoning_elide_models`. See [`crate::reasoning`].
///
/// Whatever is elided is retained before the body is changed, and a store
/// that cannot retain it leaves the body as it was: a marker whose fragment
/// is gone is worse than the reasoning it replaced.
async fn elide_reasoning(
    state: &ProxyState,
    identity: &Identity,
    mode: ProxyMode,
    request_id: &str,
    prepared: &mut Prepared,
) {
    let config = state
        .core
        .config_for(Some(ApiFamily::OpenAiChat.provider()));
    let models = &config.proxy.reasoning_elide_models;
    if models.is_empty() || mode.is_off() {
        return;
    }
    let Some(model) = prepared.model.as_deref() else {
        return;
    };
    if !crate::reasoning::listed(models, model) {
        return;
    }
    let options = state.core.options_for_provider(
        identity,
        Some(ApiFamily::OpenAiChat.provider()),
        Some(&EngineOptionsPatch {
            mode: mode.engine_mode(),
            ..Default::default()
        }),
    );
    // Lossless promises to drop nothing, and this drops.
    if options.is_lossless() {
        return;
    }
    let mut value = match prepared.json.clone() {
        Some(value) => value,
        None => match serde_json::from_slice::<Value>(&prepared.body) {
            Ok(value) => value,
            Err(_) => return,
        },
    };
    let mut refs = options.collector();
    let elided = crate::reasoning::elide_past_turns(&mut value, &mut refs);
    if elided.messages == 0 {
        return;
    }
    let Ok(out) = serde_json::to_vec(&value) else {
        return;
    };
    let (core, identity, request) = (state.core.clone(), identity.clone(), request_id.to_string());
    let retained = tokio::task::spawn_blocking(move || {
        core.retain_fragments(&identity, &refs, &request, &options)
    })
    .await
    .unwrap_or(false);
    if !retained {
        state
            .failopen
            .record(Stage::Compress, &"elided reasoning could not be retained");
        return;
    }
    tracing::debug!(
        messages = elided.messages,
        bytes = elided.bytes,
        "left out the reasoning of earlier turns"
    );
    prepared.reasoning_elided_bytes = elided.bytes;
    prepared.body = Bytes::from(out);
    if prepared.json.is_some() {
        prepared.json = Some(value);
    }
}

/// Decide what to send, then stamp the conversation's cache identity on it.
///
/// Stamped here rather than inside, because the identity has to survive every
/// way `rewrite` can decline. The case this feature exists for — a whole
/// request frozen, so nothing compresses — returns `Prepared::passthrough`,
/// and passthrough carries no fingerprint: the prefix was never recorded, the
/// provider's answer about it was never learned, and the state stayed `Warm`
/// for good. Measured: `tracked()` was 0 after three turns that should have
/// filed one entry.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare(
    state: &ProxyState,
    identity: &Identity,
    mode: ProxyMode,
    family: Option<ApiFamily>,
    method: &Method,
    request_headers: &HeaderMap,
    body: Bytes,
    request_id: &str,
    provider: &str,
    route: &Route<'_>,
) -> Prepared {
    let origin = route.origin();
    // A Bedrock stream comes back as AWS event-stream frames, which the
    // retrieve loop does not read: a call to the tool would reach a client
    // that never declared it.
    let retrieve_allowed = !(kompressor_wire::platform(&route.path)
        == kompressor_wire::Platform::Bedrock
        && kompressor_wire::streams_by_path(&route.path));
    // Path-addressed models must participate in identity and pricing before
    // the first cache or compression decision, including on a declined turn.
    let path_model = family.and_then(|_| kompressor_wire::model_in_path(&route.path));
    let identified = prefix_identity(
        state,
        identity,
        family,
        &body,
        provider,
        request_headers,
        path_model.as_deref(),
    );
    let fingerprint = identified.as_ref().map(|found| found.fingerprint);
    // Refcounted: kept to tell a body forwarded as it arrived from a rewrite.
    let original = body.clone();
    // Before anything is decided, so tickets order requests by what each
    // could have known of the others.
    let ticket = state.recompact.ticket();
    // Before `long_ttl` below, which moves the message count this reads.
    // The reservation lives in this frame until the body it is for is built:
    // a request abandoned inside `rewrite` drops it with the future.
    let (cold, reservation) = identified
        .as_ref()
        .and_then(|found| cold_turn(state, family, found, ticket))
        .unzip();
    // Decided once, here: under `adaptive` the question itself moves the
    // conversation's state. Anthropic only; the TTL is its field.
    let proxy = &state.core.config_for(family.map(ApiFamily::provider)).proxy;
    let long_ttl = family == Some(ApiFamily::AnthropicMessages)
        && match proxy.cache_ttl {
            CacheTtl::Default => false,
            CacheTtl::OneHour => true,
            CacheTtl::Adaptive => identified
                .as_ref()
                .is_some_and(|found| state.prefixes.long_ttl(found.fingerprint, found.messages)),
        };
    let mut prepared = rewrite(
        &Request {
            state,
            identity,
            mode,
            family,
            method,
            headers: request_headers,
            request_id,
            provider,
            path_model: path_model.as_deref(),
            conversation: fingerprint,
            long_ttl,
            cold,
            history_is_bound: identified
                .as_ref()
                .is_some_and(|found| history_is_bound(state, found)),
            retrieve_allowed,
        },
        body,
    )
    .await;
    // Whatever the settings: `predicted_cold` reads it when the setting is
    // on, and the observation records the same comparison when it is off, so
    // that a prediction is scored on the requests it would have been made on.
    if let Some(found) = identified.as_ref() {
        state
            .prefixes
            .note_messages(found.fingerprint, found.messages);
    }
    if prepared.prefix.is_none() {
        prepared.prefix = fingerprint;
    }
    prepared.ticket = ticket;
    // Kept only for a recompaction that is waiting to be committed. Any other
    // outcome — the engine declined, timed out, or the body did not shrink —
    // releases the conversation here.
    prepared.reservation = reservation.filter(|_| prepared.pending_recompaction.is_some());
    prepared.messages = identified.as_ref().map(|found| found.messages);
    // After every way `rewrite` can decline, for the reason the identity
    // is stamped here: under the default marker floor Claude Code freezes its
    // whole conversation, so nearly every request is a passthrough, and a TTL
    // applied only to compressed bodies would almost never reach the provider.
    if long_ttl {
        extend_cache_ttl(&mut prepared);
        prepared.one_hour = true;
    }
    if family == Some(ApiFamily::OpenAiChat) {
        elide_reasoning(state, identity, mode, request_id, &mut prepared).await;
    }
    // `proxy.sticky_beta`: decided here, so the observation below describes
    // the header that is sent.
    let sent_headers = sticky_betas(
        state,
        family,
        identified.as_ref(),
        request_headers,
        &mut prepared,
    );
    if let Some(identified) = identified.as_ref() {
        prepared.opening = Some(identified.opening);
        // The control still measures its prefix and honors cache settings,
        // but must never inject hidden exchanges, instructions or tools.
        let rewriting =
            !mode.is_off() && method == Method::POST && super::ingress::is_json(request_headers);
        prepared.starts = rewriting && identified.idle.is_none();
        if rewriting {
            splice_replay(identified, &mut prepared);
            compact_tool_schemas(state, identified, &mut prepared);
            defer_tool_schemas(state, identified, provider, origin, &mut prepared);
            shape_output(state, identified, &mut prepared);
            if proxy.tools_order == ToolsOrder::Pinned {
                pin_tool_order(state, identified, &mut prepared);
            }
        }
        observe_prefix(
            state,
            family,
            request_headers,
            sent_headers.as_ref(),
            &original,
            identified,
            rewriting,
            &mut prepared,
        );
    }
    // The cloud platforms name the model and ask for a stream in the path,
    // not the body.
    prepared.stream |= kompressor_wire::streams_by_path(&route.path);
    if path_model.is_some() {
        prepared.model = path_model;
    }
    prepared
}

/// Put back the `anthropic-beta` tokens this conversation's earlier requests
/// carried, under `proxy.sticky_beta`. Returns the header as it will be sent,
/// when that differs from the client's.
fn sticky_betas(
    state: &ProxyState,
    family: Option<ApiFamily>,
    identified: Option<&Identified>,
    request_headers: &HeaderMap,
    prepared: &mut Prepared,
) -> Option<HeaderMap> {
    if family != Some(ApiFamily::AnthropicMessages)
        || !state
            .core
            .config_for(family.map(ApiFamily::provider))
            .proxy
            .sticky_beta
    {
        return None;
    }
    let found = identified?;
    let mut betas = HeaderMap::new();
    for value in request_headers.get_all("anthropic-beta") {
        betas.append("anthropic-beta", value.clone());
    }
    if !state.stabilizer.keep_betas(found.fingerprint, &mut betas) {
        return None;
    }
    prepared.betas = betas.get("anthropic-beta").cloned();
    Some(betas)
}

/// Ask for one-hour cache entries on whatever `prepared` will send.
///
/// A passthrough body is parsed for it and re-serialized. That changes JSON
/// bytes, never the prompt: the provider keys its cache on the rendered prompt,
/// and `serde_json` here keeps key order and numbers exact. A body that does
/// not parse, or carries no marker, goes out as it was.
fn extend_cache_ttl(prepared: &mut Prepared) {
    let mut parsed = None;
    let value = match prepared.json.as_mut() {
        Some(value) => value,
        None => match serde_json::from_slice::<Value>(&prepared.body) {
            Ok(value) => parsed.insert(value),
            Err(_) => return,
        },
    };
    if crate::cachettl::extend_cache_ttl(value) > 0
        && let Ok(out) = serde_json::to_vec(value)
    {
        prepared.body = Bytes::from(out);
    }
}

/// Put this conversation's answered retrieve exchanges back where they
/// happened, under `proxy.retrieve_replay`. See [`crate::replay`].
///
/// After every rewrite of the messages, so the exchanges are never offered to
/// the engine — a fragment compressed back behind its own handle would be
/// fetched again — and before the observation, so the drift comparison sees
/// what goes upstream.
fn splice_replay(identified: &Identified, prepared: &mut Prepared) {
    prepared.replay_anchor = identified.replay_anchor;
    if identified.replay.is_empty() {
        return;
    }
    let mut parsed = None;
    let value = match prepared.json.as_mut() {
        Some(value) => value,
        None => match serde_json::from_slice::<Value>(&prepared.body) {
            Ok(value) => parsed.insert(value),
            Err(_) => return,
        },
    };
    let inserted = crate::replay::splice(
        value,
        identified.family,
        identified.messages,
        &identified.replay,
    );
    if inserted == 0 {
        return;
    }
    let Ok(out) = serde_json::to_vec(value) else {
        return;
    };
    prepared.body = Bytes::from(out);
    prepared.replayed = identified.replay.size();
    if let Some(value) = parsed {
        prepared.json = Some(value);
    }
    tracing::debug!(
        conversation = format!("{:016x}", identified.fingerprint),
        exchanges = identified.replay.len(),
        messages = inserted,
        tokens = prepared.replayed.tokens,
        "replayed answered retrieve exchanges into the conversation"
    );
}
