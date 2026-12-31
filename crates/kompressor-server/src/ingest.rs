//! `POST /v1/stats/ingest`: statistics other accounts' hooks send
//! (docs/DESIGN.md §14.1b).
//!
//! What a sender is told is acknowledged is what it forgets, so nothing is
//! answered before it is committed, and nothing is dropped without a word.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use kompressor_stats::agents::Document;
use kompressor_stats::agents::ingest::{IngestError, Limits};
use metrics::counter;

use crate::api::authenticate;
use crate::error::ApiError;
use crate::middleware::json_response;
use crate::state::ServerState;

/// Three times what a full document takes.
const MAX_BODY: usize = 1024 * 1024;
/// How long to wait for the statistics writer before saying it is busy. A
/// sender gives up after five seconds.
const WAIT: Duration = Duration::from_secs(4);

pub(crate) fn ingest_routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/stats/ingest", post(ingest))
        .route_layer(axum::middleware::from_fn(crate::middleware::same_site_only))
}

async fn ingest(
    State(state): State<Arc<ServerState>>,
    request: Request,
) -> Result<Response, ApiError> {
    let result = file(&state, request).await;
    let status = match &result {
        Ok(_) => StatusCode::OK,
        Err(error) => error.status(),
    };
    // The source is no label: callers choose it, and each new one would be a
    // series for good.
    counter!("kompressor_ingest_requests_total", "status" => status.as_str().to_string())
        .increment(1);
    result
}

async fn file(state: &Arc<ServerState>, request: Request) -> Result<Response, ApiError> {
    let config = state.core.config();
    if !config.stats.ingest.enabled || !config.stats.enabled {
        return Err(ApiError::NotFound(
            "this service does not take statistics: stats.ingest.enabled is off".into(),
        ));
    }
    let (parts, body) = request.into_parts();
    let identity = authenticate(state, &parts.headers)?;
    // A page can post text without asking first, but not this.
    if !is_json(&parts.headers) {
        return Err(ApiError::Invalid(
            "content-type must be application/json".into(),
        ));
    }
    let bytes = axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| ApiError::TooLarge)?;
    let document: Document = crate::error::parse_body(&bytes)?;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let days = i64::from(config.stats.retention_days);
    let limits = Limits {
        rows_per_day: config.stats.ingest.max_rows_per_day,
        oldest_ms: (days > 0).then(|| now_ms - days * 86_400_000),
    };
    let path = config.stats.path.clone();
    let tenant = identity.tenant.as_str().to_string();
    let sink = state.core.stats().clone();
    let answer = tokio::task::spawn_blocking(move || {
        sink.ingest(path, tenant, document, limits, now_ms, WAIT)
    })
    .await
    .map_err(|error| ApiError::Internal(error.to_string()))??;

    for (result, rows) in [
        ("accepted", answer.accepted),
        ("duplicate", answer.duplicate),
        ("refused", answer.refused.len() as u64),
    ] {
        counter!("kompressor_ingest_rows_total", "result" => result).increment(rows);
    }
    Ok(json_response(&answer))
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
}

impl From<IngestError> for ApiError {
    fn from(error: IngestError) -> ApiError {
        match error {
            IngestError::Invalid(message) => ApiError::Invalid(message),
            IngestError::SameDatabase => ApiError::Conflict(error.to_string()),
            IngestError::Limited(message) => ApiError::Limited(message),
            IngestError::Busy => ApiError::Busy(error.to_string()),
            IngestError::Stats(error) => ApiError::Internal(error.to_string()),
        }
    }
}
