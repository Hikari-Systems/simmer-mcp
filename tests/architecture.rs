//! Architecture guards, enforced with ArchUnitRust (`archunit`).
//!
//! These tests pin down the shape described in CLAUDE.md: an MCP server over
//! one backend (Simmer's admin API), with one composition root (`main.rs`:
//! transport, OIDC, the access gate, the login page), config read only there,
//! one adapter, one MCP tool layer, and a small framework-free foundation.
//! They also cover the twelve-factor properties (config from the environment,
//! stateless processes, port binding, graceful shutdown, logs via `tracing`).
//!
//! Layers (arrows point in the allowed dependency direction):
//!
//! ```text
//!   main.rs (composition root: may wire anything)
//!      │
//!      ├──► config.rs ──────────────────────► access.rs
//!      └──► tools/** ──► clients/** ──► error, access, instructions
//!                 └──────────────────────►
//! ```
//!
//! Archetype: MCP server (hs-rust-archunit), with two documented exceptions —
//! `http` in the tool layer (only to read rmcp's request `Parts`, where the
//! access gate leaves the caller), and `tokio` in the adapter (the sleep
//! between polls while Simmer restarts).
//!
//! A selector that matches no files fails its rule, so renaming or moving a
//! module surfaces here instead of silently disabling a guard.

use archunit::{FileInfo, ImportKind, assert_passes, pattern, project_files, project_layers};

