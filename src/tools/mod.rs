//! The MCP surface: one tool per Simmer operation, named `simmer_*`.
//!
//! Read tools carry `readOnlyHint`; every other tool is a write. That one
//! annotation is the whole definition of "write": the HTTP gate in `main.rs`
//! and [`SimmerMcp::list_tools`] both read it from [`SimmerMcp::write_tool_names`].

use std::collections::BTreeSet;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::access::Caller;
use crate::clients::simmer::{Body, SimmerClient, Write};
use crate::error::Error;
use crate::instructions::SERVER_INSTRUCTIONS;

static SESSION_COUNTER: AtomicU32 = AtomicU32::new(0);

#[derive(Clone)]
pub struct SimmerMcp {
    simmer: Arc<SimmerClient>,
    session: u32,
    tool_router: ToolRouter<SimmerMcp>,
    /// The caller for every request when there is no HTTP request to carry one
    /// (the stdio transport, M-007). Over HTTP it is `None` and the access gate
    /// puts the caller on each request instead.
    fixed_caller: Option<Caller>,
}

impl SimmerMcp {
    pub fn new(simmer: Arc<SimmerClient>) -> Self {
        let session = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        tracing::info!(session, "MCP session started");
        Self {
            simmer,
            session,
            tool_router: Self::tool_router(),
            fixed_caller: None,
        }
    }

    /// For the stdio transport: one caller, fixed by configuration, for the
    /// whole process (M-007).
    pub fn with_caller(simmer: Arc<SimmerClient>, caller: Caller) -> Self {
        Self {
            fixed_caller: Some(caller),
            ..Self::new(simmer)
        }
    }

    /// The caller the HTTP access gate put on this request, or else the fixed
    /// stdio caller.
    fn caller_of(&self, ctx: &RequestContext<RoleServer>) -> Option<Caller> {
        ctx.extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.extensions.get::<Caller>().cloned())
            .or_else(|| self.fixed_caller.clone())
    }

    /// The caller, when they may write. Over HTTP the gate has already refused
    /// anyone else; this is the second check, so a tool never relies on the
    /// first alone, and over stdio it is the only one.
    #[allow(clippy::result_large_err)]
    fn writer(
        &self,
        ctx: &RequestContext<RoleServer>,
    ) -> Result<Caller, Result<CallToolResult, ErrorData>> {
        match self.caller_of(ctx) {
            Some(c) if c.may_write() => Ok(c),
            Some(c) => Err(err_text(format!(
                "{} may not change Simmer with this token",
                c.email
            ))),
            None => Err(err_text("no caller on this request")),
        }
    }

    /// Every tool without `readOnlyHint: true`.
    pub fn write_tool_names() -> BTreeSet<String> {
        Self::tool_router()
            .list_all()
            .into_iter()
            .filter(|t| !is_read_only(t))
            .map(|t| t.name.to_string())
            .collect()
    }
}

fn is_read_only(t: &Tool) -> bool {
    t.annotations
        .as_ref()
        .and_then(|a| a.read_only_hint)
        .unwrap_or(false)
}

