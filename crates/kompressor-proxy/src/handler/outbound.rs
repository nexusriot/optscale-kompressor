//! The last steps before the request goes upstream: what is sent, in which
//! coding, under which headers, and what is settled once that is known.

use std::sync::atomic::Ordering;

use bytes::Bytes;
use http::HeaderMap;
use kompressor_core::auth::Identity;
use kompressor_core::config::{ProxyConfig, RetrieveExecution, Upstream};
use kompressor_wire::ApiFamily;
use serde_json::Value;

use super::Prepared;
use super::ingress::{Arrived, model_for_upstream};
use super::prefix::record_replay;
use crate::authmode::AuthMode;
use crate::bodycodec::BodyEncoding;
use crate::failopen::Stage;
use crate::keepwarm::{KeepWarmPlan, PingContext, keep_warm_for};
use crate::retrieve::Retriever;
use crate::route::Route;
use crate::upstream::Outbound;
use crate::{ProxyState, bodycapture, headers as header_policy};

/// Settle what `prepared` sends and build the request for it, with the plan
/// for keeping its cache warm afterwards.
#[allow(clippy::too_many_arguments)]
pub(super) fn outbound_request(
    state: &ProxyState,
    proxy: &ProxyConfig,
    identity: &Identity,
    family: Option<ApiFamily>,
    parts: &http::request::Parts,
    upstream: &Upstream,
    route: &Route<'_>,
    auth_mode: AuthMode,
    request_id: &str,
    arrived: Arrived,
    prepared: &mut Prepared,
) -> (Outbound, Option<KeepWarmPlan>) {
    // Cheap: `Bytes` is refcounted, and this is what tells a rewritten body
    // from one the engine declined.
    let decoded = arrived.decoded.clone();
    // After every rewrite, on the body as it will go out, and before anything
    // copies it: the keep-warm ping and the capture below both read it.
    guard_the_rewrite(state, family, route.origin(), &decoded, prepared);
    capture_bodies(&parts.headers, request_id, &decoded, &prepared.body);

    let upstream_headers =
        outbound_headers(&parts.headers, upstream, request_id, auth_mode, prepared);
    let keep_warm = keep_warm_for(
        state,
        family,
        prepared,
        &decoded,
        PingContext {
            url: &route.url,
            upstream_headers: &upstream_headers,
            request_id,
            tenant: identity.tenant.as_str(),
            upstream: route.origin(),
        },
    );
    let encoding = arrived.encoding;
    let (outbound_body, sent_as_received) = encode_outbound(state, arrived, prepared);
    prepared.sent_compressed = !sent_as_received && prepared.saved_tokens > 0;
    count_giving_up_after_compressed(state, prepared);
    // Charged once it is known that the spliced body is the one going out.
    record_replay(state, identity, request_id, prepared.replayed);
    commit_recompaction(state, request_id, prepared);
    // A mount may strip a client bearer or supply one of its own.
    let signer = aws_signer(upstream, &upstream_headers);
    let mut outbound = build_outbound(
        state,
        proxy,
        parts.method.clone(),
        route.url.clone(),
        upstream_headers,
        outbound_body,
        encoding,
        prepared,
    );
    if let Some(signer) = signer {
        outbound = outbound.with_signer(signer);
    }
    (outbound, keep_warm)
}

/// Counting only. A request that went out as the client sent it, having given
/// up somewhere, in a conversation an earlier turn of which went out
/// compressed: see `Stage::AfterCompressed` for why that one is worth a number
/// of its own.
fn count_giving_up_after_compressed(state: &ProxyState, prepared: &Prepared) {
    if !prepared.sent_compressed
        && let Some(stage) = crate::failopen::failed_open_here()
        && let Some(conversation) = prepared.prefix
        && state.prefixes.was_compressed(conversation)
    {
        state.failopen.record(
            Stage::AfterCompressed,
            &format_args!(
                "gave up at {} after an earlier turn went out compressed",
                stage.as_str()
            ),
        );
    }
}

/// The SigV4 signer for an upstream configured with `aws_sigv4`, unless the
/// client authenticates with a bearer key (which covers no body and is
/// forwarded) or the proxy has no AWS credentials, in which case the client's
/// own headers go out and the provider decides.
fn aws_signer(upstream: &Upstream, headers: &HeaderMap) -> Option<crate::sigv4::Signer> {
    let config = upstream.aws_sigv4.as_ref()?;
    if crate::sigv4::uses_bearer(headers) {
        return None;
    }
    let Some(credentials) = crate::sigv4::Credentials::from_env() else {
        tracing::warn!(
            upstream = %upstream.name,
            "aws_sigv4 is set but AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY are not; forwarding the client's signature"
        );
        return None;
    };
    Some(crate::sigv4::Signer {
        region: config.region.clone(),
        service: config.service.clone(),
        credentials,
    })
}