/// Production source of a file: drop comment lines (`//`, `///`, `//!`) and
/// everything from the first `#[cfg(test)]` onwards.
fn production_source(file: &FileInfo) -> String {
    // Cut at the first INLINE test module (`#[cfg(test)]` then `mod x {`). A
    // `#[cfg(test)] mod x;` declaration (tests in their own file) must NOT cut the
    // file, or everything after it would escape every scan.
    let c = &file.content;
    let mut cut = c.len();
    let mut from = 0;
    while let Some(i) = c[from..].find("#[cfg(test)]") {
        let at = from + i;
        let rest = c[at + "#[cfg(test)]".len()..].trim_start();
        let decl = rest.lines().next().unwrap_or("");
        if decl.trim_start_matches("pub ").starts_with("mod ") && decl.trim_end().ends_with('{') {
            cut = at;
            break;
        }
        from = at + 1;
    }
    c[..cut]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Like `contains_none`, but a needle only matches at a path boundary: the char
/// before it is not part of an identifier. So `fs::read` matches `fs::read(` and
/// `tokio::fs::read`, but not `notif_prefs::read_all`.
fn contains_no_path(file: &FileInfo, needles: &[&str]) -> bool {
    let src = production_source(file);
    needles.iter().all(|n| {
        src.match_indices(n).all(|(i, _)| {
            src[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    })
}

fn contains_none(file: &FileInfo, needles: &[&str]) -> bool {
    let src = production_source(file);
    needles.iter().all(|n| !src.contains(n))
}

const FOUNDATION: [&str; 3] = ["src/error.rs", "src/access.rs", "src/instructions.rs"];
const ADAPTERS: [&str; 2] = ["src/clients/mod.rs", "src/clients/simmer.rs"];

// ─── A. Layering ──────────────────────────────────────────────────────────────
mod layering {
    use super::*;

    /// The core layering policy. The tool layer may use adapters and
    /// foundation. Adapters may use only foundation. Foundation and config are
    /// leaves. `main.rs`/`lib.rs` are deliberately in no layer: the composition
    /// root may wire anything.
    #[test]
    fn layers_follow_the_declared_direction() {
        let mut arch = project_layers();
        for f in FOUNDATION {
            arch = arch.layer("foundation").defined_by(f);
        }
        for f in ADAPTERS {
            arch = arch.layer("adapters").defined_by(f);
        }
        let rule = arch
            .layer("tools")
            .defined_by("src/tools/**")
            .layer("config")
            .defined_by("src/config.rs")
            .where_layer("foundation")
            .may_only_depend_on_layers(&[])
            .where_layer("adapters")
            .may_only_depend_on_layers(&["foundation"])
            .where_layer("tools")
            .may_only_depend_on_layers(&["adapters", "foundation"])
            .where_layer("config")
            .may_only_depend_on_layers(&["foundation"]);
        assert_passes!(rule);
    }

    /// 12-factor III/IV: config is read once at the composition root, and
    /// clients get plain URL/key values injected. No library module may reach
    /// into `AppConfig` itself.
    #[test]
    fn only_the_composition_root_reads_config() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all(["src/main.rs", "src/lib.rs", "src/config.rs"]))
            .should_not()
            .depend_on_files()
            .in_path("src/config.rs");
        assert_passes!(rule);
    }

    /// No dependency cycles anywhere in the crate. The `mod`/`pub use` edges
    /// from the `lib.rs` facade are structural, so they're excluded.
    #[test]
    fn no_dependency_cycles() {
        let rule = project_files()
            .in_path("src/**")
            .should()
            .have_no_cycles()
            .excluding_dependency_kinds([ImportKind::Mod, ImportKind::PubUse]);
        assert_passes!(rule);
    }
}

// ─── B. External-crate confinement ──────────────────────────────────────────────
mod crates {
    use super::*;

    /// The HTTP *server* stack (axum, tower-http, tokio-util cancellation)
    /// belongs to the composition root only. Tools and adapters stay
    /// transport-agnostic.
    #[test]
    fn http_server_stack_confined_to_main() {
        let rule = project_files()
            .in_path(pattern("src/**").except("src/main.rs"))
            .should_not()
            .depend_on_external_modules()
            .matching("axum")
            .matching("tower_http")
            .matching("tokio_util");
        assert_passes!(rule);
    }

    /// `http` only where the request is: the root, and the tool layer, which
    /// reads the caller the access gate put in rmcp's request `Parts`.
    #[test]
    fn http_types_only_in_main_and_tools() {
        let rule = project_files()
            .in_path(
                pattern("src/**")
                    .except("src/main.rs")
                    .except_in_path("src/tools/**"),
            )
            .should_not()
            .depend_on_external_modules()
            .matching("http");
        assert_passes!(rule);
    }

    /// The tokio runtime belongs to the root; the adapter may only sleep
    /// between polls while Simmer restarts.
    #[test]
    fn tokio_only_in_main_and_the_adapter() {
        let rule = project_files()
            .in_path(
                pattern("src/**")
                    .except("src/main.rs")
                    .except("src/clients/simmer.rs"),
            )
            .should_not()
            .depend_on_external_modules()
            .matching("tokio");
        assert_passes!(rule);
    }

    /// The HTTP *client* lives in the backend adapters. `error.rs` may name
    /// `reqwest::Error` as an error source. The tool layer never makes raw
    /// HTTP calls.
    #[test]
    fn http_client_confined_to_adapters() {
        let rule = project_files()
            .in_path(pattern("src/**").except_in_path("src/clients/**"))
            .should_not()
            .depend_on_external_modules()
            .matching("reqwest");
        assert_passes!(rule);
    }

    /// The MCP protocol (rmcp, JSON schema generation) belongs to the tool
    /// layer and the server wiring. It must not leak into adapters or foundation.
    #[test]
    fn mcp_protocol_confined_to_tools_and_main() {
        let rule = project_files()
            .in_path(
                pattern("src/**")
                    .except("src/main.rs")
                    .except_in_path("src/tools/**"),
            )
            .should_not()
            .depend_on_external_modules()
            .matching("rmcp")
            .matching("schemars");
        assert_passes!(rule);
    }

    /// Foundation modules use only an explicit allowlist of crates. Adding a
    /// framework dependency here is a design change and should be reviewed.
    #[test]
    fn foundation_is_framework_free() {
        for f in FOUNDATION {
            let rule = project_files()
                .in_file(f)
                .should()
                .depend_on_external_modules()
                .matching("std")
                .matching("core")
                .matching("alloc")
                .matching("serde_json")
                .matching("thiserror");
            assert_passes!(rule);
        }
    }

    /// hs-utils (auth, config layering, OTel) is wired by main/config. The
    /// adapter uses it only for the traced send. Tools and foundation stay
    /// independent of it: identity reaches a tool only as an `access::Caller`.
    #[test]
    fn hs_utils_usage_is_bounded() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all([
                "src/main.rs",
                "src/config.rs",
                "src/clients/simmer.rs",
            ]))
            .should_not()
            .depend_on_external_modules()
            .matching("hs_utils");
        assert_passes!(rule);
    }
}

// ─── C. Twelve-factor and CLAUDE.md "don't do" rules ──────────────────────────
mod twelve_factor {
    use super::*;

