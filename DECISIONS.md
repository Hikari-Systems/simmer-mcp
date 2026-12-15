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

**Not required: `email_verified`.** hs-login-controller puts no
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

## Not done

- **Claude Code's own login through DCR is not exercised by the tests.**
  hs-login-controller's DCR proxy (`/api/dcr/register`) is the path, as for the
  other Hikari MCP servers, but no automated test drives it. The e2e tests use a
  hand-registered confidential client.
- **The controller's published `:develop` image is older than its OpenTelemetry.**
  It dates from 2026-05-17. The stack therefore builds the controller from
  `${LOGIN_CONTROLLER_SRC:-../hs-login-controller}`, as it builds Simmer, and
  Jaeger shows its `oauth.login` and `oauth.consent` flow spans.
