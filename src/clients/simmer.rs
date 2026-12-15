//! Simmer's admin API (SPEC §9, §9.7) over HTTP, with the one named bearer
//! token this server holds. Every call is a traced client span.
//!
//! The acting person goes with every call as `X-Simmer-Comment: by:<email>`, so
//! Simmer's audit line names them and not only the shared token.

use std::time::{Duration, Instant};

use hs_utils::http_client::{SendTraced as _, TraceOptions};
use reqwest::{Client, Method, header};
use serde_json::{Value, json};

use crate::error::Error;

/// A request body.
pub enum Body {
    None,
    Json(Value),
    Yaml(String),
}

/// The If-Match, comment and reload choice a configuration write carries.
pub struct Write<'a> {
    pub if_match: Option<&'a str>,
    pub comment: String,
    pub reload: bool,
}

pub struct SimmerClient {
    base: String,
    token: String,
    http: Client,
    restart_timeout: Duration,
}

impl SimmerClient {
    /// `url`: Simmer's admin port. `token`: a named admin bearer token.
    /// `restart_timeout`: how long [`Self::wait_for_generation`] waits.
    pub fn new(
        url: &str,
        token: &str,
        request_timeout: Duration,
        restart_timeout: Duration,
    ) -> Result<Self, Error> {
        let http = Client::builder()
            .timeout(request_timeout)
            .build()
            .map_err(|e| Error::Invalid(format!("HTTP client: {e}")))?;
        Ok(Self {
            base: url.trim_end_matches('/').to_string(),
            token: token.trim().to_string(),
            http,
            restart_timeout,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Body,
        comment: Option<&str>,
        if_match: Option<&str>,
        level: tracing::Level,
    ) -> Result<Value, Error> {
        let mut req = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .bearer_auth(&self.token)
            .header(header::ACCEPT, "application/json")
            .query(query);
        if let Some(c) = comment {
            req = req.header("X-Simmer-Comment", header_safe(c));
        }
        if let Some(m) = if_match {
            req = req.header(header::IF_MATCH, format!("\"{}\"", m.trim_matches('"')));
        }
        req = match body {
            Body::None => req,
            Body::Json(v) => req.json(&v),
            Body::Yaml(y) => req.header(header::CONTENT_TYPE, "application/yaml").body(y),
        };
        let resp = req
            .send_traced_with(TraceOptions::new().level(level))
            .await
            .map_err(|e| Error::Unreachable(e.to_string()))?;
        let status = resp.status();
        let etag = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string());
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Unreachable(e.to_string()))?;
        let mut value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        if let (Some(tag), Value::Object(map)) = (etag, &mut value) {
            map.entry("etag").or_insert(Value::String(tag));
        }
        if status.is_success() {
            Ok(value)
        } else {
            Err(Error::Status {
                status: status.as_u16(),
                body: value,
            })
        }
    }

    /// A §9.2 read.
    pub async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, Error> {
        self.send(Method::GET, path, query, Body::None, None, None, INFO)
            .await
    }

    /// A §9.3 mutation or §9.4 dry run.
    pub async fn post(&self, path: &str, body: Body, comment: &str) -> Result<Value, Error> {
        self.send(Method::POST, path, &[], body, Some(comment), None, INFO)
            .await
    }

    /// `GET /config?format=json`: the file, its hash, the running hash, the
    /// generation and the last reload's outcome.
    pub async fn config_status(&self) -> Result<Value, Error> {
        self.config_status_at(INFO).await
    }

    async fn config_status_at(&self, level: tracing::Level) -> Result<Value, Error> {
        let q = [("format", "json".to_string())];
        self.send(Method::GET, "/config", &q, Body::None, None, None, level)
            .await
    }

    pub async fn validate(&self, body: Body) -> Result<Value, Error> {
        self.send(
            Method::POST,
            "/config/validate",
            &[],
            body,
            None,
            None,
            INFO,
        )
        .await
    }

    pub async fn put_config(&self, yaml: String, w: &Write<'_>) -> Result<Value, Error> {
        let q = reload_query(w.reload);
        self.send(
            Method::PUT,
            "/config",
            &q,
            Body::Yaml(yaml),
            Some(&w.comment),
            w.if_match,
            INFO,
        )
        .await
    }

    pub async fn patch_config(&self, ops: Value, w: &Write<'_>) -> Result<Value, Error> {
        let q = reload_query(w.reload);
        let body = Body::Json(json!({ "ops": ops }));
        self.send(
            Method::PATCH,
            "/config",
            &q,
            body,
            Some(&w.comment),
            w.if_match,
            INFO,
        )
        .await
    }

    pub async fn restore_previous(&self, w: &Write<'_>) -> Result<Value, Error> {
        let q = reload_query(w.reload);
        let path = "/config/restore-previous";
        self.send(
            Method::POST,
            path,
            &q,
            Body::None,
            Some(&w.comment),
            w.if_match,
            INFO,
        )
        .await
    }

    pub async fn reload(&self, comment: &str) -> Result<Value, Error> {
        self.send(
            Method::POST,
            "/reload",
            &[],
            Body::None,
            Some(comment),
            None,
            INFO,
        )
        .await
    }

    /// After a `202 restart initiated`: every Simmer port is closed while it
    /// drains and starts again, so poll `GET /config?format=json` until it reports
    /// `target` (or a later generation) running. Connection failures and 5xx
    /// mean "still restarting". The polls are DEBUG spans: refusals are expected.
    pub async fn wait_for_generation(&self, target: u64) -> Result<Value, Error> {
        let deadline = Instant::now() + self.restart_timeout;
        let mut delay = Duration::from_millis(250);
        loop {
            match self.config_status_at(tracing::Level::DEBUG).await {
                Ok(v) => {
                    let running = v.get("state").and_then(Value::as_str) == Some("running");
                    let generation = v.get("generation").and_then(Value::as_u64).unwrap_or(0);
                    if running && generation >= target {
                        return Ok(v);
                    }
                }
                Err(Error::Unreachable(_)) => {}
                Err(Error::Status { status, .. }) if status >= 500 => {}
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline {
                return Err(Error::RestartTimeout(self.restart_timeout.as_secs()));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }
}

const INFO: tracing::Level = tracing::Level::INFO;

fn reload_query(reload: bool) -> Vec<(&'static str, String)> {
    if reload {
        Vec::new()
    } else {
        vec![("reload", "false".to_string())]
    }
}

/// A header value cannot hold a line break or most control characters.
fn header_safe(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| c.is_ascii())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_are_made_header_safe() {
        assert_eq!(
            header_safe("by:a@b.test; line\nbreak é"),
            "by:a@b.test; line break "
        );
    }
}
