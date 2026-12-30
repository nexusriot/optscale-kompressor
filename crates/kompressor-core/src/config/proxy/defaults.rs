//! What `[proxy]` is when nothing is configured.

use std::collections::BTreeMap;
use std::time::Duration;

use super::{DEFAULT_OUTPUT_SHAPING_TEXT, DEFAULT_TOOLS_DEFER_KEEP, ProxyConfig};
use crate::config::policy::{
    CacheTtl, ColdRecompact, ElisionGate, FrozenPrefix, GuardMode, InterceptConfig, PromptCacheKey,
    PromptCacheRetention, RetrieveExecution, RetrieveTool, SiblingGate, ToolsOrder,
};

impl Default for ProxyConfig {
    fn default() -> Self {
        ProxyConfig {
            enabled: true,
            compress: true,
            min_tokens: 512,
            compress_timeout: Duration::from_secs(2),
            compress_timeout_cached: Duration::from_secs(10),
            max_body_bytes: 64 * 1024 * 1024,
            guard_thinking: GuardMode::Observe,
            guard_thinking_prefix: GuardMode::Observe,
            guard_upstream_body: GuardMode::Observe,
            upstream_connect_timeout: Duration::from_secs(10),
            upstream_read_timeout: Duration::from_secs(600),
            upstream_reconnect_interval: Duration::from_secs(300),
            retrieve_tool: RetrieveTool::Auto,
            frozen_prefix: FrozenPrefix::Marker,
            cache_ttl: CacheTtl::Default,
            prompt_cache_retention: PromptCacheRetention::Default,
            prompt_cache_key: PromptCacheKey::Client,
            tools_order: ToolsOrder::Client,
            sticky_beta: false,
            retrieve_replay: false,
            reasoning_elide_models: Vec::new(),
            tools_compact: false,
            tools_defer: false,
            tools_defer_min_tools: 12,
            tools_defer_keep: DEFAULT_TOOLS_DEFER_KEEP
                .iter()
                .map(|name| name.to_string())
                .collect(),
            output_shaping: false,
            output_shaping_holdout_pct: 50,
            output_shaping_text: DEFAULT_OUTPUT_SHAPING_TEXT.to_string(),
            cold_recompact: ColdRecompact::Off,
            cold_recompact_margin: Duration::from_secs(60),
            superseded_reads: false,
            matured_reads: false,
            matured_quiesce_turns: 5,
            matured_max_hold_turns: 25,
            matured_min_bytes: 2_048,
            cache_keep_warm: true,
            cache_keep_warm_zero_tokens: true,
            cache_keep_warm_interval: Duration::from_secs(270),
            cache_keep_warm_max_pings: 11,
            cache_keep_warm_background_pings: 4,
            cache_keep_warm_learned_stop: true,
            cache_keep_warm_background_prior: false,
            cache_keep_warm_one_hour: false,
            cache_keep_warm_one_hour_delay: Duration::from_secs(55 * 60),
            cache_keep_warm_max_conversations: 1_024,
            retrieve_execution: RetrieveExecution::Server,
            retrieve_max_rounds: 3,
            retrieve_max_tokens_per_request: 16_384,
            retrieve_attach_siblings: false,
            elision_gate: ElisionGate::Fixed,
            net_cost_gate: kompressor_engine::gate::NetCostModel::default(),
            keep_inline_max_percent: 40,
            stream_buffer_bytes: 256 * 1024,
            stream_buffer_timeout: Duration::ZERO,
            stream_intercept_bytes: 1024 * 1024,
            stream_intercept_timeout: Duration::from_secs(90),
            stream_keepalive: Duration::from_secs(10),
            stream_content_grace_bytes: 8192,
            force_usage: true,
            stale_read: true,
            // Off: on this costs every token of compression on the codex path.
            websocket_relay: true,
            // Off: an age rule is a guess, and guessing cold is the expensive
            // mistake. The observed-zero-cache-read signal needs no config.
            prefix_cache_ttl: Duration::ZERO,
            // Off: a file on disk is a deployment's decision to make.
            state_path: String::new(),
            state_save_interval: Duration::from_secs(60),
            state_load: true,
            message_memo: false,
            message_memo_bytes: 256 * 1024 * 1024,
            sibling_gate: SiblingGate::Observe,
            sibling_gate_max_wait: Duration::from_secs(3),
            record_tool_sizes: false,
            upstreams: Vec::new(),
            default_upstream: String::new(),
            allow_insecure_upstream: false,
            intercept: InterceptConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}
