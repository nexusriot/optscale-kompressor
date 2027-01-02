//! Printing a configuration without its secrets.

use super::Config;

/// Omit credentials, query parameters and fragments from endpoint diagnostics.
pub fn diagnostic_url(value: &str) -> String {
    let bare = value.split(['?', '#']).next().unwrap_or_default();
    if !bare.contains('@') {
        return bare.to_owned();
    }
    let Ok(mut url) = url::Url::parse(bare) else {
        return "<redacted>".into();
    };
    if url.set_password(None).is_err() || url.set_username("").is_err() {
        return "<redacted>".into();
    }
    let mut shown = url.to_string();
    if !bare.ends_with('/') && url.path() == "/" {
        shown.pop();
    }
    shown
}

impl Config {
    /// The config as TOML, with secrets replaced.
    pub fn redacted_toml(&self) -> String {
        let mut copy = self.clone();
        if !copy.auth.secret.is_empty() {
            copy.auth.secret = "<redacted>".to_string();
        }
        for key in &mut copy.auth.keys {
            key.key = "<redacted>".to_string();
        }
        if !copy.hooks.forward.key.is_empty() {
            copy.hooks.forward.key = "<redacted>".to_string();
        }
        if !copy.maintenance.s3.secret_access_key.is_empty() {
            copy.maintenance.s3.secret_access_key = "<redacted>".to_string();
        }
        // `redis://user:password@host`: the password goes, the rest stays so
        // the address can still be read.
        if let Some((scheme, rest)) = copy.refs.redis_url.split_once("://")
            && let Some((auth, host)) = rest.rsplit_once('@')
        {
            let user = auth.split_once(':').map_or("", |(user, _)| user);
            copy.refs.redis_url = format!("{scheme}://{user}:<redacted>@{host}");
        }
        if !copy.network.socks5_password.is_empty() {
            copy.network.socks5_password = "<redacted>".to_string();
        }
        copy.network.socks5 = crate::network::redact_url_password(&copy.network.socks5);
        copy.maintenance.s3.endpoint = diagnostic_url(&copy.maintenance.s3.endpoint);
        for upstream in &mut copy.proxy.upstreams {
            upstream.base_url = diagnostic_url(&upstream.base_url);
            if let Some(subscription) = &mut upstream.subscription {
                subscription.base_url = diagnostic_url(&subscription.base_url);
            }
            for value in upstream.headers.values_mut() {
                *value = "<redacted>".to_string();
            }
        }
        // A fronted MCP server's environment is where its token lives, and it
        // was printed whole: `GITHUB_TOKEN = "ghp_..."` to anyone who could
        // read `/v1/config`. The names stay, since which variables a server is
        // given is the part worth seeing; every value goes, since nothing
        // here can tell a token from a path.
        for server in &mut copy.mcp.servers {
            for value in server.env.values_mut() {
                *value = "<redacted>".to_string();
            }
        }
        toml::to_string_pretty(&copy).unwrap_or_else(|e| format!("# could not render config: {e}"))
    }
}
