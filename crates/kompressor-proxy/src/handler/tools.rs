//! The request's tool block: whether ours is offered in it, and what is done
//! to keep the client's own from moving between turns.

use bytes::Bytes;
use kompressor_core::config::{ProxyConfig, RetrieveTool};
use kompressor_wire::ApiFamily;
use serde_json::Value;

use super::{Identified, Prepared};
use crate::failopen::Stage;
use crate::{ProxyState, tool};

/// Whether to offer `optscale_kompressor_retrieve` on this request.
///
/// `Auto` asks whether this *conversation* may ever carry a handle, not whether
/// this request already does. The difference was measured at the byte level on
/// 2026-10-07 and it is expensive. A tools block is part of the prompt the
/// provider caches, so offering the tool for the first time mid-conversation
/// changes that prompt and the cache is lost from the tools position on. The
/// capture is unambiguous: at a turn where `cache_read` fell 11,648 -> 10,624,
/// the conversation was byte-identical (28,169 of 28,171 shared), the
/// `instructions` and `model` segments were identical, the agent's own tools
/// block was 10,622 bytes on both turns, and the one thing that changed was the
/// outgoing tools block going from 10,622 bytes without `optscale_kompressor_retrieve`
/// to 13,207 with it.
///
/// So the tool is offered from the first request of a recoverable conversation.
/// It costs its own definition — about 2,585 bytes — on turns that have nothing
/// to retrieve, against a prefix that then never moves. `carries_handle` stays
/// in the condition for the case the mode cannot predict: a client echoing back
/// a handle minted somewhere else.
pub(super) fn offers_retrieve_tool(
    proxy: &ProxyConfig,
    engine_mode: kompressor_engine::Mode,
    carries_handle: bool,
) -> bool {
    match proxy.retrieve_tool {
        RetrieveTool::Never => false,
        RetrieveTool::Always => true,
        RetrieveTool::Auto => engine_mode == kompressor_engine::Mode::Recoverable || carries_handle,
    }
}

/// Forward the request as it arrived — but with the retrieve tool present if
/// this conversation is meant to have it.
///
/// `tools` sits in front of `messages` in the prompt, so an entry that appears
/// on one turn and not the next moves bytes ahead of every cached message and
/// the provider re-caches the lot. Injection used to happen only at the end of
/// `rewrite`, after seven different `return Prepared::passthrough`
/// sites — so a turn that declined, or whose rewrite was thrown away, sent the
/// client's original bytes with no tool in them and the array flipped.
///
/// Measured: with `retrieve_tool = "always"` the tool did not appear until
/// turn seven, because turns three through six were `no_compressible_content`
/// and three discards. `Always` did not mean always.
///
/// Anything unexpected here forwards the untouched body rather than failing
/// the request: a stable prefix is worth a cache re-warm, not a 500.
pub(super) fn passthrough_with_stable_tools(
    proxy: &ProxyConfig,
    engine_mode: kompressor_engine::Mode,
    family: ApiFamily,
    body: Bytes,
    stream: bool,
    model: Option<String>,
    retrieve_allowed: bool,
) -> Prepared {
    let wants_tool = retrieve_allowed
        && offers_retrieve_tool(
            proxy,
            engine_mode,
            tool::carries_handle(&String::from_utf8_lossy(&body)),
        );
    if !wants_tool {
        return Prepared::passthrough(body, stream, model);
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return Prepared::passthrough(body, stream, model);
    };
    if !matches!(tool::inject(&mut value, family), tool::Injection::Injected) {
        return Prepared::passthrough(body, stream, model);
    }
    let Ok(out) = serde_json::to_vec(&value) else {
        return Prepared::passthrough(body, stream, model);
    };
    Prepared {
        body: Bytes::from(out),
        json: Some(value),
        saved_tokens: 0,
        injected: true,
        stream,
        strip_usage: false,
        model,
        // Stamped by `prepare`, which computes it for every request however
        // this one turned out.
        prefix: None,
        messages: None,
        one_hour: false,
        observation: None,
        may_have_forgotten: None,
        opening: None,
        recompacted: None,
        betas: None,
        pending_recompaction: None,
        reservation: None,
        promoting: false,
        starts: false,
        ticket: 0,
        tools_compacted_bytes: 0,
        tools_deferred: Default::default(),
        tools_compactable_bytes: 0,
        reasoning_elided_bytes: 0,
        output_shaping: None,
        sent_compressed: false,
        replay_anchor: None,
        replayed: Default::default(),
    }
}