/// The client's original goes out instead of the rewrite, so nothing was
/// recompacted: the provider will cache these bytes, and the conversation
/// keeps the freeze and the ledger that go with them. Dropping the reservation
/// frees it for the next turn that finds the cache gone.
fn forget_the_rewrite(state: &ProxyState, prepared: &mut Prepared) {
    prepared.pending_recompaction = None;
    prepared.reservation = None;
    prepared.recompacted = None;
    prepared.replayed = Default::default();
    if let Some(seen) = prepared.observation.as_mut() {
        seen.recompacted = None;
        seen.ledger_reads = 0;
    }
    // The drift tracker was told the rewritten body went out. It did not: the
    // next request is to be compared with the client's own bytes on both
    // sides.
    if let Some(conversation) = prepared.prefix {
        state.drift.sent_as_received(conversation, prepared.ticket);
    }
}

/// Both bodies, before either is re-encoded, when a capture is asked for.
/// Which byte changed is the one question the aggregates cannot answer, and
/// whether it changed on the way in or on the way out is what says who
/// changed it. Off unless `KOMPRESSOR_BODY_CAPTURE` names a file.
fn capture_bodies(headers: &HeaderMap, request_id: &str, decoded: &Bytes, sent: &Bytes) {
    let capturing = bodycapture::path();
    if capturing.is_some() {
        let beta = crate::drift::beta_fingerprint(headers);
        bodycapture::record(&capturing, request_id, "client->proxy", decoded, Some(beta));
        bodycapture::record(&capturing, request_id, "proxy->upstream", sent, None);
    }
}

/// The headers this request goes upstream with.
fn outbound_headers(
    headers: &HeaderMap,
    upstream: &Upstream,
    request_id: &str,
    auth_mode: AuthMode,
    prepared: &mut Prepared,
) -> HeaderMap {
    let mut upstream_headers =
        header_policy::upstream_headers(headers, upstream, request_id, auth_mode);
    // `proxy.sticky_beta`, decided in `prepare`: before the keep-warm plan
    // copies these headers, so a ping carries the tokens its request did.
    if let Some(betas) = prepared.betas.take() {
        upstream_headers.remove("anthropic-beta");
        upstream_headers.insert("anthropic-beta", betas);
    }
    upstream_headers
}

/// What actually goes out. Unchanged means unchanged: the bytes that
/// arrived, in the coding they arrived in. Only a body this proxy rewrote
/// is re-encoded, and if that fails the original ships rather than a body
/// whose `content-encoding` lies about it.
///
/// With the bytes, whether they are the client's own rather than a rewrite.
fn encode_outbound(state: &ProxyState, arrived: Arrived, prepared: &mut Prepared) -> (Bytes, bool) {
    if prepared.body == arrived.decoded {
        // Unchanged: the bytes that arrived, in the coding they arrived in.
        (arrived.wire, true)
    } else if !arrived.encoding.is_encoded() {
        (prepared.body.clone(), false)
    } else {
        let encoded = if state.encode_fault.swap(false, Ordering::Relaxed) {
            None
        } else {
            arrived.encoding.encode(&prepared.body)
        };
        match encoded {
            Some(encoded) => (encoded, false),
            None => {
                state
                    .failopen
                    .record(Stage::Parse, &"the rewritten body could not be re-encoded");
                forget_the_rewrite(state, prepared);
                (arrived.wire, true)
            }
        }
    }
}

/// The commit point of a recompaction: this body is what the provider will
/// cache, so from here the conversation has no freeze and its ledger holds
/// what this turn decided.
fn commit_recompaction(state: &ProxyState, request_id: &str, prepared: &mut Prepared) {
    if let Some((conversation, decided)) = prepared.pending_recompaction.take()
        && let Some(reservation) = prepared.reservation.take()
    {
        state.prefixes.lower_floor(conversation);
        let held = reservation.commit(&decided);
        tracing::info!(
            request_id = %request_id,
            how = prepared.recompacted.map(|(kind, _)| kind.as_str()),
            reads_decided = held,
            // Beside the claim, because the claim is only that the freeze was
            // lifted and the whole conversation offered to the engine. On
            // three runs of 2026-11-21/22 that line was read as a saving and
            // the figure was nought: the conversation held nothing to remove.
            saved_tokens = prepared.saved_tokens,
            "the provider's cache was gone; recompacted the whole conversation"
        );
    }
}

