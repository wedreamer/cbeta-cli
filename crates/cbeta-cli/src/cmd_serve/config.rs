//! Configuration for `cbeta serve --http` (CLI flags override env vars).

use std::time::Duration;

use crate::cli_resolve::CliOut;

/// Default idle session TTL (1 hour) for stateful HTTP MCP sessions.
const DEFAULT_SESSION_TTL_SECS: u64 = 3600;
/// Default max concurrent blocking search/MCP requests.
const DEFAULT_MAX_CONCURRENCY: usize = 16;

/// Resolved HTTP server options for `cbeta serve --http`.
#[derive(Debug, Clone)]
pub struct ServeHttpConfig {
    /// Listen address (`host:port`).
    pub addr: String,
    /// Stateless Streamable HTTP mode (no `mcp-session-id`, JSON replies).
    pub stateless: bool,
    /// Idle session timeout for stateful mode (`None` disables eviction).
    pub session_ttl: Option<Duration>,
    /// Extra allowed `Host` header entries (`*` disables Host validation).
    pub extra_allowed_hosts: Vec<String>,
    /// Optional Bearer token for `/mcp` and `/search` (`/healthz` stays open).
    pub auth_token: Option<String>,
    /// Max concurrent blocking search/MCP calls.
    pub max_concurrency: usize,
}

impl ServeHttpConfig {
    /// Default config for simple `serve --http ADDR` invocation (reads env overrides).
    pub fn from_addr(addr: &str) -> Self {
        Self::from_cli(addr, false, None, &[], None, None)
    }

    /// Merge CLI options from [`CliOut`] with env fallbacks.
    pub fn from_cli_out(addr: &str, out: &CliOut) -> Self {
        Self::from_cli(
            addr,
            out.stateless,
            out.session_ttl,
            &out.allowed_hosts,
            out.auth_token.as_deref(),
            out.max_concurrency,
        )
    }

    fn from_cli(
        addr: &str,
        cli_stateless: bool,
        cli_session_ttl: Option<u64>,
        cli_allowed_hosts: &[String],
        cli_auth_token: Option<&str>,
        cli_max_concurrency: Option<usize>,
    ) -> Self {
        let stateless = cli_stateless || env_bool("CBETA_HTTP_STATELESS");
        let ttl_secs = cli_session_ttl
            .or_else(|| env_u64("CBETA_HTTP_SESSION_TTL"))
            .unwrap_or(DEFAULT_SESSION_TTL_SECS);
        let session_ttl = if ttl_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(ttl_secs))
        };

        let mut extra_allowed_hosts: Vec<String> = cli_allowed_hosts
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if let Ok(raw) = std::env::var("CBETA_ALLOWED_HOSTS") {
            for item in raw.split(',') {
                let t = item.trim();
                if !t.is_empty() {
                    extra_allowed_hosts.push(t.to_string());
                }
            }
        }

        let auth_token = cli_auth_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                std::env::var("CBETA_HTTP_TOKEN")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });

        let max_concurrency = cli_max_concurrency
            .or_else(|| env_usize("CBETA_HTTP_MAX_CONCURRENCY"))
            .unwrap_or(DEFAULT_MAX_CONCURRENCY)
            .clamp(1, 256);

        Self {
            addr: addr.to_string(),
            stateless,
            session_ttl,
            extra_allowed_hosts,
            auth_token,
            max_concurrency,
        }
    }
}

fn env_bool(name: &str) -> bool {
    std::env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse::<u64>().ok()
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse::<usize>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_paths::env_lock;

    #[test]
    fn config_reads_cli_and_env_overrides() {
        let _g = env_lock();
        std::env::set_var("CBETA_HTTP_STATELESS", "true");
        std::env::set_var("CBETA_HTTP_SESSION_TTL", "0");
        std::env::set_var("CBETA_ALLOWED_HOSTS", "a.example.com, b.example.com");
        std::env::set_var("CBETA_HTTP_TOKEN", "env-secret");
        std::env::set_var("CBETA_HTTP_MAX_CONCURRENCY", "32");

        let cfg = ServeHttpConfig::from_addr("0.0.0.0:1873");
        assert!(cfg.stateless);
        assert!(cfg.session_ttl.is_none());
        assert_eq!(
            cfg.extra_allowed_hosts,
            vec!["a.example.com", "b.example.com"]
        );
        assert_eq!(cfg.auth_token.as_deref(), Some("env-secret"));
        assert_eq!(cfg.max_concurrency, 32);

        let cli_override = ServeHttpConfig::from_cli_out(
            "127.0.0.1:0",
            &CliOut {
                stateless: false,
                session_ttl: Some(600),
                allowed_hosts: vec!["cli.example.com".into()],
                auth_token: Some("cli-secret".into()),
                max_concurrency: Some(8),
                ..CliOut::default()
            },
        );
        assert_eq!(cli_override.session_ttl, Some(Duration::from_secs(600)));
        assert_eq!(cli_override.auth_token.as_deref(), Some("cli-secret"));
        assert_eq!(cli_override.max_concurrency, 8);
        assert!(cli_override
            .extra_allowed_hosts
            .contains(&"cli.example.com".to_string()));

        std::env::remove_var("CBETA_HTTP_STATELESS");
        std::env::remove_var("CBETA_HTTP_SESSION_TTL");
        std::env::remove_var("CBETA_ALLOWED_HOSTS");
        std::env::remove_var("CBETA_HTTP_TOKEN");
        std::env::remove_var("CBETA_HTTP_MAX_CONCURRENCY");
    }
}