    /// III Config: runtime environment access happens only in `config.rs`
    /// (layered config + `__` env overrides) and `main.rs` (the healthcheck
    /// port). Compile-time `env!("CARGO_PKG_VERSION")` is fine.
    #[test]
    fn env_access_only_in_config_and_main() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all(["src/config.rs", "src/main.rs"]))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_no_path(f, &["env::var", "env::vars", "env::var_os", "env::set_var"])
                },
                "read the process environment only in src/config.rs or src/main.rs",
            );
        assert_passes!(rule);
    }

    /// III/IV Config + backing services: backend locations come only from
    /// config, so adapters and tools contain no hard-coded URLs.
    #[test]
    fn no_hardcoded_backend_urls() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all([
                "src/main.rs",
                "src/config.rs",
                "src/lib.rs",
                "src/error.rs",
                "src/instructions.rs",
            ]))
            .should()
            .adhere_to(
                |f: &FileInfo| contains_none(f, &["\"http://", "\"https://"]),
                "not hard-code http(s) URLs: backend locations must come from config",
            );
        assert_passes!(rule);
    }

    /// IV/VI + CLAUDE.md: no database, and no in-process cache layer. The data
    /// services own all state; this service is a stateless proxy.
    #[test]
    fn no_database_or_cache_crates() {
        let rule = project_files()
            .in_path("src/**")
            .should_not()
            .depend_on_external_modules()
            .matching("sqlx")
            .matching("diesel")
            .matching("sea_orm")
            .matching("postgres")
            .matching("tokio_postgres")
            .matching("rusqlite")
            .matching("redis")
            .matching("mongodb")
            .matching("moka")
            .matching("lru")
            .matching("cached")
            .matching("lazy_static")
            .matching("once_cell");
        assert_passes!(rule);
    }

    /// VI Stateless processes: nothing writes to the local filesystem.
    #[test]
    fn no_filesystem_writes() {
        let rule = project_files().in_path("src/**").should().adhere_to(
            |f: &FileInfo| {
                contains_no_path(
                    f,
                    &[
                        "fs::write",
                        "File::create",
                        "OpenOptions",
                        "create_dir",
                        "fs::remove",
                        "fs::rename",
                    ],
                )
            },
            "not write to the local filesystem (processes must be stateless)",
        );
        assert_passes!(rule);
    }

    /// VI Stateless processes: filesystem reads only in config loading
    /// (`config.json` + `/sandbox/config.json` overlay).
    #[test]
    fn filesystem_reads_only_in_config() {
        let rule = project_files()
            .in_path(pattern("src/**").except("src/config.rs"))
            .should()
            .adhere_to(
                |f: &FileInfo| contains_no_path(f, &["std::fs", "fs::read", "File::open"]),
                "read files only in src/config.rs",
            );
        assert_passes!(rule);
    }

    /// VI Stateless processes: no shared mutable globals that could hold
    /// per-replica state (caches, session maps). A plain atomic counter used
    /// for log correlation is allowed.
    #[test]
    fn no_shared_mutable_globals() {
        let rule = project_files().in_path("src/**").should().adhere_to(
            |f: &FileInfo| {
                let src = production_source(f);
                if src.contains("static mut") || src.contains("thread_local!") {
                    return false;
                }
                !src.lines().any(|l| {
                    let l = l.trim_start();
                    let is_static = l.starts_with("static ") || l.starts_with("pub static ");
                    is_static
                        && ["Mutex", "RwLock", "OnceLock", "LazyLock", "HashMap", "RefCell"]
                            .iter()
                            .any(|t| l.contains(t))
                })
            },
            "not hold shared mutable global state (no static mut / thread_local! / static Mutex/RwLock/OnceLock/LazyLock/HashMap)",
        );
        assert_passes!(rule);
    }

    /// VII Port binding: only the composition root binds a listener.
    #[test]
    fn only_main_binds_a_port() {
        let rule = project_files()
            .in_path(pattern("src/**").except("src/main.rs"))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_none(f, &["TcpListener::bind", "axum::serve", "UdpSocket::bind"])
                },
                "bind network listeners only in src/main.rs",
            );
        assert_passes!(rule);
    }

    /// IX Disposability: the server drains on SIGINT and flushes telemetry
    /// before exit, so a fleet roll doesn't drop in-flight requests or spans.
    #[test]
    fn server_shuts_down_gracefully() {
        let rule = project_files().in_file("src/main.rs").should().adhere_to(
            |f: &FileInfo| {
                let src = production_source(f);
                // The OTel flush is either an explicit `otel_guard.shutdown()` or,
                // since hs-utils 0.37, dropping the guard inside the bounded
                // `flush_otel_and_exit` helper.
                src.contains("with_graceful_shutdown")
                    && (src.contains("otel_guard.shutdown()")
                        || src.contains("flush_otel_and_exit("))
            },
            "serve with graceful shutdown and flush the OTel guard before exit",
        );
        assert_passes!(rule);
    }

    /// XI Logs: library code logs through `tracing` (one event stream to
    /// stdout/OTel), not ad-hoc prints.
    #[test]
    fn logs_go_to_tracing_not_stdout() {
        let rule = project_files()
            .in_path(pattern("src/**").except("src/main.rs"))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_none(
                        f,
                        &["println!", "eprintln!", "print!(", "eprint!(", "dbg!("],
                    )
                },
                "log via tracing, not println!/eprintln!/dbg!",
            );
        assert_passes!(rule);
    }

    /// XI Logs: no logging backends that write log files. Logs are an event
    /// stream for the environment to collect.
    #[test]
    fn no_file_logging_crates() {
        let rule = project_files()
            .in_path("src/**")
            .should_not()
            .depend_on_external_modules()
            .matching("tracing_appender")
            .matching("log4rs")
            .matching("fern")
            .matching("simplelog")
            .matching("flexi_logger");
        assert_passes!(rule);
    }

    /// MCP server archetype: no sessions and no identity handling outside the
    /// composition root. Token verification and the access lists are applied
    /// in `main.rs`; tools see only an `access::Caller`.
    #[test]
    fn identity_is_handled_only_in_main() {
        let rule = project_files()
            .in_path(pattern("src/**").except("src/main.rs"))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_none(
                        f,
                        &[
                            "AuthExtension",
                            "JwtVerifier",
                            "auth_middleware",
                            "jsonwebtoken",
                        ],
                    )
                },
                "verify tokens and resolve identity only in src/main.rs",
            );
        assert_passes!(rule);
    }

    /// CLAUDE.md: every Simmer call names the person behind the shared token.
    /// The adapter sends `X-Simmer-Comment`; no write path goes around it.
    #[test]
    fn writes_carry_the_acting_person() {
        let rule = project_files()
            .in_file("src/clients/simmer.rs")
            .should()
            .adhere_to(
                |f: &FileInfo| production_source(f).contains("X-Simmer-Comment"),
                "send X-Simmer-Comment with every write",
            );
        assert_passes!(rule);
    }
}

