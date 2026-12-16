//! Service configuration: `config.json`, the `/sandbox` overlay, `a__b` env
//! overrides and `[SECRET]:` files, through hs-utils' layered loader.
//!
//! One Simmer per MCP server (`simmer.url`); the transport under
//! `server.transport` (`http`, the default, or `stdio`: M-007); the OIDC
//! resource-server settings under `oidc` (HTTP only); the two access lists, and
//! the stdio caller, under `access`.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use hs_utils::mcp_resource_server::McpAuthConfig;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::access::{Caller, Grant, SCOPE_READ, SCOPE_WRITE};

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub otel: hs_utils::otel::OtelConfig,
    pub simmer: SimmerConfig,
    /// Required for the HTTP transport; unused over stdio.
    #[serde(default)]
    pub oidc: OidcConfig,
    #[serde(default)]
    pub access: AccessConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    #[serde(
        default = "default_port",
        deserialize_with = "hs_utils::config::deser_u16_or_str"
    )]
    pub port: u16,
    #[serde(default = "default_host")]
    pub host: String,
    /// Extra `Host` values to accept besides the audience's host and localhost
    /// (rmcp's DNS-rebinding check).
    #[serde(default, deserialize_with = "csv_or_list")]
    pub allowed_hosts: Vec<String>,
    /// How MCP clients reach this server (M-007).
    #[serde(default)]
    pub transport: Transport,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            host: default_host(),
            allowed_hosts: Vec::new(),
            transport: Transport::default(),
        }
    }
}

/// `http`: streamable HTTP behind OIDC, for many people. `stdio`: one MCP
/// client that started this process, on stdin/stdout, with no OIDC; who it
/// is and what it may do are `access.stdioActor` and `access.stdioGrant`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Http,
    Stdio,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimmerConfig {
    /// Simmer's admin port, e.g. `http://simmer:8080`. Exactly one.
    pub url: String,
    /// A named Simmer admin token (`admin.tokens[].name`, e.g. `mcp`). Supply it
    /// as `[SECRET]:/path` or through `simmer__token`, never inline.
    pub token: String,
    #[serde(
        default = "default_request_timeout",
        deserialize_with = "hs_utils::config::deser_u32_or_str"
    )]
    pub request_timeout_seconds: u32,
    /// How long a restarting tool waits for Simmer to report the new generation.
    #[serde(
        default = "default_restart_timeout",
        deserialize_with = "hs_utils::config::deser_u32_or_str"
    )]
    pub restart_timeout_seconds: u32,
}

impl SimmerConfig {
    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.request_timeout_seconds))
    }

    pub fn restart_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.restart_timeout_seconds))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OidcConfig {
    /// The authorization server's issuer URL (Hydra's `urls.self.issuer`).
    #[serde(default)]
    pub issuer: String,
    /// This MCP server's canonical URL, which is also the access token's
    /// required `aud` and the protected-resource id (RFC 8707/9728).
    #[serde(default)]
    pub audience: String,
    /// JWKS endpoint, when it should not be discovered from the issuer (inside
    /// a compose network the issuer's public name may not resolve).
    #[serde(default)]
    pub jwks_uri: String,
    /// Kratos admin API, for the email when the token carries none.
    #[serde(default)]
    pub kratos_admin_url: String,
    #[serde(default)]
    pub claims_namespace: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessConfig {
    #[serde(default, deserialize_with = "csv_or_list")]
    pub read_write_emails: Vec<String>,
    #[serde(default, deserialize_with = "csv_or_list")]
    pub read_only_emails: Vec<String>,
    /// Over stdio: `read` (the default) or `write`. Read hides the write tools.
    #[serde(default = "default_stdio_grant")]
    pub stdio_grant: String,
    /// Over stdio: the name written into Simmer's audit comment (`by:<actor>`)
    /// in place of a signed-in person's email.
    #[serde(default = "default_stdio_actor")]
    pub stdio_actor: String,
}

impl AppConfig {
    /// The one caller of a stdio server, from `access.stdioGrant` and
    /// `access.stdioActor`. Over stdio the person who can start the process
    /// is the person this names, so the grant is all there is (M-007).
    pub fn stdio_caller(&self) -> Result<Caller> {
        let grant = match self.access.stdio_grant.trim().to_ascii_lowercase().as_str() {
            "" | "read" => Grant::Read,
            "write" => Grant::Write,
            other => bail!("access.stdioGrant is {other:?}: expected read or write"),
        };
        let actor = self.access.stdio_actor.trim();
        if actor.is_empty() {
            bail!("access.stdioActor is empty");
        }
        Ok(Caller {
            email: actor.to_string(),
            listed: grant,
            token: grant,
        })
    }

    /// The hs-utils resource-server settings, with the audience checked.
    pub fn mcp_auth(&self) -> Result<McpAuthConfig> {
        if self.oidc.issuer.trim().is_empty() {
            bail!("oidc.issuer is not set: simmer-mcp never runs unauthenticated");
        }
        let audience = canonical_resource_url(&self.oidc.audience).context("oidc.audience")?;
        let cfg: McpAuthConfig = serde_json::from_value(json!({
            "resourceServerUrl": audience,
            "expectedAudience": audience,
            "supportedScopes": ["openid", "email", SCOPE_READ, SCOPE_WRITE],
            "enableDcr": false,
            "jwksUri": nonempty(&self.oidc.jwks_uri),
            "claimsNamespace": self.oidc.claims_namespace,
        }))
        .context("build the resource-server settings")?;
        Ok(cfg.with_runtime(
            Some(self.oidc.issuer.trim().to_string()),
            nonempty(&self.oidc.kratos_admin_url),
            None,
            None,
            None,
        ))
    }

    /// `Host` values rmcp accepts: the audience's host, localhost, and any extra.
    pub fn allowed_hosts(&self) -> Vec<String> {
        let mut hosts = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ];
        if let Some(h) = host_of(&self.oidc.audience) {
            hosts.push(h);
        }
        hosts.extend(self.server.allowed_hosts.iter().cloned());
        hosts
    }
}