/// The tool names a JSON-RPC body calls (`tools/call`), single or batched.
pub fn called_tools(body: &[u8]) -> Vec<String> {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let messages = match v {
        Value::Array(a) => a,
        other => vec![other],
    };
    messages
        .iter()
        .filter(|m| m.get("method").and_then(Value::as_str) == Some("tools/call"))
        .filter_map(|m| {
            m.pointer("/params/name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

// ─── Parameters ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NoParams {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SectionParams {
    /// JSON Pointer into the configuration, e.g. `/ramps/main/senders` or
    /// `/ramps/main/routes/0/warmup`. Empty for the whole file.
    pub pointer: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PatchOpKind {
    Set,
    Remove,
    Append,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PatchOp {
    /// `set` (replace or create), `remove`, or `append` (to a list).
    pub op: PatchOpKind,
    /// JSON Pointer into the YAML tree. A list entry may be addressed by name as
    /// `name=<value>` (or any `key=value`), e.g.
    /// `/ramps/main/routes/name=warming/warmup/schedule/default`.
    pub path: String,
    /// The value for `set` and `append`. Absent for `remove`.
    #[serde(default)]
    pub value: Option<Value>,
}

impl PatchOp {
    fn to_json(&self) -> Value {
        let op = match self.op {
            PatchOpKind::Set => "set",
            PatchOpKind::Remove => "remove",
            PatchOpKind::Append => "append",
        };
        let mut v = json!({ "op": op, "path": self.path });
        if let Some(value) = &self.value {
            v["value"] = value.clone();
        }
        v
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ValidateParams {
    /// A whole candidate file. Give this or `ops`.
    #[serde(default)]
    pub yaml: Option<String>,
    /// Operations on the current file. Give this or `yaml`.
    #[serde(default)]
    pub ops: Option<Vec<PatchOp>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceParams {
    /// The whole new file. Every secret must be a `${VAR}` reference.
    pub yaml: String,
    /// `fileSha256` from `simmer_get_config`: the write is refused (412) if the
    /// file changed since.
    pub expected_sha256: String,
    /// Why. Recorded in Simmer's audit line after your email.
    #[serde(default)]
    pub comment: Option<String>,
    /// Restart Simmer onto the new file (default true). False writes only.
    #[serde(default)]
    pub reload: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchParams {
    pub ops: Vec<PatchOp>,
    /// `fileSha256` from `simmer_get_config`.
    pub expected_sha256: String,
    #[serde(default)]
    pub comment: Option<String>,
    /// Restart Simmer onto the result (default true).
    #[serde(default)]
    pub reload: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreviousParams {
    /// `fileSha256` from `simmer_get_config`.
    pub expected_sha256: String,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleParams {
    /// The ramp (`default_ramp` is usually `main`).
    pub ramp: String,
    /// The warming route's name.
    pub route: String,
    /// Messages per day per domain group, from day 0. The last value repeats.
    pub schedule: Vec<u64>,
    /// The schedule key: `default`, or a domain group's name for an override.
    #[serde(default)]
    pub group: Option<String>,
    pub expected_sha256: String,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommentParams {
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RampParams {
    pub ramp: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RouteParams {
    pub ramp: String,
    pub route: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NameParams {
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuotaParams {
    /// Required when more than one ramp is configured.
    #[serde(default)]
    pub ramp: Option<String>,
    #[serde(default)]
    pub route: Option<String>,
    /// A domain group name.
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RouteMutationParams {
    pub ramp: String,
    pub route: String,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GraduateParams {
    pub ramp: String,
    pub route: String,
    /// True pins the route to the last value of its schedule; false undoes it.
    pub graduated: bool,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AllowanceParams {
    pub ramp: String,
    pub route: String,
    pub domain_group: String,
    /// Today's cap for this route and group. Null removes the override.
    pub allowance: Option<i64>,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResetParams {
    pub ramp: String,
    pub route: String,
    pub domain_group: String,
    /// Must be exactly `reset`. Only when the user asked for it.
    pub confirm: String,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DryRunParams {
    /// Recipients, one transaction each.
    pub recipients: Vec<String>,
    #[serde(default)]
    pub envelope_from: Option<String>,
    #[serde(default)]
    pub from_header: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    /// A whole RFC 5322 message instead of subject and body.
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Option<String>,
    /// Include each route's rewritten message in the answer.
    #[serde(default)]
    pub include_message: Option<bool>,
    #[serde(default)]
    pub ramp: Option<String>,
    #[serde(default)]
    pub listener: Option<String>,
    #[serde(default)]
    pub auth_user: Option<String>,
    #[serde(default)]
    pub ramp_header: Option<String>,
}

// ─── Tools ────────────────────────────────────────────────────────────────

#[tool_router]
impl SimmerMcp {
    #[tool(
        description = "Who you are to this server: your email and whether you may change Simmer (read or write). Call first if a write is refused.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_whoami"))]
    async fn simmer_whoami(
        &self,
        Parameters(_): Parameters<NoParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.caller_of(&ctx) {
            Some(c) => ok_json(json!({
                "email": c.email,
                "grant": c.grant().as_str(),
                "listedAs": c.listed.as_str(),
                "tokenAllows": c.token.as_str(),
            })),
            None => err_text("no caller on this request"),
        }
    }

    #[tool(
        description = "Simmer's liveness and database reachability (GET /health).",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_health"))]
    async fn simmer_health(
        &self,
        Parameters(_): Parameters<NoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        tracing::info!(session = self.session, tool = "simmer_health", "tool call");
        render(self.simmer.get("/health", &[]).await)
    }

    #[tool(
        description = "The configuration file as written (${VAR} references unresolved) and its state: fileSha256 (pass it as expectedSha256 to any write), loadedSha256 (what is running), fileDiffersFromRunning, generation, state, and the last reload's requester, outcome (applied | rejected | failed_rolled_back), violations, error and drain time. yaml is null when the file holds a literal secret.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_get_config"))]
    async fn simmer_get_config(
        &self,
        Parameters(_): Parameters<NoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        tracing::info!(
            session = self.session,
            tool = "simmer_get_config",
            "tool call"
        );
        render(self.simmer.config_status().await.map(status_view))
    }

    #[tool(
        description = "One part of the configuration, as JSON, by JSON Pointer (e.g. /ramps/main/senders, /ramps/main/routes/0). Cheaper than reading the whole file.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_get_config_section"))]
    async fn simmer_get_config_section(
        &self,
        Parameters(p): Parameters<SectionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        tracing::info!(session = self.session, tool = "simmer_get_config_section", pointer = %p.pointer, "tool call");
        let status = match self.simmer.config_status().await {
            Ok(v) => v,
            Err(e) => return render(Err(e)),
        };
        let Some(yaml) = status.get("yaml").and_then(Value::as_str) else {
            return err_text(
                "the file holds a literal secret, so Simmer does not return it; see simmer_get_config",
            );
        };
        let tree: Value = match serde_yaml_ng::from_str(yaml) {
            Ok(v) => v,
            Err(e) => return err_text(format!("the file is not valid YAML: {e}")),
        };
        match tree.pointer(&p.pointer) {
            Some(v) => ok_json(
                json!({ "pointer": p.pointer, "value": v, "fileSha256": status.get("file_sha256") }),
            ),
            None => err_text(format!("nothing at {:?}", p.pointer)),
        }
    }

    #[tool(
        description = "What a change would do, without making it: every §4.2 violation, the diff against the current file, and warnings (a schedule change waiting for the day boundary, a chain left with no eligible route, a renamed route starting its ramp again, a section that needs a process restart). Give a whole file as yaml, or ops to apply to the current one. Writes nothing; always do this before a write and show the user the diff and warnings.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_validate_config"))]
    async fn simmer_validate_config(
        &self,
        Parameters(p): Parameters<ValidateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        tracing::info!(
            session = self.session,
            tool = "simmer_validate_config",
            "tool call"
        );
        let body = match (p.yaml, p.ops) {
            (Some(y), None) => Body::Yaml(y),
            (None, Some(ops)) => {
                Body::Json(json!({ "ops": ops.iter().map(PatchOp::to_json).collect::<Vec<_>>() }))
            }
            _ => return err_text("give exactly one of yaml or ops"),
        };
        render(self.simmer.validate(body).await)
    }

    #[tool(
        description = "Replace the whole configuration file, then restart Simmer onto it and report the outcome. Requires expectedSha256 from simmer_get_config. Refused (nothing written) on a literal secret (400), a §4.2 violation (422) or a stale hash (412). While Simmer restarts every port is closed for a few seconds; SMTP clients retry. Validate first.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_replace_config"))]
    async fn simmer_replace_config(
        &self,
        Parameters(p): Parameters<ReplaceParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(&ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool = "simmer_replace_config", user.email = %caller.email, "tool call");
        let w = Write {
            if_match: Some(&p.expected_sha256),
            comment: comment_for(&caller, p.comment.as_deref()),
            reload: p.reload.unwrap_or(true),
        };
        let accepted = self.simmer.put_config(p.yaml, &w).await;
        self.follow(accepted).await
    }

    #[tool(
        description = "Change part of the configuration with set / remove / append operations, then restart Simmer onto it and report the outcome. Paths are JSON Pointers; a list entry can be addressed by name (name=warming). The file is re-serialised, so its comments are lost. Requires expectedSha256. Validate first with the same ops.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_patch_config"))]
    async fn simmer_patch_config(
        &self,
        Parameters(p): Parameters<PatchParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(&ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool = "simmer_patch_config", user.email = %caller.email, "tool call");
        let ops: Vec<Value> = p.ops.iter().map(PatchOp::to_json).collect();
        let w = Write {
            if_match: Some(&p.expected_sha256),
            comment: comment_for(&caller, p.comment.as_deref()),
            reload: p.reload.unwrap_or(true),
        };
        let accepted = self.simmer.patch_config(Value::Array(ops), &w).await;
        self.follow(accepted).await
    }

    #[tool(
        description = "Put back the file as it was before the last API write (Simmer keeps one previous version), then restart onto it. Requires expectedSha256 of the current file.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_restore_previous_config"))]
    async fn simmer_restore_previous_config(
        &self,
        Parameters(p): Parameters<RestorePreviousParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(&ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool = "simmer_restore_previous_config", user.email = %caller.email, "tool call");
        let w = Write {
            if_match: Some(&p.expected_sha256),
            comment: comment_for(&caller, p.comment.as_deref()),
            reload: true,
        };
        let accepted = self.simmer.restore_previous(&w).await;
        self.follow(accepted).await
    }

    #[tool(
        description = "Set a warming route's daily schedule (messages per day per domain group, from day 0; the last value repeats), then restart Simmer. A change applies from the route's next day boundary for groups that already sent today (D-026); for today, use simmer_set_allowance. Requires expectedSha256.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_set_route_schedule"))]
    async fn simmer_set_route_schedule(
        &self,
        Parameters(p): Parameters<ScheduleParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(&ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool = "simmer_set_route_schedule", user.email = %caller.email, "tool call");
        if p.schedule.is_empty() {
            return err_text("schedule must have at least one value");
        }
        let path = schedule_path(&p.ramp, &p.route, p.group.as_deref());
        let ops = json!([{ "op": "set", "path": path, "value": p.schedule }]);
        let w = Write {
            if_match: Some(&p.expected_sha256),
            comment: comment_for(&caller, p.comment.as_deref()),
            reload: true,
        };
        let accepted = self.simmer.patch_config(ops, &w).await;
        self.follow(accepted).await
    }

    #[tool(
        description = "Restart Simmer onto its configuration file as it is now (for an edit made outside this server). Validated first: an invalid file is refused with its violations and nothing restarts. Reports the outcome.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_reload"))]
    async fn simmer_reload(
        &self,
        Parameters(p): Parameters<CommentParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(&ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool = "simmer_reload", user.email = %caller.email, "tool call");
        let accepted = self
            .simmer
            .reload(&comment_for(&caller, p.comment.as_deref()))
            .await;
        self.follow(accepted).await
    }

    #[tool(
        description = "Every ramp, with its routes' live state.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_list_ramps"))]
    async fn simmer_list_ramps(
        &self,
        Parameters(_): Parameters<NoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        render(self.simmer.get("/ramps", &[]).await)
    }

    #[tool(description = "One ramp.", annotations(read_only_hint = true))]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_get_ramp"))]
    async fn simmer_get_ramp(
        &self,
        Parameters(p): Parameters<RampParams>,
    ) -> Result<CallToolResult, ErrorData> {
        render(
            self.simmer
                .get(&format!("/ramps/{}", seg(&p.ramp)), &[])
                .await,
        )
    }

    #[tool(
        description = "A ramp's routes: for each, today's day index and step, allowance per domain group (the configured schedule and the stored row, with drift flagged), usage, paused and graduated.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_list_routes"))]
    async fn simmer_list_routes(
        &self,
        Parameters(p): Parameters<RampParams>,
    ) -> Result<CallToolResult, ErrorData> {
        render(
            self.simmer
                .get(&format!("/ramps/{}/routes", seg(&p.ramp)), &[])
                .await,
        )
    }

    #[tool(
        description = "One route's live state.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_get_route"))]
    async fn simmer_get_route(
        &self,
        Parameters(p): Parameters<RouteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        render(
            self.simmer
                .get(
                    &format!("/ramps/{}/routes/{}", seg(&p.ramp), seg(&p.route)),
                    &[],
                )
                .await,
        )
    }

    #[tool(
        description = "Every ramp group (a shared cap across ramps) and its usage.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_list_ramp_groups"))]
    async fn simmer_list_ramp_groups(
        &self,
        Parameters(_): Parameters<NoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        render(self.simmer.get("/ramp-groups", &[]).await)
    }

    #[tool(description = "One ramp group.", annotations(read_only_hint = true))]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_get_ramp_group"))]
    async fn simmer_get_ramp_group(
        &self,
        Parameters(p): Parameters<NameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        render(
            self.simmer
                .get(&format!("/ramp-groups/{}", seg(&p.name)), &[])
                .await,
        )
    }

    #[tool(
        description = "Today's quota rows in detail: allowance, used, reserved, per route and domain group. Filter by route and group.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_get_quota"))]
    async fn simmer_get_quota(
        &self,
        Parameters(p): Parameters<QuotaParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut q = Vec::new();
        for (k, v) in [("ramp", p.ramp), ("route", p.route), ("group", p.group)] {
            if let Some(v) = v {
                q.push((k, v));
            }
        }
        render(self.simmer.get("/quota", &q).await)
    }

    #[tool(
        description = "Where a message would go, through Simmer's real routing engine, without sending it or reserving anything: the ramp, the matched sender rule, the chain, and per recipient the route chosen and why each earlier route was passed over. Use after any change to confirm it did what was intended.",
        annotations(read_only_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_dry_run"))]
    async fn simmer_dry_run(
        &self,
        Parameters(p): Parameters<DryRunParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let who = self.caller_of(&ctx).map(|c| c.email).unwrap_or_default();
        let body = json!({
            "recipients": p.recipients,
            "envelope_from": p.envelope_from,
            "from_header": p.from_header,
            "subject": p.subject,
            "body": p.body,
            "message": p.message,
            "in_reply_to": p.in_reply_to,
            "references": p.references,
            "include_message": p.include_message.unwrap_or(false),
            "ramp": p.ramp,
            "listener": p.listener,
            "auth_user": p.auth_user,
            "ramp_header": p.ramp_header,
        });
        render(
            self.simmer
                .post(
                    "/dryrun",
                    Body::Json(strip_nulls(body)),
                    &format!("by:{who}"),
                )
                .await,
        )
    }

    #[tool(
        description = "Take a route out of use now: its mail steers to the next route in each chain. The answer lists any chain this leaves with no eligible route — every message on such a chain is deferred (451) — so confirm with the user first. Persists across restarts until resumed.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_pause_route"))]
    async fn simmer_pause_route(
        &self,
        Parameters(p): Parameters<RouteMutationParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route_mutation(
            &ctx,
            "simmer_pause_route",
            &p.ramp,
            &p.route,
            "pause",
            Body::None,
            p.comment.as_deref(),
        )
        .await
    }

    #[tool(
        description = "Put a paused route back into use.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_resume_route"))]
    async fn simmer_resume_route(
        &self,
        Parameters(p): Parameters<RouteMutationParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route_mutation(
            &ctx,
            "simmer_resume_route",
            &p.ramp,
            &p.route,
            "resume",
            Body::None,
            p.comment.as_deref(),
        )
        .await
    }

    #[tool(
        description = "Pin a warming route to the last value of its schedule from now on (graduated: true), or undo it (false). Not uncapped.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_graduate_route"))]
    async fn simmer_graduate_route(
        &self,
        Parameters(p): Parameters<GraduateParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let body = Body::Json(json!({ "graduated": p.graduated }));
        self.route_mutation(
            &ctx,
            "simmer_graduate_route",
            &p.ramp,
            &p.route,
            "graduate",
            body,
            p.comment.as_deref(),
        )
        .await
    }

    #[tool(
        description = "Override today's cap for one route and domain group (null removes the override). Lasts until the route's next day begins. 0 stops that group on that route for today, steering its mail onward.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_set_allowance"))]
    async fn simmer_set_allowance(
        &self,
        Parameters(p): Parameters<AllowanceParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let body = Body::Json(json!({ "domain_group": p.domain_group, "allowance": p.allowance }));
        self.route_mutation(
            &ctx,
            "simmer_set_allowance",
            &p.ramp,
            &p.route,
            "allowance",
            body,
            p.comment.as_deref(),
        )
        .await
    }

    #[tool(
        description = "Clear today's counters for one route and domain group, so it can send its whole cap again today. Destructive: only when the user explicitly asks. confirm must be exactly \"reset\".",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    #[tracing::instrument(skip_all, name = "mcp.tool", fields(mcp.tool.name = "simmer_reset_quota"))]
    async fn simmer_reset_quota(
        &self,
        Parameters(p): Parameters<ResetParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(&ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool = "simmer_reset_quota", user.email = %caller.email, "tool call");
        let body = json!({ "ramp": p.ramp, "route": p.route, "domain_group": p.domain_group, "confirm": p.confirm });
        render(
            self.simmer
                .post(
                    "/quota/reset",
                    Body::Json(body),
                    &comment_for(&caller, p.comment.as_deref()),
                )
                .await,
        )
    }
}

