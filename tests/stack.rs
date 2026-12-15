//! End to end against the compose stack. Ignored by default; needs
//! `docker compose up -d --build` first, and runs serially because every test
//! changes the one Simmer:
//!
//!   cargo test --test stack -- --ignored --test-threads=1
//!
//! Tokens are real: the authorization-code flow through Hydra, a Kratos
//! email-and-password login and hs-login-controller's consent, as a browser
//! would do it. Mail is real: SMTP into Simmer, counted in the two Mailpits.
//! Reloads are checked in Jaeger, where Simmer exports them as spans (D-121).

// This file plays the browser, the MCP client and the mail sender: outside the
// server, so the traced-send rule in clippy.toml (for the server's calls) does
// not apply.
#![allow(clippy::disallowed_methods)]

use std::io::{BufRead, BufReader, Write as _};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};

const AUTH: &str = "https://auth.lvh.me:18080";
const MCP: &str = "https://mcp.lvh.me:18080/mcp";
const WARMING: &str = "http://127.0.0.1:18025";
const OVERFLOW: &str = "http://127.0.0.1:18026";
const JAEGER: &str = "http://127.0.0.1:26686";
const AUTH_MAIL: &str = "http://127.0.0.1:18027";
const SMTP: &str = "127.0.0.1:12525";
const CLIENT_ID: &str = "simmer-mcp-e2e";
const CLIENT_SECRET: &str = "e2e-client-secret";
const REDIRECT: &str = "http://127.0.0.1:9/callback";
const ALL_SCOPES: &str = "openid email profile mcp:read mcp:write";

fn password() -> String {
    std::env::var("DEV_USER_PASSWORD").unwrap_or_else(|_| "simmer-dev-password".into())
}

// ─── OAuth: the browser's part, by hand ──────────────────────────────────

/// Caddy's local CA: the two public names are HTTPS (see dev/caddy/Caddyfile).
fn caddy_ca() -> reqwest::Certificate {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/dev/caddy-data/root.crt");
    let pem = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e} (is the stack up?)"));
    reqwest::Certificate::from_pem(&pem).unwrap()
}

/// A plain client that trusts Caddy's CA.
fn http() -> Client {
    Client::builder()
        .add_root_certificate(caddy_ca())
        .build()
        .unwrap()
}