// ─── Observability contract ──────────────────────────────────────────────
// OpenTelemetry emission is default, by-design behaviour: OTel is initialised at
// startup, every inbound request is a server span, every backend call is a
// client span carrying `traceparent`, spawned tasks keep their trace, and every
// MCP tool call is an `mcp.tool` span. Export is config (`otel__enabled`); the
// instrumentation is always compiled in. (hs-rust-archunit
// templates/observability_rules.rs)

/// For each function definition matched by `is_fn` in `src`, the attribute block
/// directly above it (attributes + doc comments, possibly multi-line). Returns
/// the signatures whose block does not satisfy `ok`.
#[allow(dead_code)] // not every archetype block uses every helper
fn fns_missing_attr(
    src: &str,
    is_fn: impl Fn(&str) -> bool,
    ok: impl Fn(&str) -> bool,
) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let mut missing = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if !is_fn(t) {
            continue;
        }
        // Walk up over the attribute block: stop at a blank line, or at the end of
        // the previous item (`}` / `;` / `{` on its own).
        let mut block = String::new();
        let mut j = i;
        while j > 0 {
            j -= 1;
            let p = lines[j].trim();
            if p.is_empty()
                || p == "}"
                || p.ends_with(';')
                || p.ends_with('{') && !p.starts_with("#[")
            {
                break;
            }
            block.insert_str(0, p);
            block.insert(0, '\n');
        }
        if !ok(&block) {
            missing.push(t.chars().take(90).collect());
        }
    }
    missing
}

#[allow(dead_code)] // not every archetype block uses every helper
fn is_pub_async_fn(t: &str) -> bool {
    t.starts_with("pub async fn ") || t.starts_with("pub(crate) async fn ")
}

/// An instrument attribute whose span name starts with `prefix`
/// (`#[tracing::instrument(..., name = "db.bid.insert", ...)]` or `#[instrument(...)]`).
#[allow(dead_code)] // not every archetype block uses every helper
fn has_named_span(block: &str, prefix: &str) -> bool {
    (block.contains("#[tracing::instrument(") || block.contains("#[instrument("))
        && block.contains(&format!("name = \"{prefix}"))
}

mod observability {
    use super::*;

    // The one backend adapter.
    const HTTP_OUT: &[&str] = &["src/clients/simmer.rs"];
    // No non-HTTP backends.
    const OTHER_OUT: &[&str] = &[];

    /// Observability: the composition root initialises the hs-utils OTel pipeline
    /// (subscriber + exporters) before building anything that emits spans.
    #[test]
    fn otel_initialised_at_startup() {
        let rule = project_files().in_file("src/main.rs").should().adhere_to(
            |f: &FileInfo| production_source(f).contains("otel::init("),
            "initialise OpenTelemetry at startup via hs_utils::otel::init",
        );
        assert_passes!(rule);
    }

