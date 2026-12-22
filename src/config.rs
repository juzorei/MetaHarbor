//! Configuration loading, environment overrides and validation.

use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

/// Engines implemented by this build. Order matches the default config.
pub const BUILTIN_ENGINES: [&str; 10] = [
    "wikipedia",
    "duckduckgo",
    "mojeek",
    "hackernews",
    "stackoverflow",
    "reddit",
    "github",
    "npm",
    "arxiv",
    "lobsters",
];

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8080";
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_MAX_RESULTS: usize = 20;
pub const DEFAULT_USER_AGENT: &str = concat!(
    "MetaHarbor/",
    env!("CARGO_PKG_VERSION"),
    " (self-hosted metasearch)"
);

pub const MIN_TIMEOUT_MS: u64 = 1;
pub const MAX_TIMEOUT_MS: u64 = 120_000;
pub const MIN_MAX_RESULTS: usize = 1;
pub const MAX_MAX_RESULTS: usize = 100;

pub const ENV_LISTEN: &str = "METAHARBOR_LISTEN";
pub const ENV_TIMEOUT_MS: &str = "METAHARBOR_TIMEOUT_MS";
pub const ENV_MAX_RESULTS: &str = "METAHARBOR_MAX_RESULTS";
pub const ENV_USER_AGENT: &str = "METAHARBOR_USER_AGENT";
pub const ENV_ENGINES: &str = "METAHARBOR_ENGINES";
pub const ENV_PROXY: &str = "METAHARBOR_PROXY";

fn default_engines() -> Vec<String> {
    BUILTIN_ENGINES
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

/// Runtime configuration.
///
/// Missing TOML fields fall back to [`Config::default`]. Environment variables
/// (`METAHARBOR_*`) override values from the TOML file and defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Socket address to bind, for example `127.0.0.1:8080`.
    pub listen: String,
    /// Per-engine timeout in milliseconds.
    pub timeout_ms: u64,
    /// Maximum number of results returned to a client and requested per engine.
    pub max_results: usize,
    /// User-Agent sent to upstream engines.
    pub user_agent: String,
    /// Enabled engines; order only affects which duplicate names win (first one).
    pub engines: Vec<String>,
    /// Optional HTTP(S) proxy URL for upstream requests.
    pub proxy: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN.to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_results: DEFAULT_MAX_RESULTS,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            engines: default_engines(),
            proxy: None,
        }
    }
}

