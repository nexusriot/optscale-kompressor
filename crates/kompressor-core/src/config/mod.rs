//! Layered configuration.
//!
//! Precedence, lowest to highest: built-in defaults, a TOML file, the
//! environment, then whatever the caller sets programmatically (the CLI). The
//! defaults alone are a working single-tenant deployment, so a first run needs
//! no file at all.
//!
//! Environment names come in two shapes. The structured one is
//! `KOMPRESSOR__SECTION__KEY`; the flat one is the `KOMPRESSOR_<FIELD>` set the
//! service this replaces used, which is honoured so an existing deployment's
//! environment keeps working unchanged.

mod env;
mod hooks;
mod load;
mod maintenance;
mod mcp;
mod policy;
mod providers;
mod proxy;
mod redact;
pub use redact::diagnostic_url;
mod server;
mod storage;
mod upstream;
mod validate;

use std::path::PathBuf;

use kompressor_engine::EngineOptions;
use serde::{Deserialize, Serialize};

pub use env::{EnvEffect, EnvOverride};
pub use hooks::{
    CursorHooksConfig, CursorMcpHooksConfig, CursorShellHooksConfig, ForwardConfig,
    ForwardToolNames, HooksConfig,
};
pub use load::{merge_toml, overlay_dir, overlay_files};
pub use maintenance::{MaintenanceConfig, S3Config};
pub use mcp::{McpConfig, McpServerConfig};
pub use policy::{
    CacheTtl, ColdRecompact, ElisionGate, FrozenPrefix, GuardMode, InterceptConfig, PromptCacheKey,
    PromptCacheRetention, RetrieveExecution, RetrieveTool, SiblingGate, ToolsOrder,
};
pub use providers::{PROVIDERS, ProviderOverrides};
pub use proxy::{DEFAULT_OUTPUT_SHAPING_TEXT, DEFAULT_TOOLS_DEFER_KEEP, ProxyConfig};
pub use server::{ApiKey, AuthConfig, AuthMode, LogConfig, ServerConfig};
pub use storage::{RefsBackend, RefsConfig, RetrieveConfig, StatsFileConfig, StatsIngestConfig};
pub use upstream::{AwsSigV4, SubscriptionUpstream, Upstream};

pub use crate::network::NetworkConfig;

fn default_listen() -> String {
    "127.0.0.1:8817".to_string()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub engine: EngineOptions,
    pub refs: RefsConfig,
    pub stats: StatsFileConfig,
    pub retrieve: RetrieveConfig,
    pub mcp: McpConfig,
    pub proxy: ProxyConfig,
    pub log: LogConfig,
    pub maintenance: MaintenanceConfig,
    /// Hook mode: agents that call this binary from their own hook points
    /// instead of sending traffic through the proxy. Cursor is the one.
    pub hooks: HooksConfig,
    /// How outbound connections leave the machine: directly, or through a
    /// SOCKS5 proxy. See [`crate::network`].
    pub network: NetworkConfig,
    /// Environment overrides that named a value this build does not know, for
    /// the settings where carrying on regardless is not safe. Reported by
    /// [`Config::validate`]; never read from or written to a file.
    #[serde(skip)]
    pub refused_env: Vec<String>,
    /// Every `KOMPRESSOR_*` variable [`Config::apply_env`] was given, and
    /// whether it changed anything. Names only: a value can be a secret.
    /// Never read from or written to a file.
    #[serde(skip)]
    pub env: Vec<EnvOverride>,
    /// The file this configuration was read from, made absolute; `None` for
    /// the built-in defaults. So the Maintenance page can name it in the
    /// commands it shows. Never read from or written to a file.
    #[serde(skip)]
    pub source: Option<PathBuf>,
    /// The overlay files merged over [`Self::source`], in the order they were
    /// applied. See [`overlay_files`]. Never read from or written to a file.
    #[serde(skip)]
    pub overlays: Vec<PathBuf>,
}

#[cfg(test)]
mod env_tests;
#[cfg(test)]
mod tests;