    /// Observability: every inbound HTTP request gets a server span with the
    /// caller's trace context extracted (axum: `otel::axum_trace_layer()`,
    /// actix: `.wrap(hs_utils::otel::actix_trace())`).
    #[test]
    fn inbound_requests_are_traced() {
        let rule = project_files().in_file("src/main.rs").should().adhere_to(
            |f: &FileInfo| {
                let s = production_source(f);
                s.contains("axum_trace_layer()") || s.contains("actix_trace()")
            },
            "install hs_utils::otel::axum_trace_layer() / actix_trace() on the server",
        );
        assert_passes!(rule);
    }

    /// Observability: outbound HTTP goes through hs-utils' traced send
    /// (`.send_traced()`, `hs_utils::otel::send*`, `http_client::send*`), never a
    /// bare `RequestBuilder::send()`, so each call is a client span carrying
    /// `traceparent` and the next service continues this trace.
    #[test]
    fn outbound_http_is_traced() {
        for p in HTTP_OUT {
            let rule = project_files().in_path(*p).should().adhere_to(
                |f: &FileInfo| !production_source(f).contains(".send().await"),
                "send outbound requests with hs-utils traced send (.send_traced() / otel::send), not .send()",
            );
            assert_passes!(rule);
        }
    }

    /// Observability: non-HTTP backend calls (SMTP, AWS SDK, Bedrock, Redis,
    /// queues) are wrapped in a client span, so they show up in the trace with
    /// their duration and outcome.
    #[test]
    fn other_backend_calls_are_traced() {
        for p in OTHER_OUT {
            let rule = project_files().in_path(*p).should().adhere_to(
                // Either the file opens client spans itself, or EVERY pub async fn in it is
                // instrumented. A bare "contains instrument(" would let one unrelated span
                // satisfy the whole file, so it isn't accepted.
                |f: &FileInfo| {
                    let s = production_source(f);
                    s.contains("client_span(")
                        || s.contains("client_span_at(")
                        || (s.lines().any(|l| is_pub_async_fn(l.trim_start()))
                            && fns_missing_attr(&s, is_pub_async_fn, |b| {
                                b.contains("#[tracing::instrument(") || b.contains("#[instrument(")
                            })
                            .is_empty())
                },
                "wrap non-HTTP backend calls in hs_utils::telemetry::client_span(..), or instrument every pub async fn in the file",
            );
            assert_passes!(rule);
        }
    }

    /// Observability: spawned background work keeps its trace. Every file that
    /// calls `tokio::spawn(` / `tokio::task::spawn(` also instruments it
    /// (`.instrument(..)` / `.in_current_span()` on the spawned future), once per
    /// spawn. An `#[instrument]` attribute elsewhere in the file does NOT count: it
    /// would let any unrelated span satisfy a bare spawn.
    #[test]
    fn background_tasks_are_instrumented() {
        let rule = project_files().in_path("src/**").should().adhere_to(
            |f: &FileInfo| {
                let s = production_source(f);
                let spawns = s.matches("tokio::spawn(").count() + s.matches("task::spawn(").count();
                s.matches(".instrument(").count() + s.matches(".in_current_span()").count() >= spawns
            },
            "instrument spawned tasks (.instrument(span) / .in_current_span() on the spawned future)",
        );
        assert_passes!(rule);
    }

    /// Observability: config.json declares the OTel block with a service name, so
    /// the env overlay (`otel__enabled`, endpoint) only has to switch export on.
    #[test]
    fn otel_config_is_declared() {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.json"))
            .expect("config.json");
        let cfg: serde_json::Value = serde_json::from_str(&raw).expect("config.json parses");
        let otel = cfg.get("otel").expect("config.json has an `otel` block");
        assert!(
            otel.get("serviceName")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "config.json otel.serviceName must be set"
        );
    }

    // ---- mcp_server ----
    /// Observability (MCP): every `#[tool]` call is one `mcp.tool` span, parent of
    /// its backend client spans.
    #[test]
    fn every_tool_call_is_a_span() {
        let rule = project_files().in_path("src/tools/**").should().adhere_to(
            |f: &FileInfo| {
                let s = production_source(f);
                s.matches("#[tool(").count() == s.matches("name = \"mcp.tool\"").count()
            },
            "give every #[tool] method a #[tracing::instrument(name = \"mcp.tool\", ...)] span",
        );
        assert_passes!(rule);
    }
}
