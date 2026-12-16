# Decisions — simmer-mcp

Numbered M-nnn so they never collide with Simmer's D-nnn.

## M-001 — Access: two email lists, intersected with two scopes

Asked for directly: `readWriteEmails` and `readOnlyEmails`, scopes `mcp:read` and
`mcp:write`, everyone else 403.

- **What a caller may do is the lesser of their list and their token.**
- **A read-write person holding a read token gets `insufficient_scope` with a step-up
  challenge.** Re-authorising helps them.
- **A read-only person gets a plain 403 `read_only`.** No re-authorisation would
  help, and a step-up hint would only send them round a login loop.
- **The refusal happens at the HTTP layer, before rmcp.** So initialize and
  tools/list are refused too, not only tool calls.
- **Tools check again.** That is the second check, so no tool relies on the gate
  alone.
- **An address on both lists is read-write**, with a startup warning.
- **Emails compare trimmed and case-insensitively.**

**Registration is open in the dev stack, so login requires a verified address**
(Kratos' `require_verified_address` hook, added with registration on 2026-12-15).
Without it, anyone could register an address that is on `readWriteEmails` but has
no account yet, and get write access. The seeded identities are created verified.

**Not required: `email_verified`** (the claim, as opposed to the Kratos hook above). hs-login-controller puts no
`email_verified` claim in the token, and hs-utils' profile leaves it unset. The
email comes from the Kratos identity, and the lists name Kratos identities. In
this stack registration is closed and identities are created verified. A
deployment whose Kratos allows open registration with unverified addresses
should turn on Kratos' `require_verified_address` login hook, rather than this
server re-reading the identity on every request.

## M-002 — `oidc.audience` is the canonical URL, checked at startup

It is used three ways:

- the protected-resource id (RFC 9728);
- the `resource`/`audience` a client asks for;
- the required `aud`.

A near-miss, such as a trailing slash or an uppercase host, would make every
token fail `aud` with an unhelpful 401. So the URL is refused at startup
instead.

## M-003 — The login page is served by simmer-mcp; email and password only

Asked for: Kratos, Hydra and hs-login-controller, with a login UI served from
the MCP server, email and password only.

- **The page is one static HTML file.** It drives Kratos' browser login flow and
  the controller's login, consent and logout endpoints from the browser.
- **It holds no state and no session.** So this server stays in the MCP-server
  archetype (static assets, no login of its own) rather than becoming a
  controller.
- **It is served on the auth host**, so the Kratos cookie is same-origin with the
  controller that reads it.

**Password recovery (added 2026-12-15, asked for):** Kratos' `code` method,
recovery only (`passwordless_enabled: false`), mailed to `mailpit-auth`. A
recovered user sets the new password on Kratos' settings flow (`/settings`).
The page draws recovery and settings from each flow's own `ui.nodes`, because
those flows change shape as they go. Sign-in stays a fixed email-and-password
form. Kratos needs `serve --watch-courier` to send anything. The dev config
turns off the Have I Been Pwned check, so a dev password never causes an
outbound call.

## M-004 — One Caddy, two names, both on lvh.me

- `auth.lvh.me:18080` serves the issuer, Kratos, the controller and the page.
- `mcp.lvh.me:18080` serves the MCP server.

Both resolve to 127.0.0.1 on the host. Inside the compose network they are
network aliases of the Caddy container, so a container can use the same public
URLs a browser does. The one exception is JWKS: it is fetched from `hydra:4444`
directly (`oidc.jwksUri`).

**Both are HTTPS** (2026-12-15), from Caddy's local CA (`tls internal`). Claude
Code's MCP client refuses to send an OAuth token request over plain HTTP to any
host but `localhost`, `127.0.0.1` or `::1`, so with `http://auth.lvh.me` the browser
half of a sign-in succeeded and the token exchange was never sent. Renaming the
host to `localhost` was not an option: inside a container, `localhost` is the
container. Caddy runs as the host user and writes its CA into `dev/caddy-data`
(git-ignored); the `caddy-ca` service copies `root.crt` out readable, and it is
what `NODE_EXTRA_CA_CERTS`, the e2e tests and simmer-mcp's `SSL_CERT_FILE` trust.
hs-login-controller's reqwest trusts only compiled-in roots, so its DCR proxy
forwards to `http://hydra:4444` inside the network instead.

**Caddy turns RFC 8707 `resource` into Ory's `audience`** on `/oauth2/auth`, as
hs-backend-spot's `sites/013-sso.conf` does in front of production Hydra. Hydra
ignores `resource`, which is all Claude Code sends, so its tokens came back with no
audience and simmer-mcp refused them (`InvalidAudience`). The e2e sign-in sends
`resource`, not `audience`, so the suite takes the path real clients take.

## M-005 — Restarts are followed to their outcome

A write that restarts Simmer gets `202`, and Simmer's ports then close. The
tool polls `GET /config?format=json` until the reported generation is running.

- **Back-off** runs from 250 ms up to 2 s.
- **It gives up after `simmer.restartTimeoutSeconds`.** It then tells the model
  to read the state, not to retry, because the write has already happened.

The polls are DEBUG spans. hs-utils still logs each refused connection during
the gap at ERROR (`http.client failed`), which is noise in this one place; it
would need a TraceOptions setting in hs-utils to quieten it.

## M-006 — Simmer's §9.3 mutations record `X-Simmer-Comment`

The configuration endpoints already recorded the comment; the mutations did not.
This was added in Simmer (commit 370cd1e) so that a pause or an allowance names
the person who made it, as a config write does.

## M-007 — A stdio transport, for one person on one machine

`server.transport: stdio` serves MCP on stdin/stdout to the client that started
the process, typically `ssh <simmer host> docker run -i … hikarisystems/simmer-mcp`
from Claude Code. It exists because a Simmer's admin port is usually bound to
localhost, and running the container next to Simmer reaches it with no tunnel,
no public URL and no identity stack.

- **No OIDC.** Whoever can start the process is the caller, so access is
  configuration: `access.stdioGrant` (`read` by default, or `write`) and
  `access.stdioActor`, the name Simmer's audit line records (`by:<actor>`). The
  same `Caller` type carries it, so `tools/list` hides the write tools from a
  read grant and each write tool refuses one, exactly as over HTTP.
- **Logs go to stderr.** stdout is the protocol, and hs-utils' `otel::init`
  writes to stdout, so stdio installs its own `tracing-subscriber` fmt layer on
  stderr and exports no OTel. `tests/stdio.rs` asserts every stdout line is
  JSON-RPC.
- **`healthcheck` passes** when `server__transport=stdio`: there is no port, and
  the process lives as long as its client.

## Not done

- **Claude Code's own login through DCR is not exercised by the tests.**
  hs-login-controller's DCR proxy (`/api/dcr/register`) is the path, as for the
  other Hikari MCP servers, but no automated test drives it. The e2e tests use a
  hand-registered confidential client.
- **The controller's published `:develop` image is older than its OpenTelemetry.**
  It dates from 2026-05-17. The stack therefore builds the controller from
  `${LOGIN_CONTROLLER_SRC:-../hs-login-controller}`, as it builds Simmer, and
  Jaeger shows its `oauth.login` and `oauth.consent` flow spans.
