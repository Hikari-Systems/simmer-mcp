# CLAUDE.md — simmer-mcp

An MCP server over **one** Simmer's admin API (`../simmer`, SPEC §9 and §9.7).
Archetype: **MCP server** (hs-rust-archunit). It is a thin adapter: Simmer is
the authority on what is valid, what is running and what happened.

## Rules that will bite

1. **Access is two lists intersected with two scopes, decided in one place**
   (`src/access.rs`, pure). The HTTP gate in `main.rs` refuses before rmcp sees
   the request (403 on everything for a refusal; 403 `insufficient_scope` with a
   step-up challenge only when re-authorising could help). The tools check
   again. `tools/list` shows only what the caller may call. Never let a tool
   decide access on its own terms.
2. **"Write" means "no `readOnlyHint: true`".** The gate's list of write tools is
   computed from the annotations (`SimmerMcp::write_tool_names`); a unit test pins
   the set. A new tool without the hint is a write tool.
3. **Every Simmer call names the person** (`X-Simmer-Comment: by:<email>`). The
   token is shared; the comment is the only thing that says who.
4. **A restart is followed, not fired and forgotten.** A `202 restart initiated`
   is polled through to `GET /config?format=json`'s outcome. Never retry a write
   whose restart timed out; read the state.
5. **Never handle a secret.** Simmer refuses literal secrets (400) and withholds a
   file that holds one; this server never works around that, never logs a token,
   and logs only the email of a refused caller.
6. **Simmer is the validator.** Do not re-implement §4.2 here: send it to
   `/config/validate` and report what Simmer says.

## Build and test

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo test --test architecture
docker compose up -d --build
cargo test --test stack -- --ignored --test-threads=1   # the e2e suite
```

The Docker build runs the architecture guards; a violation fails the image.

## Architecture guards

```text
main.rs (root: transport, OIDC, access gate, login page)
  ├─► config.rs ─► access.rs
  └─► tools/** ─► clients/** ─► error, access, instructions
```

- Crate confinement:
  - rmcp and schemars only in tools and main;
  - reqwest only in clients;
  - axum, tower-http and tokio-util only in main;
  - http only in main and tools (to read rmcp's request `Parts`);
  - tokio only in main and the adapter (the restart poll's sleep);
  - hs-utils only in main, config and the adapter.
- Twelve-factor:
  - env only in config and main;
  - no hard-coded URLs;
  - no database or cache crates;
  - no filesystem writes;
  - file reads only in config;
  - no mutable statics;
  - only main binds a port;
  - graceful shutdown with an OTel flush;
  - logs via tracing.
- Observability:
  - OTel is initialised in main;
  - inbound requests are traced;
  - outbound calls use the traced send;
  - every `#[tool]` is an `mcp.tool` span.

If a change trips a guard, fix the design, not the test. Loosening a rule is a
deliberate, reviewed decision.

## Key files

```
src/main.rs            composition root; access_gate; the login page routes
src/access.rs          the lists x scopes decision (pure, tested)
src/config.rs          AppConfig; oidc.audience canonical-URL check
src/clients/simmer.rs  Simmer admin API; X-Simmer-Comment; wait_for_generation
src/tools/mod.rs       every tool; list_tools filtering; write_tool_names
src/instructions.rs    what the model is told
static/auth.html       login (Kratos password), consent and logout page
tests/architecture.rs  the guards
tests/stack.rs         e2e against the compose stack (--ignored)
dev/                   Kratos, Hydra, Caddy, collector, login-controller, demo Simmer
```