/// Take the bookkeeping out of this request's tool schemas, under
/// `proxy.tools_compact`, for a conversation whose policy says so. See
/// [`crate::toolcompact`].
///
/// Every request of such a conversation is parsed and re-serialized here,
/// compressed or not: the tool block has to carry the same bytes each turn.
pub(super) fn compact_tool_schemas(
    state: &ProxyState,
    identified: &Identified,
    prepared: &mut Prepared,
) {
    let configured = state
        .core
        .config_for(Some(identified.family.provider()))
        .proxy
        .tools_compact;
    if !state.tool_policies.compacting(
        identified.fingerprint,
        identified.incoming.messages,
        configured,
    ) {
        // Not compacting: measure what it would take out, once for these
        // tool definitions, so the statistics can say whether it would pay.
        let defs = identified.incoming.tool_defs();
        prepared.tools_compactable_bytes = state
            .tool_policies
            .measured(identified.fingerprint, defs)
            .unwrap_or_else(|| {
                let parsed;
                let value = match prepared.json.as_ref() {
                    Some(value) => Some(value),
                    None => {
                        parsed = serde_json::from_slice::<Value>(&prepared.body).ok();
                        parsed.as_ref()
                    }
                };
                let bytes = value
                    .and_then(|value| value.get("tools"))
                    .and_then(Value::as_array)
                    .map_or(0, |tools| crate::toolcompact::compactable_bytes(tools));
                state
                    .tool_policies
                    .measure(identified.fingerprint, defs, bytes);
                bytes
            });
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
    let Some(Value::Array(tools)) = value.get_mut("tools") else {
        return;
    };
    // Measured on the tool list alone: the whole body can also shrink from
    // being re-serialized, and that is not schema this took out.
    let size = |tools: &[Value]| serde_json::to_vec(tools).map_or(0, |bytes| bytes.len());
    let before = size(tools);
    if crate::toolcompact::compact_tools(tools) == 0 {
        return;
    }
    let saved = before.saturating_sub(size(tools));
    if let Ok(out) = serde_json::to_vec(value) {
        prepared.tools_compacted_bytes = saved;
        prepared.body = Bytes::from(out);
    }
}

/// Keep the tools a conversation does not use every turn out of the rendered
/// prompt, under `proxy.tools_defer`. See [`crate::tooldefer`].
///
/// Asked of every Anthropic conversation, on or off, so the answer is on
/// record from its first request. Applied only on the first-party API: the
/// `anthropic` mount or a host of `api.anthropic.com`. Gateways, Bedrock and
/// Vertex refuse the tool-search shape or gate it behind another beta.
pub(super) fn defer_tool_schemas(
    state: &ProxyState,
    identified: &Identified,
    provider: &str,
    origin: &str,
    prepared: &mut Prepared,
) {
    if identified.family != ApiFamily::AnthropicMessages {
        return;
    }
    let config = state.core.config_for(Some(identified.family.provider()));
    let proxy = &config.proxy;
    if !state.defer_policies.compacting(
        identified.fingerprint,
        identified.messages,
        proxy.tools_defer && first_party_anthropic(provider, origin),
    ) {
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
    let mut changed = false;
    if let Some(Value::Array(tools)) = value.get_mut("tools")
        && let Some(deferred) = crate::tooldefer::defer_tools(
            tools,
            &proxy.tools_defer_keep,
            proxy.tools_defer_min_tools,
        )
    {
        prepared.tools_deferred = deferred;
        changed = true;
    }
    // On every request of a deferred conversation, deferred this time or not:
    // a side request replaying the transcript with fewer tools is the case.
    let repaired = crate::tooldefer::repair_history(value);
    if repaired > 0 {
        tracing::debug!(
            repaired,
            "replaced tool-search blocks this request cannot resolve"
        );
    }
    if (changed || repaired > 0)
        && let Ok(out) = serde_json::to_vec(value)
    {
        prepared.body = Bytes::from(out);
    }
}

/// Whether a request goes to Anthropic's own API rather than a gateway or a
/// cloud platform: the `anthropic` mount, or the host itself, and never a
/// Google or AWS host whatever the mount is called.
fn first_party_anthropic(provider: &str, origin: &str) -> bool {
    let host = origin
        .split("://")
        .nth(1)
        .unwrap_or(origin)
        .split([':', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.ends_with("googleapis.com") || host.ends_with("amazonaws.com") {
        return false;
    }
    provider == "anthropic" || host == "api.anthropic.com"
}

/// Append the output-shaping instruction to a treated conversation's system
/// prompt, under `proxy.output_shaping`. See [`crate::outputshape`].
///
/// Asked of every conversation, on or off and in every family, for the
/// reason `compact_tool_schemas` is: the answer is fixed by the first request.
/// Where the text goes is the family's: see
/// [`crate::outputshape::append_instruction_for`].
pub(super) fn shape_output(state: &ProxyState, identified: &Identified, prepared: &mut Prepared) {
    let proxy = &state
        .core
        .config_for(Some(identified.family.provider()))
        .proxy;
    let Some(decision) = state.output_shaping.decide(
        identified.fingerprint,
        identified.opening,
        identified.messages,
        proxy.output_shaping,
        proxy.output_shaping_holdout_pct,
        &proxy.output_shaping_text,
    ) else {
        return;
    };
    prepared.output_shaping = Some(decision.arm);
    let Some(text) = decision.text else {
        return;
    };
    let mut parsed = None;
    let value = match prepared.json.as_mut() {
        Some(value) => value,
        None => match serde_json::from_slice::<Value>(&prepared.body) {
            Ok(value) => parsed.insert(value),
            Err(_) => return,
        },
    };
    if crate::outputshape::append_instruction_for(value, identified.family, &text)
        && let Ok(out) = serde_json::to_vec(value)
    {
        prepared.body = Bytes::from(out);
    }
}

/// Send this request's tools in the order the conversation's first request
/// used, under `proxy.tools_order = "pinned"`. See [`crate::stabilize`].
///
/// The decision is made on the names the client sent, so a request that keeps
/// its order — nearly all of them — is neither parsed nor re-serialized here.
pub(super) fn pin_tool_order(state: &ProxyState, identified: &Identified, prepared: &mut Prepared) {
    let names: Vec<&str> = identified.tool_names.iter().map(String::as_str).collect();
    let Some(pinned) = state.stabilizer.pin_tools(identified.fingerprint, &names) else {
        return;
    };
    let mut parsed = None;
    let value = match prepared.json.as_mut() {
        Some(value) => value,
        None => match serde_json::from_slice::<Value>(&prepared.body) {
            Ok(value) => parsed.insert(value),
            Err(_) => return,
        },
    };
    let Some(Value::Array(tools)) = value.get_mut("tools") else {
        return;
    };
    if crate::stabilize::reorder(tools, &pinned)
        && let Ok(out) = serde_json::to_vec(value)
    {
        prepared.body = Bytes::from(out);
        tracing::debug!("sent the tools in the conversation's first-seen order");
    }
}

/// Add the retrieve tool to a compressed request that should offer it.
/// Returns whether it was added.
pub(super) fn offer_tool(
    state: &ProxyState,
    proxy: &ProxyConfig,
    engine_mode: kompressor_engine::Mode,
    family: ApiFamily,
    body: &Bytes,
    walk: &kompressor_wire::Walk,
    value: &mut Value,
) -> bool {
    let carries_handle = tool::carries_handle(&String::from_utf8_lossy(body))
        || walk
            .origins
            .iter()
            .filter_map(|origin| walk.current_text(origin))
            .any(tool::carries_handle);
    let wants_tool = offers_retrieve_tool(proxy, engine_mode, carries_handle);
    let mut injected = false;
    if wants_tool {
        match tool::inject(value, family) {
            tool::Injection::Injected => injected = true,
            tool::Injection::ClientOwnsTool => {
                tracing::debug!("the client declares the tool itself; execution is its own")
            }
            tool::Injection::NotNeeded => {}
            tool::Injection::Unsupported => state
                .failopen
                .record(Stage::Inject, &"a tools field we do not understand"),
        }
    }
    injected
}
