//! The `[otel]` section: OpenTelemetry export.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::env::{parse_bool_setting, parse_duration};

/// OpenTelemetry trace export.
///
/// The section is always accepted, so one configuration file works for every
/// build; whether anything is exported also depends on the binary having been
/// built with `--features otel`. A build without it, given `enabled = true`,
/// says so at startup and carries on rather than refusing to start.
///
/// Off by default, and what is exported is spans only: the request and
/// compression spans `tracing` already emits (request id, route, status,
/// timings). Payloads and fragments are never attached, whatever `log.payloads`
/// says.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OtelConfig {
    /// Export spans over OTLP. Default off.
    pub enabled: bool,
    /// OTLP/HTTP collector base URL; `/v1/traces` is appended.
    pub endpoint: String,
    /// The `service.name` resource attribute.
    pub service_name: String,
    /// Fraction of traces kept, 0.0 to 1.0 (parent-based, by trace id).
    pub sample_ratio: f64,
    /// Export spans. On whenever `enabled` is; set false for metrics alone.
    pub traces: bool,
    /// Also export the metrics `/metrics` serves (the `kompressor_*` series),
    /// over OTLP, every `metrics_interval`. They stay on `/metrics` too.
    pub metrics: bool,
    #[serde(with = "humantime_serde")]
    pub metrics_interval: Duration,
    /// Send `traceparent` on the requests the proxy makes to the provider, so
    /// a trace continues through it. Off by default: the provider is a third
    /// party and a trace id is a handle they would not otherwise get. A
    /// caller's own `traceparent` is always honoured when export is on.
    pub propagate_upstream: bool,
    /// Per-export timeout.
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    /// Extra request headers for the collector, e.g. an auth token. A secret
    /// belongs here only if the file's mode allows it; `OTEL_EXPORTER_OTLP_HEADERS`
    /// is read as well.
    pub headers: BTreeMap<String, String>,
}

impl OtelConfig {
    /// One `KOMPRESSOR__OTEL__<FIELD>` variable.
    pub(super) fn apply_env(&mut self, field: &str, value: &str) {
        match field {
            "enabled" => self.enabled = parse_bool_setting("otel.enabled", value, self.enabled),
            "endpoint" => self.endpoint = value.to_string(),
            "service_name" => self.service_name = value.to_string(),
            "sample_ratio" => {
                if let Ok(v) = value.parse() {
                    self.sample_ratio = v;
                }
            }
            "timeout" => {
                if let Some(d) = parse_duration(value) {
                    self.timeout = d;
                }
            }
            "metrics_interval" => {
                if let Some(d) = parse_duration(value) {
                    self.metrics_interval = d;
                }
            }
            "traces" => self.traces = parse_bool_setting("otel.traces", value, self.traces),
            "metrics" => self.metrics = parse_bool_setting("otel.metrics", value, self.metrics),
            "propagate_upstream" => {
                self.propagate_upstream =
                    parse_bool_setting("otel.propagate_upstream", value, self.propagate_upstream)
            }
            _ => {}
        }
    }
}

impl Default for OtelConfig {
    fn default() -> Self {
        OtelConfig {
            enabled: false,
            endpoint: "http://127.0.0.1:4318".to_string(),
            service_name: "kompressor".to_string(),
            sample_ratio: 1.0,
            traces: true,
            metrics: true,
            metrics_interval: Duration::from_secs(30),
            propagate_upstream: false,
            timeout: Duration::from_secs(10),
            headers: BTreeMap::new(),
        }
    }
}
