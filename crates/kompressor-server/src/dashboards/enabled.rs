//! The two reports that need something only this side knows: which opt-in
//! settings are on, and the hook-mode (Cursor) results.

use std::sync::Arc;

use axum::response::Response;
use kompressor_stats::advisor::AdvisorReport;

use super::{Format, View, answer};
use crate::error::ApiError;
use crate::state::ServerState;

/// Tell the advisor which of the settings it speaks of are already on.
pub(super) fn mark_enabled(state: &ServerState, report: &mut AdvisorReport) {
    // The report knows the traffic; only this side knows what is on.
    // "On" is on for any provider the setting can apply to.
    use kompressor_core::config::{ColdRecompact, PromptCacheKey, ToolsOrder};
    let core = &state.core;
    let any = |on: &dyn Fn(&kompressor_core::config::ProxyConfig) -> bool| {
        [None, Some("anthropic"), Some("openai")]
            .into_iter()
            .any(|provider| on(&core.config_for(provider).proxy))
    };
    for (setting, enabled) in [
        ("tools_order", any(&|p| p.tools_order == ToolsOrder::Pinned)),
        ("sticky_beta", any(&|p| p.sticky_beta)),
        (
            "prompt_cache_key",
            any(&|p| p.prompt_cache_key == PromptCacheKey::Conversation),
        ),
        ("tools_compact", any(&|p| p.tools_compact)),
        ("tools_defer", any(&|p| p.tools_defer)),
        (
            "cold_recompact",
            any(&|p| p.cold_recompact != ColdRecompact::Off),
        ),
        (
            "superseded_reads, matured_reads",
            any(&|p| p.superseded_reads || p.matured_reads),
        ),
        (
            "reasoning_elide_models",
            any(&|p| !p.reasoning_elide_models.is_empty()),
        ),
    ] {
        report.mark_enabled(setting, enabled);
    }
}

/// What the page needs to know about Cursor before it asks for any data:
/// whether to offer the tab, and what to say when it is empty.
pub(super) async fn cursor_settings(state: &Arc<ServerState>) -> serde_json::Value {
    let ingest = state.core.config().stats.ingest.enabled;
    // Without statistics, or with none yet, there is nothing to offer.
    let recorded = state
        .with_stats(|reader| reader.has_hook_rows())
        .await
        .unwrap_or(false);
    serde_json::json!({ "tab": ingest || recorded, "ingest": ingest })
}

/// A source id, as the page's own list of them spells it.
pub(super) fn source(asked: Option<&str>) -> Result<Option<String>, ApiError> {
    match asked.map(str::trim) {
        None | Some("") => Ok(None),
        Some(id) if id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(Some(id.to_ascii_lowercase()))
        }
        Some(_) => Err(ApiError::Invalid("source must be 16 hex digits".into())),
    }
}

/// Whose rows, from when, and from which sender.
pub(super) struct CursorAsked {
    pub(super) tenant: String,
    pub(super) from_ms: i64,
    pub(super) to_ms: i64,
    pub(super) source: Option<String>,
}

/// `/cursor`: hook-mode results per agent tool (docs/CURSOR.md).
pub(super) async fn cursor(
    state: &Arc<ServerState>,
    asked: CursorAsked,
    format: Format,
    now: i64,
    window: String,
) -> Result<Response, ApiError> {
    let report: kompressor_stats::CursorReport = state
        .with_stats(move |r| {
            r.cursor(
                &asked.tenant,
                asked.from_ms,
                asked.to_ms,
                asked.source.as_deref(),
            )
        })
        .await?;
    Ok(answer(format, View::Cursor, now, window, report))
}
