# simmer-mcp

<!-- current-version: source of truth for the release number. Keep in sync with the git tag, DOCKERHUB.md, and Cargo.toml; enforced by the release CI. -->
**Current version: `v0.2.0`** ([all releases](https://github.com/Hikari-Systems/simmer-mcp/releases))

An MCP server for managing one [Simmer](https://github.com/Hikari-Systems/simmer) — the SMTP relay that warms up
a new sending domain. Through it an MCP client (Claude Code, Claude Desktop, …)
can read Simmer's configuration, change it, restart Simmer onto the change and
see the outcome, and use Simmer's live controls: pause, today's allowance,
graduate, quota reset, and the routing dry run.

It talks to Simmer's admin API (SPEC §9 and §9.7) with one named bearer token,
and puts each person's email on every call (`X-Simmer-Comment: by:<email>`) so
Simmer's audit line says who did it.

## Two transports

- **HTTP** (the default): streamable HTTP at `/mcp`, behind OIDC, for many
  people. The rest of this README is about it.
- **stdio** (`server.transport: stdio`): for one person. The MCP client starts
  the process and talks to it on stdin/stdout; there is no OIDC. What it may do
  is `access.stdioGrant` (`read`, the default, or `write`), and Simmer's audit
  line names `access.stdioActor`. Logs go to stderr. Run it where Simmer's
  admin port is reachable — for an admin port bound to localhost, on the Simmer
  host over SSH (`ssh -T <host> docker run -i --network host …`; DOCKERHUB.md
  has the whole command). DECISIONS.md M-007.

## Who may use it

Every request needs an OIDC access token whose `aud` is this server's canonical
URL (`oidc.audience`). Then:

| On the list | Token scopes | Read tools | Write tools |
|---|---|---|---|
| `readWriteEmails` | `mcp:write` | yes | yes |
| `readWriteEmails` | `mcp:read` only | yes | 403 `insufficient_scope` (re-authorise) |
| `readOnlyEmails` | either | yes | 403 `read_only`, and never listed |
| neither | any | 403 | 403 |

No token or a bad one is 401, with `WWW-Authenticate` pointing at
`/.well-known/oauth-protected-resource/mcp`, which is how an MCP client finds
the authorization server and starts the login.

## Tools

| | |
|---|---|
| Who and what | `simmer_whoami`, `simmer_health` |
| Configuration | `simmer_get_config`, `simmer_get_config_section`, `simmer_validate_config` (read); `simmer_patch_config`, `simmer_replace_config`, `simmer_restore_previous_config`, `simmer_set_route_schedule`, `simmer_reload` (write) |
| Live state | `simmer_list_ramps`, `simmer_get_ramp`, `simmer_list_routes`, `simmer_get_route`, `simmer_list_ramp_groups`, `simmer_get_ramp_group`, `simmer_get_quota` |
| Live controls | `simmer_pause_route`, `simmer_resume_route`, `simmer_graduate_route`, `simmer_set_allowance`, `simmer_reset_quota` (write) |
| Verification | `simmer_dry_run` |

A write that restarts Simmer waits through the restart — every Simmer port is
closed for a few seconds while it drains — and answers with the outcome:
`applied`, `rejected` or `failed_rolled_back`. The server's instructions
(`src/instructions.rs`) tell the model to validate first, show the diff and
warnings, and never to write a literal secret.

## Configuration

`config.json`, overlaid by `/sandbox/config.json` and `a__b` environment
variables, with `[SECRET]:/path` for secrets (hs-utils' loader).

```json
{
  "simmer": { "url": "http://simmer:8080", "token": "[SECRET]:/run/secrets/simmer-mcp-token" },
  "oidc": {
    "issuer": "https://auth.example.com/",
    "audience": "https://simmer-mcp.example.com/mcp",
    "jwksUri": "",
    "kratosAdminUrl": "http://kratos:4434"
  },
  "access": {
    "readWriteEmails": ["rick@example.com"],
    "readOnlyEmails": ["oncall@example.com"]
  }
}
```

- `simmer.token` is one of Simmer's `admin.tokens`, by convention named `mcp`.
  Simmer needs `admin.config_writable: true` for the configuration writes.
- `oidc.audience` must be exactly the URL clients connect to: lowercase scheme
  and host, no trailing slash, no query or fragment. It is checked at startup.
  The authorization server must issue tokens with it in `aud` (with Hydra: the
  client's audience; hs-login-controller's DCR proxy adds it from
  `mcp.auth.allowedAudiences`).
- The lists are read at startup. Both empty refuses everyone.

## The development stack

```sh
docker compose up -d --build       # builds ../simmer too (SIMMER_SRC to change)
cargo test --test stack -- --ignored --test-threads=1
```

| | |
|---|---|
| MCP server | https://mcp.lvh.me:18080/mcp |
| Login page | https://auth.lvh.me:18080/ |
| Mailpit, warming route | http://127.0.0.1:18025 |
| Mailpit, overflow route | http://127.0.0.1:18026 |
| Mailpit, Kratos' mail | http://127.0.0.1:18027 (password recovery codes) |
| Jaeger | http://127.0.0.1:26686 |
| Simmer SMTP | 127.0.0.1:12525 (no AUTH; `MAIL FROM` at `app.example` ramps) |
| Simmer admin | http://127.0.0.1:18088 (bearer `dev-simmer-mcp-token`) |

Users, password `simmer-dev-password`: `rw@simmer.test` (read-write),
`ro@simmer.test` (read-only), `outsider@simmer.test` (neither), and
`recover@simmer.test`, whose password the e2e suite resets on every run.
"Forgot your password?" on the login page mails a code to the auth Mailpit;
after the code, Kratos asks for a new password on `/settings`.

"Create an account" registers a new address. Kratos mails a verification code to the
auth Mailpit, and the account can't sign in until the code is entered: the access
lists are email addresses, so an address has to be proven before it counts. A new
account is on neither list, so the MCP server refuses it (403) until its address is
added. Do that in `local.env` (copy `local.env.example`; git-ignored), not in
`dev/simmer-mcp/config.json`, so your address is never committed, then
`docker compose up -d simmer-mcp`.

To connect Claude Code: both names are HTTPS from Caddy's own local CA, which
Claude Code has to trust. It refuses to send an OAuth token request over plain
HTTP to anything but `localhost`, so this is not optional. Start Claude Code with

```sh
NODE_EXTRA_CA_CERTS=$PWD/dev/caddy-data/root.crt claude
```

(the file exists once the stack is up), add the server with
`claude mcp add --transport http simmer https://mcp.lvh.me:18080/mcp`, and sign in
when it opens the browser. A browser warns about the certificate until you import
the same `root.crt`; `curl` needs `--cacert dev/caddy-data/root.crt`.

The demo Simmer sends mail from `app.example` down the chain `[warming, overflow]`,
and each delivered message carries `X-Simmer-Route`. So a change made through the
MCP shows up as a change in which Mailpit receives the next messages, and the reload
shows up in Jaeger as a `simmer.config.reload` span carrying the new
`config.sha256` and `config.changed`. `tests/stack.rs` does exactly that, for:

- a pause, then a resume;
- a capped allowance;
- a config patch with a reload, then `restore-previous`;
- an invalid patch;
- a literal secret.

## Images

| | |
|---|---|
| Docker Hub | `hikarisystems/simmer-mcp:<version>`, `:latest` (releases) |
| GHCR | `ghcr.io/hikari-systems/simmer-mcp:<version>` (releases); `:<sha>`, `:<branch>`, `:latest` from `main` (every push) |

linux/amd64 and linux/arm64. `DOCKERHUB.md` is the Docker Hub overview, synced on every
push to `main`. To release: bump `version` in `Cargo.toml` and the "Current version"
line here and in `DOCKERHUB.md`, merge to `main`, then push an annotated tag
`git tag -a vX.Y.Z -m "…"`; `release.yml` checks the three agree, waits for
`build.yml`'s image of that commit and promotes it.

## Development

```sh
cargo test                          # unit tests + architecture guards
cargo test --test architecture      # layering, twelve-factor, observability
cargo clippy --all-targets -- -D warnings
```

See CLAUDE.md for the rules and DECISIONS.md for why things are the way they are.