impl Config {
    /// Loads configuration from an optional TOML file and applies environment
    /// overrides.
    ///
    /// With `path = None`, defaults are used as the base. When a path is
    /// supplied, missing or malformed files are hard errors.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut config = match path {
            Some(path) => {
                let raw = fs::read_to_string(path)
                    .with_context(|| format!("failed to read config file {}", path.display()))?;
                toml::from_str(&raw)
                    .with_context(|| format!("failed to parse config file {}", path.display()))?
            }
            None => Self::default(),
        };
        config.apply_env_overrides(|key| std::env::var(key).ok())?;
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    /// Parses configuration from a TOML string, applying defaults,
    /// normalization and validation. Environment variables are not consulted.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(raw).context("failed to parse TOML config")?;
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    /// Applies `METAHARBOR_*` overrides through the supplied lookup function.
    ///
    /// The lookup abstraction keeps tests independent from the process
    /// environment.
    pub fn apply_env_overrides<F>(&mut self, lookup: F) -> Result<()>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(value) = lookup(ENV_LISTEN) {
            self.listen = value.trim().to_string();
        }
        if let Some(value) = lookup(ENV_TIMEOUT_MS) {
            let value = value.trim();
            self.timeout_ms = value.parse::<u64>().with_context(|| {
                format!("{ENV_TIMEOUT_MS} must be an unsigned integer, got '{value}'")
            })?;
        }
        if let Some(value) = lookup(ENV_MAX_RESULTS) {
            let value = value.trim();
            self.max_results = value.parse::<usize>().with_context(|| {
                format!("{ENV_MAX_RESULTS} must be an unsigned integer, got '{value}'")
            })?;
        }
        if let Some(value) = lookup(ENV_USER_AGENT) {
            self.user_agent = value.trim().to_string();
        }
        if let Some(value) = lookup(ENV_ENGINES) {
            self.engines = value
                .split(',')
                .map(|name| name.trim().to_ascii_lowercase())
                .filter(|name| !name.is_empty())
                .collect();
        }
        if let Some(value) = lookup(ENV_PROXY) {
            let value = value.trim();
            self.proxy = if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
        }
        Ok(())
    }

    /// Trims values, lowercases engine names and drops blank engine entries.
    pub fn normalize(&mut self) {
        self.listen = self.listen.trim().to_string();
        self.user_agent = self.user_agent.trim().to_string();
        self.engines = self
            .engines
            .iter()
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        self.proxy = self
            .proxy
            .take()
            .map(|proxy| proxy.trim().to_string())
            .filter(|proxy| !proxy.is_empty());
    }

    /// Checks all invariants and returns a descriptive error on the first
    /// problem.
    pub fn validate(&self) -> Result<()> {
        self.socket_addr()?;

        if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&self.timeout_ms) {
            bail!(
                "timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}, got {}",
                self.timeout_ms
            );
        }
        if !(MIN_MAX_RESULTS..=MAX_MAX_RESULTS).contains(&self.max_results) {
            bail!(
                "max_results must be between {MIN_MAX_RESULTS} and {MAX_MAX_RESULTS}, got {}",
                self.max_results
            );
        }
        if self.user_agent.is_empty() {
            bail!("user_agent must not be empty");
        }
        if self.engines.is_empty() {
            bail!(
                "engines must contain at least one engine; available engines: {}",
                BUILTIN_ENGINES.join(", ")
            );
        }
        if let Some(unknown) = self
            .engines
            .iter()
            .find(|name| !BUILTIN_ENGINES.contains(&name.as_str()))
        {
            bail!(
                "unknown engine '{unknown}'; available engines: {}",
                BUILTIN_ENGINES.join(", ")
            );
        }
        if let Some(proxy) = &self.proxy {
            let parsed =
                Url::parse(proxy).with_context(|| format!("invalid proxy URL '{proxy}'"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                bail!(
                    "proxy URL must use http:// or https://, got '{}'",
                    parsed.scheme()
                );
            }
            if parsed.host_str().is_none() {
                bail!("proxy URL '{proxy}' has no host");
            }
        }
        Ok(())
    }

    /// Parses `listen` into a socket address.
    pub fn socket_addr(&self) -> Result<SocketAddr> {
        self.listen.parse::<SocketAddr>().with_context(|| {
            format!(
                "invalid listen address '{}'; expected IP:PORT, for example 127.0.0.1:8080",
                self.listen
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_json_api_engines_in_config() {
        let config =
            Config::from_toml_str("engines = [\"reddit\", \"github\", \"npm\"]\n").unwrap();
        assert_eq!(config.engines, ["reddit", "github", "npm"]);
    }

    #[test]
    fn accepts_arxiv_and_lobsters_in_config() {
        let config = Config::from_toml_str("engines = [\"arxiv\", \"lobsters\"]\n").unwrap();
        assert_eq!(config.engines, ["arxiv", "lobsters"]);
    }

    #[test]
    fn defaults_match_documented_values() {
        let config = Config::default();
        assert_eq!(config.listen, "127.0.0.1:8080");
        assert_eq!(config.timeout_ms, 5_000);
        assert_eq!(config.max_results, 20);
        assert_eq!(config.engines, BUILTIN_ENGINES);
        assert_eq!(config.proxy, None);
        assert!(config.user_agent.starts_with("MetaHarbor/1.0.0"));
        config.validate().unwrap();
    }

    #[test]
    fn parses_full_toml_and_normalizes() {
        let config = Config::from_toml_str(
            r#"
            listen = "0.0.0.0:9000"
            timeout_ms = 2500
            max_results = 5
            user_agent = "  TestAgent/1.0  "
            engines = [" Wikipedia ", "HACKERNEWS"]
            proxy = " http://127.0.0.1:3128 "
            "#,
        )
        .unwrap();
        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.timeout_ms, 2500);
        assert_eq!(config.max_results, 5);
        assert_eq!(config.user_agent, "TestAgent/1.0");
        assert_eq!(config.engines, ["wikipedia", "hackernews"]);
        assert_eq!(config.proxy.as_deref(), Some("http://127.0.0.1:3128"));
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let config = Config::from_toml_str("max_results = 7").unwrap();
        assert_eq!(config.max_results, 7);
        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(config.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(config.engines, BUILTIN_ENGINES);
    }

    #[test]
    fn unknown_toml_field_is_rejected() {
        let error = Config::from_toml_str("timeout_ms = 1000\ntimeout = 10\n").unwrap_err();
        assert!(format!("{error:#}").contains("timeout"));
    }

    #[test]
    fn invalid_values_are_rejected() {
        let cases = [
            ("listen = \"not-an-address\"", "listen"),
            ("timeout_ms = 0", "timeout_ms"),
            ("max_results = 0", "max_results"),
            ("max_results = 1000", "max_results"),
            ("user_agent = \"  \"", "user_agent"),
            ("engines = []", "engines"),
            ("engines = [\"wikipedia\", \"altavista\"]", "unknown engine"),
            ("proxy = \"socks5://127.0.0.1:1080\"", "proxy URL"),
            ("proxy = \"not a url\"", "proxy URL"),
        ];
        for (toml, expected) in cases {
            let error = Config::from_toml_str(toml).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains(expected),
                "expected '{expected}' in error for {toml:?}, got: {message}"
            );
        }
    }

    #[test]
    fn env_overrides_toml_values() {
        let mut config =
            Config::from_toml_str("listen = \"127.0.0.1:8080\"\nengines = [\"wikipedia\"]\n")
                .unwrap();
        let env = |key: &str| -> Option<String> {
            match key {
                ENV_LISTEN => Some("0.0.0.0:9090".into()),
                ENV_TIMEOUT_MS => Some("1234".into()),
                ENV_MAX_RESULTS => Some("9".into()),
                ENV_USER_AGENT => Some("EnvAgent/2.0".into()),
                ENV_ENGINES => Some("mojeek, HackerNews,, stackoverflow".into()),
                ENV_PROXY => Some("http://proxy.internal:8080".into()),
                _ => None,
            }
        };
        config.apply_env_overrides(env).unwrap();
        config.normalize();
        config.validate().unwrap();

        assert_eq!(config.listen, "0.0.0.0:9090");
        assert_eq!(config.timeout_ms, 1234);
        assert_eq!(config.max_results, 9);
        assert_eq!(config.user_agent, "EnvAgent/2.0");
        assert_eq!(config.engines, ["mojeek", "hackernews", "stackoverflow"]);
        assert_eq!(config.proxy.as_deref(), Some("http://proxy.internal:8080"));
    }

    #[test]
    fn empty_proxy_env_clears_proxy() {
        let mut config = Config {
            proxy: Some("http://127.0.0.1:3128".into()),
            ..Config::default()
        };
        config
            .apply_env_overrides(|key| (key == ENV_PROXY).then(|| "  ".to_string()))
            .unwrap();
        config.normalize();
        assert_eq!(config.proxy, None);
    }

    #[test]
    fn invalid_env_numbers_are_reported() {
        let mut config = Config::default();
        let error = config
            .apply_env_overrides(|key| (key == ENV_TIMEOUT_MS).then(|| "fast".to_string()))
            .unwrap_err();
        assert!(format!("{error:#}").contains(ENV_TIMEOUT_MS));

        let mut config = Config::default();
        let error = config
            .apply_env_overrides(|key| (key == ENV_MAX_RESULTS).then(|| "-1".to_string()))
            .unwrap_err();
        assert!(format!("{error:#}").contains(ENV_MAX_RESULTS));
    }

    #[test]
    fn empty_engine_list_from_env_fails_validation() {
        let mut config = Config::default();
        config
            .apply_env_overrides(|key| (key == ENV_ENGINES).then(String::new))
            .unwrap();
        config.normalize();
        let error = config.validate().unwrap_err();
        assert!(format!("{error:#}").contains("engines"));
    }

    #[test]
    fn socket_addr_reports_bad_listen() {
        let config = Config {
            listen: "localhost:8080".into(),
            ..Config::default()
        };
        assert!(config.socket_addr().is_err());
    }
}