fn browser() -> Client {
    Client::builder()
        .add_root_certificate(caddy_ca())
        .cookie_store(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn location(resp: &reqwest::Response) -> String {
    resp.headers()
        .get(header::LOCATION)
        .unwrap_or_else(|| panic!("no Location on a {}", resp.status()))
        .to_str()
        .unwrap()
        .to_string()
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap();
                out.push(h);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// Follow redirects until one lands somewhere `stop` accepts.
async fn follow_until(b: &Client, mut url: String, stop: impl Fn(&str) -> bool) -> String {
    for _ in 0..10 {
        if stop(&url) {
            return url;
        }
        let r = b.get(&url).send().await.unwrap();
        assert!(
            r.status().is_redirection(),
            "{url} answered {}: {}",
            r.status(),
            r.text().await.unwrap_or_default()
        );
        let next = location(&r);
        url = if next.starts_with('/') {
            format!("{AUTH}{next}")
        } else {
            next
        };
    }
    panic!("too many redirects, last {url}");
}

/// An access token for `email`, with `scope`, as a browser would get one.
async fn token(email: &str, scope: &str) -> String {
    let b = browser();
    let auth = b
        .get(format!("{AUTH}/oauth2/auth"))
        .query(&[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT),
            ("scope", scope),
            ("state", "e2e-state-0123456789"),
            // RFC 8707, as Claude Code sends it; Caddy turns it into Hydra's `audience`.
            ("resource", MCP),
        ])
        .send()
        .await
        .unwrap();
    let login_url = follow_until(&b, location(&auth), |u| u.contains("login_challenge=")).await;
    let challenge = query_param(&login_url, "login_challenge").unwrap();

    // The login page asks the controller; no session yet, so it signs in.
    let first: Value = b
        .get(format!("{AUTH}/api/oauth/login"))
        .query(&[("challenge", &challenge)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["requireAuth"], true, "{first}");
    let return_to = first["returnTo"].as_str().unwrap();

    let flow: Value = b
        .get(format!("{AUTH}/api/auth/self-service/login/browser"))
        .query(&[("return_to", return_to)])
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let action = flow["ui"]["action"]
        .as_str()
        .unwrap_or_else(|| panic!("no flow: {flow}"));
    let csrf = flow["ui"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["attributes"]["name"] == "csrf_token")
        .map(|n| n["attributes"]["value"].as_str().unwrap().to_string())
        .unwrap();
    let login = b
        .post(action)
        .header(header::ACCEPT, "application/json")
        .json(&json!({ "method": "password", "identifier": email, "password": password(), "csrf_token": csrf }))
        .send()
        .await
        .unwrap();
    let status = login.status();
    let body: Value = login.json().await.unwrap_or(Value::Null);
    assert!(
        status == StatusCode::OK || body["error"]["id"] == "browser_location_change_required",
        "Kratos login for {email}: {status} {body}"
    );

    // Signed in: the controller accepts the challenge now.
    let second: Value = b
        .get(format!("{AUTH}/api/oauth/login"))
        .query(&[("challenge", &challenge)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let after_login = second["redirect_to"]
        .as_str()
        .unwrap_or_else(|| panic!("{second}"))
        .to_string();
    let consent_url = follow_until(&b, after_login, |u| {
        u.contains("consent_challenge=") || u.starts_with(REDIRECT)
    })
    .await;
    let callback = if consent_url.starts_with(REDIRECT) {
        consent_url
    } else {
        let cc = query_param(&consent_url, "consent_challenge").unwrap();
        let consent: Value = b
            .get(format!("{AUTH}/api/oauth/consent"))
            .query(&[("challenge", &cc)])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let next = consent["redirect_to"]
            .as_str()
            .unwrap_or_else(|| panic!("consent: {consent}"))
            .to_string();
        follow_until(&b, next, |u| u.starts_with(REDIRECT)).await
    };
    let code = query_param(&callback, "code").unwrap_or_else(|| panic!("no code in {callback}"));

    let tok: Value = b
        .post(format!("{AUTH}/oauth2/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    tok["access_token"]
        .as_str()
        .unwrap_or_else(|| panic!("token: {tok}"))
        .to_string()
}

// ─── MCP over HTTP ───────────────────────────────────────────────────────

struct Answer {
    status: StatusCode,
    www_authenticate: Option<String>,
    body: Value,
}

struct Mcp {
    http: Client,
    token: Option<String>,
    session: Option<String>,
    id: u64,
}

impl Mcp {
    fn new(token: Option<String>) -> Self {
        Self {
            http: Client::builder()
                .add_root_certificate(caddy_ca())
                .timeout(Duration::from_secs(180))
                .build()
                .unwrap(),
            token,
            session: None,
            id: 0,
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Answer {
        self.id += 1;
        let mut req = self
            .http
            .post(MCP)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params }));
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(s) = &self.session {
            req = req.header("mcp-session-id", s);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let www_authenticate = resp
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .map(|v| v.to_str().unwrap().to_string());
        if let Some(s) = resp.headers().get("mcp-session-id") {
            self.session = Some(s.to_str().unwrap().to_string());
        }
        let text = resp.text().await.unwrap();
        let body = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
            .find(|v| v.get("id").is_some())
            .or_else(|| serde_json::from_str(&text).ok())
            .unwrap_or(Value::String(text));
        Answer {
            status,
            www_authenticate,
            body,
        }
    }

    async fn initialize(&mut self) -> Answer {
        let a = self
            .rpc(
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "e2e", "version": "0" } }),
            )
            .await;
        if a.status.is_success() {
            let mut req = self
                .http
                .post(MCP)
                .header(header::ACCEPT, "application/json, text/event-stream")
                .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
            if let Some(s) = &self.session {
                req = req.header("mcp-session-id", s);
            }
            req.send().await.unwrap();
        }
        a
    }

    async fn tool_names(&mut self) -> Vec<String> {
        let a = self.rpc("tools/list", json!({})).await;
        a.body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list: {} {}", a.status, a.body))
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// A tool's answer, parsed; panics on a protocol error or an error result.
    async fn tool(&mut self, name: &str, args: Value) -> Value {
        let (ok, v) = self.try_tool(name, args).await;
        assert!(ok, "{name} failed: {v}");
        v
    }

    async fn try_tool(&mut self, name: &str, args: Value) -> (bool, Value) {
        let a = self
            .rpc("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        assert!(
            a.status.is_success(),
            "{name}: HTTP {} {}",
            a.status,
            a.body
        );
        let result = &a.body["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {}", a.body));
        let parsed = serde_json::from_str(text).unwrap_or(Value::String(text.to_string()));
        (result["isError"] != true, parsed)
    }
}

async fn signed_in(email: &str, scope: &str) -> Mcp {
    let mut m = Mcp::new(Some(token(email, scope).await));
    let a = m.initialize().await;
    assert!(
        a.status.is_success(),
        "initialize as {email}: {} {}",
        a.status,
        a.body
    );
    m
}

// ─── Mail ────────────────────────────────────────────────────────────────

fn smtp_line(r: &mut BufReader<TcpStream>) -> String {
    let mut all = String::new();
    loop {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        all.push_str(&l);
        if l.len() < 4 || l.as_bytes()[3] != b'-' {
            return all;
        }
    }
}

/// One message from `from` to `to`; returns Simmer's reply to the final dot.
fn send_mail(from: &str, to: &str, subject: &str) -> String {
    let s = TcpStream::connect(SMTP).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    let cmd = |w: &mut TcpStream, r: &mut BufReader<TcpStream>, c: &str| {
        w.write_all(c.as_bytes()).unwrap();
        smtp_line(r)
    };
    assert!(smtp_line(&mut r).starts_with("220"));
    assert!(cmd(&mut w, &mut r, "EHLO e2e.test\r\n").starts_with("250"));
    let m = cmd(&mut w, &mut r, &format!("MAIL FROM:<{from}>\r\n"));
    assert!(m.starts_with("250"), "MAIL: {m}");
    let rc = cmd(&mut w, &mut r, &format!("RCPT TO:<{to}>\r\n"));
    assert!(rc.starts_with("250"), "RCPT: {rc}");
    assert!(cmd(&mut w, &mut r, "DATA\r\n").starts_with("354"));
    let msg = format!(
        "From: App <{from}>\r\nTo: <{to}>\r\nSubject: {subject}\r\nMessage-ID: <{subject}@app.example>\r\n\r\nhello\r\n.\r\n"
    );
    let reply = cmd(&mut w, &mut r, &msg);
    let _ = cmd(&mut w, &mut r, "QUIT\r\n");
    reply
}

fn send_many(n: usize, tag: &str) {
    for i in 0..n {
        let reply = send_mail(
            "app@app.example",
            &format!("user{i}@example.net"),
            &format!("{tag}-{i}"),
        );
        assert!(reply.starts_with("250"), "message {i}: {reply}");
    }
}

async fn mailpit_total(base: &str) -> u64 {
    let v: Value = http()
        .get(format!("{base}/api/v1/messages?limit=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["total"].as_u64().unwrap()
}

async fn clear_mailpits() {
    let c = Client::new();
    for base in [WARMING, OVERFLOW] {
        c.delete(format!("{base}/api/v1/messages"))
            .send()
            .await
            .unwrap();
    }
}

/// (warming, overflow), once both have settled.
async fn counts() -> (u64, u64) {
    let mut last = (u64::MAX, u64::MAX);
    for _ in 0..20 {
        let now = (mailpit_total(WARMING).await, mailpit_total(OVERFLOW).await);
        if now == last {
            return now;
        }
        last = now;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    last
}

// ─── State the tests start from ──────────────────────────────────────────

/// Warming resumed, today's counters cleared, `allowance` as today's cap (or
/// the schedule's), and both Mailpits empty.
async fn baseline(m: &mut Mcp, allowance: Option<i64>) {
    m.tool(
        "simmer_resume_route",
        json!({ "ramp": "main", "route": "warming" }),
    )
    .await;
    m.tool(
        "simmer_reset_quota",
        json!({ "ramp": "main", "route": "warming", "domainGroup": "catchall", "confirm": "reset", "comment": "e2e baseline" }),
    )
    .await;
    m.tool(
        "simmer_set_allowance",
        json!({ "ramp": "main", "route": "warming", "domainGroup": "catchall", "allowance": allowance }),
    )
    .await;
    clear_mailpits().await;
}

async fn file_sha(m: &mut Mcp) -> String {
    let c = m.tool("simmer_get_config", json!({})).await;
    c["fileSha256"].as_str().unwrap().to_string()
}

// ─── Access ──────────────────────────────────────────────────────────────

#[tokio::test]
#[ignore]
async fn no_token_is_401_pointing_at_the_resource_metadata() {
    let mut m = Mcp::new(None);
    let a = m.initialize().await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let h = a.www_authenticate.unwrap();
    assert!(
        h.contains(
            "resource_metadata=\"https://mcp.lvh.me:18080/.well-known/oauth-protected-resource/mcp\""
        ),
        "{h}"
    );

    let prm: Value = http()
        .get("https://mcp.lvh.me:18080/.well-known/oauth-protected-resource/mcp")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prm["resource"], MCP, "{prm}");
    let scopes = prm["scopes_supported"].to_string();
    assert!(
        scopes.contains("mcp:read") && scopes.contains("mcp:write"),
        "{prm}"
    );
}

#[tokio::test]
#[ignore]
async fn someone_on_neither_list_is_refused_everything() {
    let mut m = Mcp::new(Some(token("outsider@simmer.test", ALL_SCOPES).await));
    let a = m.initialize().await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{}", a.body);
    assert_eq!(a.body["error"], "not_listed");
    let a = m.rpc("tools/list", json!({})).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
#[ignore]
async fn a_read_only_user_never_sees_or_calls_a_write_tool() {
    let mut m = signed_in("ro@simmer.test", ALL_SCOPES).await;
    let who = m.tool("simmer_whoami", json!({})).await;
    assert_eq!(who["grant"], "read", "{who}");
    let names = m.tool_names().await;
    assert!(names.contains(&"simmer_get_config".to_string()));
    assert!(
        !names
            .iter()
            .any(|n| n == "simmer_pause_route" || n == "simmer_patch_config"),
        "{names:?}"
    );

    let a = m.rpc("tools/call", json!({ "name": "simmer_pause_route", "arguments": { "ramp": "main", "route": "warming" } })).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(a.body["error"], "read_only");
    assert!(
        a.www_authenticate.is_none(),
        "a read-only user gets no step-up hint"
    );
}

#[tokio::test]
#[ignore]
async fn a_read_write_user_with_a_read_token_is_told_to_step_up() {
    let mut m = signed_in("rw@simmer.test", "openid email profile mcp:read").await;
    let names = m.tool_names().await;
    assert!(!names.iter().any(|n| n == "simmer_reload"), "{names:?}");
    let a = m
        .rpc(
            "tools/call",
            json!({ "name": "simmer_reload", "arguments": {} }),
        )
        .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(a.body["error"], "insufficient_scope");
    let h = a.www_authenticate.unwrap();
    assert!(
        h.contains("error=\"insufficient_scope\"") && h.contains("mcp:write"),
        "{h}"
    );
}

#[tokio::test]
#[ignore]
async fn a_read_write_user_with_a_write_token_sees_everything() {
    let mut m = signed_in("rw@simmer.test", ALL_SCOPES).await;
    let who = m.tool("simmer_whoami", json!({})).await;
    assert_eq!(who["grant"], "write", "{who}");
    let names = m.tool_names().await;
    for n in [
        "simmer_reload",
        "simmer_patch_config",
        "simmer_pause_route",
        "simmer_dry_run",
    ] {
        assert!(names.contains(&n.to_string()), "{n} missing from {names:?}");
    }
}

// ─── Changing behaviour at runtime, measured in the Mailpits ─────────────

#[tokio::test]
#[ignore]
async fn a_pause_sends_the_warming_routes_mail_to_overflow_and_a_resume_brings_it_back() {
    let mut m = signed_in("rw@simmer.test", ALL_SCOPES).await;
    baseline(&mut m, Some(100)).await;

    send_many(3, "before-pause");
    assert_eq!(counts().await, (3, 0));

    let paused = m
        .tool(
            "simmer_pause_route",
            json!({ "ramp": "main", "route": "warming", "comment": "e2e" }),
        )
        .await;
    assert_eq!(paused["action"], "pause", "{paused}");
    send_many(4, "paused");
    assert_eq!(counts().await, (3, 4));

    m.tool(
        "simmer_resume_route",
        json!({ "ramp": "main", "route": "warming" }),
    )
    .await;
    send_many(2, "resumed");
    assert_eq!(counts().await, (5, 4));
}

#[tokio::test]
#[ignore]
async fn todays_allowance_caps_the_warming_route_and_the_rest_overflows() {
    let mut m = signed_in("rw@simmer.test", ALL_SCOPES).await;
    baseline(&mut m, Some(2)).await;

    send_many(5, "capped");
    assert_eq!(counts().await, (2, 3));

    let dry = m
        .tool(
            "simmer_dry_run",
            json!({ "recipients": ["someone@example.net"], "envelopeFrom": "app@app.example" }),
        )
        .await;
    assert_eq!(dry["recipients"][0]["selected"], "overflow", "{dry}");
    assert_eq!(
        dry["recipients"][0]["evaluation"][0]["reason"], "quota",
        "{dry}"
    );

    m.tool(
        "simmer_set_allowance",
        json!({ "ramp": "main", "route": "warming", "domainGroup": "catchall", "allowance": null }),
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn a_config_patch_reroutes_after_the_reload_and_restore_previous_undoes_it() {
    let mut m = signed_in("rw@simmer.test", ALL_SCOPES).await;
    baseline(&mut m, Some(100)).await;
    let before = m.tool("simmer_get_config", json!({})).await;
    let gen_before = before["generation"].as_u64().unwrap();
    let sha = before["fileSha256"].as_str().unwrap().to_string();

    // Validate first, as the instructions say.
    let ops =
        json!([{ "op": "set", "path": "/ramps/main/senders/0/chain", "value": ["overflow"] }]);
    let v = m
        .tool("simmer_validate_config", json!({ "ops": ops }))
        .await;
    assert!(v.to_string().contains("overflow"), "{v}");

    let applied = m
        .tool(
            "simmer_patch_config",
            json!({ "ops": ops, "expectedSha256": sha, "comment": "e2e: everything to overflow" }),
        )
        .await;
    assert_eq!(applied["outcome"], "applied", "{applied}");
    let new_sha = applied["now"]["loadedSha256"].as_str().unwrap().to_string();
    assert_ne!(new_sha, sha);
    assert!(applied["now"]["generation"].as_u64().unwrap() > gen_before);

    send_many(3, "rerouted");
    assert_eq!(counts().await, (0, 3));

    // Jaeger has the reload, naming the new configuration, marked changed.
    let span = wait_for_reload_span(&new_sha).await;
    assert_eq!(tag(&span, "config.changed"), Some(json!(true)), "{span}");
    assert_eq!(tag(&span, "config.reload.outcome"), Some(json!("applied")));

    let current = file_sha(&mut m).await;
    let restored = m
        .tool(
            "simmer_restore_previous_config",
            json!({ "expectedSha256": current, "comment": "e2e: undo" }),
        )
        .await;
    assert_eq!(restored["outcome"], "applied", "{restored}");
    assert_eq!(restored["now"]["loadedSha256"].as_str().unwrap(), sha);

    send_many(2, "restored");
    assert_eq!(counts().await, (2, 3));
}

#[tokio::test]
#[ignore]
async fn an_invalid_patch_is_refused_restarts_nothing_and_redirects_nothing() {
    let mut m = signed_in("rw@simmer.test", ALL_SCOPES).await;
    baseline(&mut m, Some(100)).await;
    let before = m.tool("simmer_get_config", json!({})).await;
    let sha = before["fileSha256"].as_str().unwrap().to_string();

    let ops =
        json!([{ "op": "set", "path": "/ramps/main/senders/0/chain", "value": ["no-such-route"] }]);
    let (ok, refused) = m
        .try_tool(
            "simmer_patch_config",
            json!({ "ops": ops, "expectedSha256": sha }),
        )
        .await;
    assert!(!ok);
    assert_eq!(refused["simmerStatus"], 422, "{refused}");

    let after = m.tool("simmer_get_config", json!({})).await;
    assert_eq!(after["generation"], before["generation"]);
    assert_eq!(after["fileSha256"], before["fileSha256"]);

    send_many(2, "unchanged");
    assert_eq!(counts().await, (2, 0));
}

#[tokio::test]
#[ignore]
async fn a_literal_secret_is_refused_before_anything_is_written() {
    let mut m = signed_in("rw@simmer.test", ALL_SCOPES).await;
    let sha = file_sha(&mut m).await;
    let ops = json!([{ "op": "set", "path": "/database/url", "value": "postgres://simmer:hunter2@simmer-db/simmer" }]);
    let (ok, refused) = m
        .try_tool(
            "simmer_patch_config",
            json!({ "ops": ops, "expectedSha256": sha }),
        )
        .await;
    assert!(!ok);
    assert_eq!(refused["simmerStatus"], 400, "{refused}");
    assert!(
        !refused.to_string().contains("hunter2"),
        "the refusal echoed the secret: {refused}"
    );
    assert_eq!(file_sha(&mut m).await, sha);
}

// ─── Password recovery, by a code from mailpit-auth ─────────────────────

/// A Kratos browser flow's form action and CSRF token.
fn form_of(flow: &Value) -> (String, String) {
    let action = flow["ui"]["action"]
        .as_str()
        .unwrap_or_else(|| panic!("no flow: {flow}"));
    let csrf = flow["ui"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["attributes"]["name"] == "csrf_token")
        .and_then(|n| n["attributes"]["value"].as_str())
        .unwrap();
    (action.to_string(), csrf.to_string())
}

async fn post_form(b: &Client, action: &str, body: Value) -> (StatusCode, Value) {
    let r = b
        .post(action)
        .header(header::ACCEPT, "application/json")
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// Signs in with Kratos alone (no OAuth): did `password` work?
async fn kratos_password_ok(email: &str, password: &str) -> bool {
    let b = browser();
    let flow: Value = b
        .get(format!("{AUTH}/api/auth/self-service/login/browser"))
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (action, csrf) = form_of(&flow);
    let (status, _) = post_form(
        &b,
        &action,
        json!({ "method": "password", "identifier": email, "password": password, "csrf_token": csrf }),
    )
    .await;
    status == StatusCode::OK
}

/// The newest code (recovery or verification) mailed to `to`, waiting for
/// Kratos' courier.
async fn recovery_code(to: &str) -> String {
    code_for(to, None).await
}

/// The code mailed to `to`, for the Kratos flow `flow` when given: an
/// unverified sign-in attempt mails a fresh code for a flow of its own, so the
/// newest mail is not necessarily the one for the flow in hand. Kratos puts the
/// code in the subject ("Use code 123456 to …") and the flow in the body's link.
async fn code_for(to: &str, flow: Option<&str>) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list: Value = http()
            .get(format!("{AUTH_MAIL}/api/v1/messages?limit=50"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for m in list["messages"].as_array().into_iter().flatten() {
            let mine = m["To"]
                .as_array()
                .is_some_and(|t| t.iter().any(|a| a["Address"] == to));
            if !mine {
                continue;
            }
            if let Some(flow) = flow {
                let id = m["ID"].as_str().unwrap();
                let msg: Value = http()
                    .get(format!("{AUTH_MAIL}/api/v1/message/{id}"))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if !msg["Text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(&format!("flow={flow}"))
                {
                    continue;
                }
            }
            let subject = m["Subject"].as_str().unwrap_or_default();
            let code = subject
                .split_whitespace()
                .find(|w| w.len() == 6 && w.chars().all(|c| c.is_ascii_digit()))
                .unwrap_or_else(|| panic!("no 6-digit code in the subject: {subject}"));
            return code.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "no code for {to} in mailpit-auth"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore]
async fn a_forgotten_password_is_reset_with_a_code_mailed_to_mailpit() {
    const WHO: &str = "recover@simmer.test";
    let fresh = format!(
        "recovered-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    Client::new()
        .delete(format!("{AUTH_MAIL}/api/v1/messages"))
        .send()
        .await
        .unwrap();

    // 1. Ask for a code.
    let b = browser();
    let flow: Value = b
        .get(format!("{AUTH}/api/auth/self-service/recovery/browser"))
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (action, csrf) = form_of(&flow);
    let (status, sent) = post_form(
        &b,
        &action,
        json!({ "method": "code", "email": WHO, "csrf_token": csrf }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(sent["state"], "sent_email", "{sent}");

    // 2. The code arrives in mailpit-auth; send it back.
    let code = recovery_code(WHO).await;
    let (action, csrf) = form_of(&sent);
    let (_, done) = post_form(
        &b,
        &action,
        json!({ "method": "code", "code": code, "csrf_token": csrf }),
    )
    .await;
    let settings_url = done["redirect_browser_to"]
        .as_str()
        .unwrap_or_else(|| panic!("{done}"));
    assert!(
        settings_url.starts_with(&format!("{AUTH}/settings?flow=")),
        "{settings_url}"
    );

    // 3. The recovered session sets a new password on the settings flow.
    let flow_id = query_param(settings_url, "flow").unwrap();
    let settings: Value = b
        .get(format!("{AUTH}/api/auth/self-service/settings/flows"))
        .query(&[("id", &flow_id)])
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (action, csrf) = form_of(&settings);
    let (status, saved) = post_form(
        &b,
        &action,
        json!({ "method": "password", "password": fresh, "csrf_token": csrf }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["state"], "success", "{saved}");

    // 4. The new password signs in.
    assert!(
        kratos_password_ok(WHO, &fresh).await,
        "the new password does not sign in"
    );

    // The page that renders these flows is served on both paths.
    for path in ["/recovery", "/settings"] {
        let r = http().get(format!("{AUTH}{path}")).send().await.unwrap();
        assert!(r.text().await.unwrap().contains("kratosFlow"), "{path}");
    }
}

// ─── Registration, then verification before the first sign-in ─────────────

#[tokio::test]
#[ignore]
async fn a_new_account_signs_in_only_after_its_address_is_verified() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let who = format!("new-{nanos}@simmer.test");
    // Not like the address: Kratos refuses a password similar to the identifier.
    let password = "plum anchor violet lantern 42".to_string();

    // 1. Register: email, name, password on one form.
    let b = browser();
    let flow: Value = b
        .get(format!("{AUTH}/api/auth/self-service/registration/browser"))
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (action, csrf) = form_of(&flow);
    let (status, registered) = post_form(
        &b,
        &action,
        json!({ "method": "password", "traits.email": who, "traits.name": "New user",
                "password": password, "csrf_token": csrf }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{registered}");
    assert!(
        registered["session"].is_null(),
        "no session before verification: {registered}"
    );
    let verification = registered["continue_with"]
        .as_array()
        .and_then(|c| c.iter().find(|x| x["action"] == "show_verification_ui"))
        .unwrap_or_else(|| panic!("no verification step: {registered}"));
    let flow_id = verification["flow"]["id"].as_str().unwrap().to_string();

    // 2. Unverified, the password does not sign in.
    assert!(
        !kratos_password_ok(&who, &password).await,
        "an unverified address signed in"
    );

    // 3. The code from mailpit-auth for this flow verifies the address.
    let code = code_for(&who, Some(&flow_id)).await;
    let vflow: Value = b
        .get(format!("{AUTH}/api/auth/self-service/verification/flows"))
        .query(&[("id", &flow_id)])
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (action, csrf) = form_of(&vflow);
    let (status, verified) = post_form(
        &b,
        &action,
        json!({ "method": "code", "code": code, "csrf_token": csrf }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{verified}");
    assert_eq!(verified["state"], "passed_challenge", "{verified}");

    // 4. Now it signs in.
    assert!(
        kratos_password_ok(&who, &password).await,
        "the verified account does not sign in"
    );

    // An address that already has an account cannot be registered again.
    let b = browser();
    let flow: Value = b
        .get(format!("{AUTH}/api/auth/self-service/registration/browser"))
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (action, csrf) = form_of(&flow);
    let (status, dup) = post_form(
        &b,
        &action,
        json!({ "method": "password", "traits.email": "rw@simmer.test", "traits.name": "Impostor",
                "password": password, "csrf_token": csrf }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{dup}");

    for path in ["/registration", "/verification"] {
        let r = http().get(format!("{AUTH}{path}")).send().await.unwrap();
        assert!(r.text().await.unwrap().contains("kratosFlow"), "{path}");
    }
}

// ─── Jaeger ──────────────────────────────────────────────────────────────

fn tag(span: &Value, key: &str) -> Option<Value> {
    span["tags"]
        .as_array()?
        .iter()
        .find(|t| t["key"] == key)
        .map(|t| t["value"].clone())
}

/// The `simmer.config.reload` span whose `config.sha256` is `sha`.
async fn wait_for_reload_span(sha: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let v: Value = http()
            .get(format!("{JAEGER}/api/traces"))
            .query(&[
                ("service", "simmer"),
                ("operation", "simmer.config.reload"),
                ("lookback", "1h"),
                ("limit", "100"),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap_or(Value::Null);
        let found = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|t| t["spans"].as_array().cloned().unwrap_or_default())
            .find(|s| {
                s["operationName"] == "simmer.config.reload"
                    && tag(s, "config.sha256") == Some(json!(sha))
            });
        if let Some(s) = found {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "no simmer.config.reload span for {sha} in Jaeger"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
