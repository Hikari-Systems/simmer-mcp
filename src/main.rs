//! The composition root: configuration, telemetry, the OIDC resource server,
//! the access gate, the MCP transport, the login page, and shutdown.
//!
//! Two transports (M-007): streamable HTTP behind OIDC (the default), and
//! stdio, where the MCP client that started the process is the only caller
//! and `access.stdioGrant` / `access.stdioActor` say what it may do.

use std::{collections::BTreeSet, net::TcpStream, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use hs_utils::mcp_resource_server::{
    AuthExtension, KratosUserResolver, McpAuthStores, apply_mcp_auth, metadata::prm_url,
    middleware::auth_middleware,
};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::json;
use simmer_mcp::{
    access::{AccessLists, Caller, WriteRefusal},
    clients::simmer::SimmerClient,
    config::{self, AppConfig, Transport},
    tools::{SimmerMcp, called_tools},
};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_util::sync::CancellationToken;

/// The largest MCP request body read (a whole configuration file, with room).
const MAX_MCP_BODY: usize = 4 * 1024 * 1024;

/// The login, consent and logout page for the identity stack (Kratos + Hydra +
/// hs-login-controller). Static: it talks to Kratos and the login controller
/// from the browser, on the auth host, and this server holds no session.
const AUTH_PAGE: &str = include_str!("../static/auth.html");

/// How long shutdown waits for the otel exporters to flush.
const OTEL_FLUSH_SECS: u64 = 5;

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck();
    }

    let cfg = config::load()?;
    if cfg.server.transport == Transport::Stdio {
        return run_stdio(cfg).await;
    }
    let otel = hs_utils::otel::init(&cfg.log.level, &cfg.otel)?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    let auth_cfg = Arc::new(cfg.mcp_auth()?);
    let lists = AccessLists::new(&cfg.access.read_write_emails, &cfg.access.read_only_emails);
    for email in lists.on_both() {
        tracing::warn!(user.email = %email, "on both access lists: treated as read-write");
    }
    if lists.is_empty() {
        tracing::warn!("both access lists are empty: every request will be refused (403)");
    }
    let simmer = Arc::new(
        SimmerClient::new(
            &cfg.simmer.url,
            &cfg.simmer.token,
            cfg.simmer.request_timeout(),
            cfg.simmer.restart_timeout(),
        )
        .context("Simmer client")?,
    );

    let kratos_admin = cfg.oidc.kratos_admin_url.trim().to_string();
    let resolver = Arc::new(KratosUserResolver::new(
        kratos_admin.clone(),
        auth_cfg.claims_namespace.clone(),
        !kratos_admin.is_empty(),
    ));
    let (auth_router, auth_state) =
        apply_mcp_auth(Arc::clone(&auth_cfg), McpAuthStores::in_memory(), resolver);

    let ct = CancellationToken::new();
    let ct_shutdown = ct.clone();
    let factory_client = Arc::clone(&simmer);
    let mcp_service = StreamableHttpService::new(
        move || Ok(SimmerMcp::new(Arc::clone(&factory_client))),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_cancellation_token(ct.child_token())
            .with_allowed_hosts(cfg.allowed_hosts()),
    );

    let gate = Arc::new(Gate {
        lists,
        writes: SimmerMcp::write_tool_names(),
        resource: auth_cfg.resource_server_url.clone(),
    });
    // Layers run last-added first: the token is verified, then the gate decides.
    let mcp = Router::new()
        .nest_service("/mcp", mcp_service)
        .layer(axum::middleware::from_fn_with_state(gate, access_gate))
        .layer(axum::middleware::from_fn_with_state(
            auth_state,
            auth_middleware,
        ));

    let mut router = Router::new()
        .merge(mcp)
        .merge(auth_router)
        .route("/healthcheck", get(|| async { "OK" }));
    for path in [
        "/",
        "/login",
        "/registration",
        "/verification",
        "/recovery",
        "/settings",
        "/oauth/login",
        "/oauth/consent",
        "/oauth/logout",
        "/error",
    ] {
        router = router.route(path, get(auth_page));
    }
    let router = router.layer(hs_utils::otel::axum_trace_layer());

    let addr = format!("{}:{}", cfg.server.host, cfg.server.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(
        mcp.resource = %auth_cfg.resource_server_url,
        simmer.url = %cfg.simmer.url,
        "simmer-mcp listening on {addr}"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let signal_name = shutdown_signal(&mut sigterm, &mut sigint).await;
            tracing::info!(shutdown.signal = signal_name, "shutting down");
            ct_shutdown.cancel();
        })
        .await?;

    flush_otel_and_exit(otel).await
}