/// The audience must be this server's canonical URL exactly as clients will
/// name it: `http(s)://`, lowercase scheme and host, no query, no fragment, no
/// trailing slash. Anything else is a startup error rather than a token that
/// never matches.
pub fn canonical_resource_url(raw: &str) -> Result<String> {
    let url = raw.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        bail!("{url:?} is not an absolute URL")
    };
    if scheme != "http" && scheme != "https" {
        bail!("{url:?} must be http or https, in lowercase");
    }
    if url.contains('#') || url.contains('?') {
        bail!("{url:?} must have no query and no fragment");
    }
    if url.ends_with('/') {
        bail!("{url:?} must not end with '/'");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        bail!("{url:?} has no host");
    }
    if authority != authority.to_ascii_lowercase() {
        bail!("{url:?}: the host must be lowercase");
    }
    Ok(url.to_string())
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    (!host.is_empty()).then(|| host.to_string())
}

fn nonempty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// A list given as a JSON array or as one comma-separated string (the form an
/// `a__b` environment override produces).
fn csv_or_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let v = Value::deserialize(d)?;
    let items: Vec<String> = match v {
        Value::Null => Vec::new(),
        Value::String(s) => s.split(',').map(str::to_string).collect(),
        Value::Array(a) => a
            .into_iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        other => {
            return Err(serde::de::Error::custom(format!(
                "expected a list or a comma-separated string, got {other}"
            )));
        }
    };
    Ok(items
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

fn default_port() -> u16 {
    3000
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_log_level() -> String {
    "info".to_string()
}

/// By hand, so an absent `access` block gets the same stdio defaults as an
/// empty one (a derived `Default` would leave `stdioActor` empty).
impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            read_write_emails: Vec::new(),
            read_only_emails: Vec::new(),
            stdio_grant: default_stdio_grant(),
            stdio_actor: default_stdio_actor(),
        }
    }
}

fn default_stdio_grant() -> String {
    "read".to_string()
}

fn default_stdio_actor() -> String {
    "stdio".to_string()
}

fn default_request_timeout() -> u32 {
    30
}

fn default_restart_timeout() -> u32 {
    120
}

/// `/app/config.json` (or `./config.json`), the `/sandbox` overlay, env overrides,
/// then `[SECRET]:` resolution — hs-utils' order.
pub fn load() -> Result<AppConfig> {
    let root = hs_utils::config::load_layered_value()?;
    let cfg: AppConfig = serde_json::from_value(root).context("deserialise the configuration")?;
    if cfg.simmer.token.trim().is_empty() {
        bail!("simmer.token is not set");
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_urls() {
        assert!(canonical_resource_url("https://mcp.lvh.me:18080/mcp").is_ok());
        assert!(canonical_resource_url("https://simmer-mcp.example.com/mcp").is_ok());
        for bad in [
            "mcp.example.com/mcp",
            "HTTPS://x.example/mcp",
            "https://X.example/mcp",
            "https://x.example/mcp/",
            "https://x.example/mcp#f",
            "https://x.example/mcp?a=b",
            "ftp://x.example/mcp",
            "https:///mcp",
        ] {
            assert!(canonical_resource_url(bad).is_err(), "{bad} accepted");
        }
    }

    #[test]
    fn lists_from_csv_or_array() {
        let a: AccessConfig = serde_json::from_value(json!({
            "readWriteEmails": " a@x.test, b@x.test ,",
            "readOnlyEmails": ["c@x.test", ""]
        }))
        .unwrap();
        assert_eq!(a.read_write_emails, vec!["a@x.test", "b@x.test"]);
        assert_eq!(a.read_only_emails, vec!["c@x.test"]);
    }

    fn with(v: Value) -> AppConfig {
        let mut base = json!({
            "simmer": { "url": "http://127.0.0.1:8080", "token": "t" }
        });
        if let (Value::Object(b), Value::Object(extra)) = (&mut base, v) {
            b.extend(extra);
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn transport_defaults_to_http_and_needs_no_oidc_block_to_parse() {
        let c = with(json!({}));
        assert_eq!(c.server.transport, Transport::Http);
        assert!(
            c.mcp_auth().is_err(),
            "HTTP still refuses to run without an issuer"
        );
        let s = with(json!({ "server": { "transport": "stdio" } }));
        assert_eq!(s.server.transport, Transport::Stdio);
    }

    #[test]
    fn the_stdio_caller_is_read_only_unless_configured_otherwise() {
        let c = with(json!({ "server": { "transport": "stdio" } }))
            .stdio_caller()
            .unwrap();
        assert_eq!(c.email, "stdio");
        assert!(!c.may_write());
        let w = with(json!({ "access": { "stdioGrant": " Write ", "stdioActor": "ops" } }))
            .stdio_caller()
            .unwrap();
        assert_eq!(w.email, "ops");
        assert!(w.may_write());
        assert!(
            with(json!({ "access": { "stdioGrant": "admin" } }))
                .stdio_caller()
                .is_err()
        );
        assert!(
            with(json!({ "access": { "stdioActor": " " } }))
                .stdio_caller()
                .is_err()
        );
    }

    #[test]
    fn host_of_strips_port() {
        assert_eq!(
            host_of("https://mcp.lvh.me:18080/mcp").as_deref(),
            Some("mcp.lvh.me")
        );
        assert_eq!(
            host_of("https://x.example/mcp").as_deref(),
            Some("x.example")
        );
    }
}