impl SimmerMcp {
    #[allow(clippy::too_many_arguments)]
    async fn route_mutation(
        &self,
        ctx: &RequestContext<RoleServer>,
        tool: &'static str,
        ramp: &str,
        route: &str,
        action: &str,
        body: Body,
        comment: Option<&str>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = match self.writer(ctx) {
            Ok(c) => c,
            Err(r) => return r,
        };
        tracing::info!(session = self.session, tool, user.email = %caller.email, ramp, route, "tool call");
        let path = format!("/ramps/{}/routes/{}/{action}", seg(ramp), seg(route));
        render(
            self.simmer
                .post(&path, body, &comment_for(&caller, comment))
                .await,
        )
    }

    /// A write's answer: a `202 restart initiated` is followed through the
    /// restart to the outcome; anything else is reported as it is.
    async fn follow(&self, accepted: Result<Value, Error>) -> Result<CallToolResult, ErrorData> {
        let accepted = match accepted {
            Ok(v) => v,
            Err(e) => return render(Err(e)),
        };
        if accepted.get("status").and_then(Value::as_str) != Some("restart initiated") {
            return ok_json(accepted);
        }
        let target = accepted
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        match self.simmer.wait_for_generation(target).await {
            Ok(status) => {
                let outcome = status
                    .pointer("/reload/outcome")
                    .cloned()
                    .unwrap_or(Value::Null);
                ok_json(json!({
                    "outcome": outcome,
                    "accepted": accepted,
                    "now": without_yaml(status_view(status)),
                }))
            }
            Err(e) => err_text(format!(
                "Simmer accepted the change and began restarting, but: {e}. Check simmer_get_config before doing anything else; do not retry the write."
            )),
        }
    }
}