/// The stdio transport (M-007): MCP on stdin/stdout for the one client that
/// started this process. stdout carries the protocol and nothing else, so logs
/// go to stderr, which an MCP client keeps as the server's log. No OIDC and no
/// OTel export: the caller is `access.stdioActor` with `access.stdioGrant`.
async fn run_stdio(cfg: AppConfig) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_new(&cfg.log.level)
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let caller = cfg.stdio_caller()?;
    let simmer = Arc::new(
        SimmerClient::new(
            &cfg.simmer.url,
            &cfg.simmer.token,
            cfg.simmer.request_timeout(),
            cfg.simmer.restart_timeout(),
        )
        .context("Simmer client")?,
    );
    tracing::info!(
        simmer.url = %cfg.simmer.url,
        access.grant = caller.grant().as_str(),
        access.actor = %caller.email,
        "simmer-mcp serving MCP on stdio"
    );
    let service = SimmerMcp::with_caller(simmer, caller)
        .serve(rmcp::transport::stdio())
        .await
        .context("start the stdio MCP session")?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    tokio::select! {
        ended = service.waiting() => {
            ended.context("stdio MCP session")?;
            tracing::info!("stdin closed: shutting down");
        }
        signal_name = shutdown_signal(&mut sigterm, &mut sigint) => {
            tracing::info!(shutdown.signal = signal_name, "shutting down");
        }
    }
    Ok(())
}

/// The access lists, the write tools, and the resource URL for a step-up hint.
struct Gate {
    lists: AccessLists,
    writes: BTreeSet<String>,
    resource: String,
}

/// After the token is verified: refuse anyone the lists or scopes do not
/// admit (403 on every request, initialize included), refuse a write tool
/// call to a caller who may only read, and hand the [`Caller`] to the tools.
async fn access_gate(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
    let Some(ext) = request.extensions().get::<AuthExtension>().cloned() else {
        return forbidden(
            "no_identity",
            "the request carries no verified identity",
            None,
        );
    };
    let email = ext.profile.as_ref().and_then(|p| p.email.clone());
    let caller: Caller = match gate.lists.decide(email.as_deref(), &ext.scopes) {
        Ok(c) => c,
        Err(r) => {
            tracing::warn!(
                access.refused = r.code(),
                user.email = email.as_deref().unwrap_or("-"),
                "MCP request refused (403)"
            );
            return forbidden(r.code(), r.message(), None);
        }
    };

    let (mut parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_MCP_BODY).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "body_too_large" })),
            )
                .into_response();
        }
    };
    if parts.method == Method::POST {
        for tool in called_tools(&bytes) {
            if !gate.writes.contains(&tool) {
                continue;
            }
            if let Some(refusal) = caller.write_refusal() {
                tracing::warn!(user.email = %caller.email, mcp.tool.name = %tool, ?refusal, "write tool refused (403)");
                return match refusal {
                    WriteRefusal::StepUp => forbidden(
                        "insufficient_scope",
                        "this tool needs the mcp:write scope; authorise again with it",
                        Some(&gate.resource),
                    ),
                    WriteRefusal::ReadOnlyUser => forbidden(
                        "read_only",
                        "this account may read Simmer but not change it",
                        None,
                    ),
                };
            }
        }
    }
    parts.extensions.insert(caller);
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

/// A 403. Given `step_up` (the resource URL), it carries the RFC 6750
/// `insufficient_scope` challenge an MCP client uses to re-authorise for
/// `mcp:write`.
fn forbidden(code: &str, message: &str, step_up: Option<&str>) -> Response {
    let mut resp = (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": code, "message": message })),
    )
        .into_response();
    if let Some(resource) = step_up {
        let challenge = format!(
            "Bearer realm=\"{resource}\", error=\"insufficient_scope\", scope=\"mcp:read mcp:write\", resource_metadata=\"{}\"",
            prm_url(resource)
        );
        if let Ok(v) = HeaderValue::from_str(&challenge) {
            resp.headers_mut().insert(header::WWW_AUTHENTICATE, v);
        }
    }
    resp
}

async fn auth_page() -> Response {
    let mut resp = Html(AUTH_PAGE).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// `simmer-mcp healthcheck`: can the configured port be reached? A stdio
/// server has no port; it is alive for as long as its client keeps it.
fn healthcheck() -> Result<()> {
    if std::env::var("server__transport").is_ok_and(|t| t.trim().eq_ignore_ascii_case("stdio")) {
        return Ok(());
    }
    let port = std::env::var("server__port").unwrap_or_else(|_| "3000".to_string());
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse()?,
        Duration::from_secs(2),
    )
    .map(|_| ())
    .context("unhealthy")
}

async fn shutdown_signal(sigterm: &mut Signal, sigint: &mut Signal) -> &'static str {
    tokio::select! {
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
    }
}

/// Drop the otel guard (flushing) under a deadline, then exit.
async fn flush_otel_and_exit(otel: hs_utils::otel::OtelGuard) -> ! {
    let flushed = tokio::time::timeout(
        Duration::from_secs(OTEL_FLUSH_SECS),
        tokio::task::spawn_blocking(move || drop(otel)),
    )
    .await;
    if flushed.is_err() {
        tracing::warn!("shutdown complete, but the otel flush hit its deadline");
    } else {
        tracing::info!("shutdown complete");
    }
    std::process::exit(0);
}