/// The retrieve loop's side of this request, when the tool was added to it.
///
/// Server-side execution is the point of the whole design: a client that
/// cannot answer a tool it never declared would otherwise be handed the
/// call, and that is the failure this mode exists to prevent.
pub(super) fn server_side_retriever(
    state: &ProxyState,
    proxy: &ProxyConfig,
    identity: &Identity,
    request_id: &str,
    family: Option<ApiFamily>,
    prepared: &Prepared,
    outbound: &Outbound,
) -> Option<Retriever> {
    (prepared.injected && proxy.retrieve_execution == RetrieveExecution::Server).then(|| {
        Retriever::new(
            state.core.clone(),
            identity.clone(),
            request_id.to_string(),
            family
                .map(ApiFamily::as_str)
                .unwrap_or("unknown")
                .to_string(),
            prepared.model.clone(),
            state.prefixes.clone(),
            // `prepare` guarantees this is the conversation fingerprint
            // whenever the request had one, including on the paths where
            // compression itself declined.
            prepared.prefix,
        )
        .with_timing(outbound.timing())
        .with_siblings(proxy.retrieve_attach_siblings)
    })
}

/// The request itself. A streamed one is not put under a read timeout: how
/// long a model may think between events is not this proxy's to say.
#[allow(clippy::too_many_arguments)]
fn build_outbound(
    state: &ProxyState,
    proxy: &ProxyConfig,
    method: http::Method,
    url: String,
    headers: HeaderMap,
    body: Bytes,
    encoding: BodyEncoding,
    prepared: &Prepared,
) -> Outbound {
    let mut outbound = Outbound::new(state.upstream.clone(), method, url, headers, body, encoding);
    if let Some(json) = prepared.json.clone() {
        outbound = outbound.with_json(json);
    }
    if !prepared.stream {
        outbound = outbound.with_timeout(proxy.upstream_read_timeout);
    }
    outbound
}

/// Run the stability guards (`proxy.guard_thinking`,
/// `proxy.guard_upstream_body`) over a rewritten body, and under `enforce`
/// put the client's original back in its place. See [`crate::guard`].
///
/// Both bodies are parsed again here rather than taken from `prepared.json`:
/// what is checked has to be the bytes that go out, after every rewrite and
/// its serialisation, and the client's as they arrived. A body this proxy did
/// not change is not looked at.
fn guard_the_rewrite(
    state: &ProxyState,
    family: Option<ApiFamily>,
    origin: &str,
    decoded: &Bytes,
    prepared: &mut Prepared,
) {
    use crate::guard::{Guard, Verdict, check_thinking, check_upstream_body};
    use kompressor_core::config::GuardMode;

    if prepared.body != *decoded
        && let Some(fault) = state
            .rewrite_fault
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        && let Ok(mut value) = serde_json::from_slice::<Value>(&prepared.body)
    {
        fault(&mut value);
        if let Ok(out) = serde_json::to_vec(&value) {
            prepared.body = Bytes::from(out);
        }
    }
    let Some(family) = family else {
        return;
    };
    if prepared.body == *decoded {
        return;
    }
    let config = state.core.config_for(Some(family.provider()));
    let thinking = config.proxy.guard_thinking;
    let upstream_body = config.proxy.guard_upstream_body;
    if !thinking.checks() && !upstream_body.checks() {
        return;
    }
    let (Ok(original), Ok(sent)) = (
        serde_json::from_slice::<Value>(decoded),
        serde_json::from_slice::<Value>(&prepared.body),
    ) else {
        return;
    };
    let mut enforced: Option<(Guard, String)> = None;
    for (guard, mode) in [
        (Guard::Thinking, thinking),
        (Guard::UpstreamBody, upstream_body),
    ] {
        if !mode.checks() {
            continue;
        }
        let verdict = match guard {
            Guard::Thinking => check_thinking(&original, &sent, family),
            Guard::UpstreamBody => check_upstream_body(&original, &sent, family),
        };
        match verdict {
            Verdict::Pass => {}
            Verdict::ClientInvalid(reason) => state.guards.client_invalid(&reason),
            Verdict::Trip(reason) => {
                state.guards.trip(guard, mode, &reason);
                if mode == GuardMode::Enforce && enforced.is_none() {
                    enforced = Some((guard, reason));
                }
            }
        }
    }
    let Some((guard, reason)) = enforced else {
        return;
    };
    state
        .failopen
        .record(Stage::Guard, &format_args!("{}: {reason}", guard.as_str()));
    // The client's bytes, with only the model renamed where its upstream
    // needs that: the one change made before any rewrite, and not one a
    // guard checks.
    prepared.body = model_for_upstream(decoded.clone(), Some(family), origin);
    prepared.json = None;
    prepared.saved_tokens = 0;
    prepared.injected = false;
    prepared.strip_usage = false;
    prepared.tools_compacted_bytes = 0;
    prepared.tools_deferred = Default::default();
    prepared.reasoning_elided_bytes = 0;
    forget_the_rewrite(state, prepared);
}