#[tool_handler]
impl ServerHandler for SimmerMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(SERVER_INSTRUCTIONS.to_string())
    }

    /// Only what this caller may call: a read-only caller never sees a write tool.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let may_write = self.caller_of(&context).is_some_and(|c| c.may_write());
        let tools = self
            .tool_router
            .list_all()
            .into_iter()
            .filter(|t| may_write || is_read_only(t))
            .collect();
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }
}

// ─── Helpers ──────────────────────────────────────────────────────────────

/// `by:<email>`, then the user's comment: what Simmer's audit line records.
fn comment_for(caller: &Caller, comment: Option<&str>) -> String {
    match comment.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => format!("by:{}; {c}", caller.email),
        None => format!("by:{}", caller.email),
    }
}

/// `GET /config?format=json`, camel-cased, with the YAML (when present) last.
fn status_view(mut v: Value) -> Value {
    if let Value::Object(map) = &mut v {
        let yaml = map.remove("yaml");
        let _ = map.remove("etag");
        let mut out = serde_json::Map::new();
        for (k, val) in map.iter() {
            out.insert(camel(k), val.clone());
        }
        if let Some(y) = yaml {
            out.insert("yaml".into(), y);
        }
        return Value::Object(out);
    }
    v
}

fn without_yaml(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.remove("yaml");
    }
    v
}

fn camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut up = false;
    for ch in s.chars() {
        if ch == '_' {
            up = true;
        } else if up {
            out.push(ch.to_ascii_uppercase());
            up = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// A JSON Pointer token: `~` → `~0`, `/` → `~1`.
fn pointer_token(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

/// A URL path segment, percent-encoded.
fn seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(_, v)| !v.is_null()).collect()),
        other => other,
    }
}

fn render(r: Result<Value, Error>) -> Result<CallToolResult, ErrorData> {
    match r {
        Ok(v) => ok_json(v),
        Err(Error::Status { status, body }) => {
            let text =
                serde_json::to_string_pretty(&json!({ "simmerStatus": status, "error": body }))
                    .unwrap_or_else(|_| format!("Simmer answered {status}"));
            Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
        }
        Err(e) => err_text(e.to_string()),
    }
}

fn ok_json(v: Value) -> Result<CallToolResult, ErrorData> {
    let text = serde_json::to_string_pretty(&v)
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn err_text(msg: impl std::fmt::Display) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(format!(
        "Error: {msg}"
    ))]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_tools_are_exactly_the_ones_without_read_only_hint() {
        let writes = SimmerMcp::write_tool_names();
        let expected: BTreeSet<String> = [
            "simmer_replace_config",
            "simmer_patch_config",
            "simmer_restore_previous_config",
            "simmer_set_route_schedule",
            "simmer_reload",
            "simmer_pause_route",
            "simmer_resume_route",
            "simmer_graduate_route",
            "simmer_set_allowance",
            "simmer_reset_quota",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(writes, expected);
    }

    #[test]
    fn every_tool_is_annotated_one_way_or_the_other() {
        for t in SimmerMcp::tool_router().list_all() {
            let hint = t.annotations.as_ref().and_then(|a| a.read_only_hint);
            assert!(hint.is_some(), "{} has no readOnlyHint", t.name);
        }
    }

    #[test]
    fn called_tools_reads_single_and_batched_calls() {
        let one =
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"simmer_reload"}}"#;
        assert_eq!(called_tools(one), vec!["simmer_reload"]);
        let batch = br#"[{"method":"tools/list"},{"method":"tools/call","params":{"name":"a"}}]"#;
        assert_eq!(called_tools(batch), vec!["a"]);
        assert!(called_tools(b"not json").is_empty());
    }

    #[test]
    fn comment_names_the_person() {
        let c = Caller {
            email: "rick@x.test".into(),
            listed: crate::access::Grant::Write,
            token: crate::access::Grant::Write,
        };
        assert_eq!(comment_for(&c, None), "by:rick@x.test");
        assert_eq!(
            comment_for(&c, Some(" slower ramp ")),
            "by:rick@x.test; slower ramp"
        );
    }

    #[test]
    fn pointer_and_segment_escaping() {
        assert_eq!(pointer_token("a/b~c"), "a~1b~0c");
        assert_eq!(seg("a b/c"), "a%20b%2Fc");
    }

    #[test]
    fn status_view_drops_the_yaml_into_last_place_and_camel_cases() {
        let v = status_view(json!({"file_sha256": "x", "yaml": "a: 1", "etag": "x"}));
        assert_eq!(v, json!({"fileSha256": "x", "yaml": "a: 1"}));
    }
}

/// The JSON Pointer of a warming route's schedule: `schedule/default`, or for a
/// domain group's override `schedule/overrides/<group>` (Simmer's `Schedule`
/// has `default`, `overrides` and `share`; a group name directly under
/// `schedule` is an unknown field and the write is refused).
fn schedule_path(ramp: &str, route: &str, group: Option<&str>) -> String {
    let base = format!(
        "/ramps/{}/routes/name={}/warmup/schedule",
        pointer_token(ramp),
        pointer_token(route)
    );
    match group {
        None | Some("default") => format!("{base}/default"),
        Some(g) => format!("{base}/overrides/{}", pointer_token(g)),
    }
}

#[cfg(test)]
mod schedule_path_tests {
    use super::schedule_path;

    #[test]
    fn the_default_schedule_and_a_group_override_have_different_paths() {
        assert_eq!(
            schedule_path("main", "warming", None),
            "/ramps/main/routes/name=warming/warmup/schedule/default"
        );
        assert_eq!(
            schedule_path("main", "warming", Some("default")),
            "/ramps/main/routes/name=warming/warmup/schedule/default"
        );
        assert_eq!(
            schedule_path("main", "warming", Some("bigmail")),
            "/ramps/main/routes/name=warming/warmup/schedule/overrides/bigmail"
        );
    }
}
