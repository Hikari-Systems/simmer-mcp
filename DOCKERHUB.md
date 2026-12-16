# simmer-mcp

An MCP server for managing a [Simmer](https://hub.docker.com/r/hikarisystems/simmer),
the SMTP relay that warms up a new sending domain.

<!-- current-version: source of truth for the release number. Keep in sync with the git tag, README.md, and Cargo.toml; enforced by the release CI. -->
**Current version: `v0.2.0`** ([all releases](https://github.com/Hikari-Systems/simmer-mcp/releases))

Connect an MCP client such as Claude Code or Claude Desktop, and it can:

- read Simmer's configuration and its live state: routes, today's allowance and usage per mailbox group;
- validate a change and show its diff and warnings, then apply it. Simmer restarts onto the new file, and the tool reports whether it was applied, rejected or rolled back;
- pause and resume a route, change today's allowance, graduate a route, and reset a day's quota;
- dry-run where a message would go, through Simmer's real routing engine.

Over HTTP, every person signs in with OIDC, and each call to Simmer carries that
person's email, so Simmer's audit log says who made each change. Over stdio, for one
person on one machine, it needs no identity stack at all.

📖 **[Source and full documentation](https://github.com/Hikari-Systems/simmer-mcp)**

## Run it

```sh
docker run -d -p 3000:3000 \
  -v $PWD/config.json:/sandbox/config.json:ro \
  -e simmer__token=<a Simmer admin token> \
  hikarisystems/simmer-mcp:latest
```

MCP is served at `/mcp` on port 3000, over streamable HTTP. Put it behind TLS at the URL
you set as `oidc.audience`. MCP clients refuse to send OAuth tokens over plain HTTP
anywhere except `localhost`.

## Configure it

`/sandbox/config.json` is laid over the image's defaults. Any value can also be set
with an `a__b` environment variable (`simmer__token`, `access__readWriteEmails`), or
read from a file with `"[SECRET]:/run/secrets/<name>"`.

```json
{
  "simmer": { "url": "http://simmer:8080", "token": "[SECRET]:/run/secrets/simmer-mcp-token" },
  "oidc": {
    "issuer": "https://auth.example.com/",
    "audience": "https://simmer-mcp.example.com/mcp"
  },
  "access": {
    "readWriteEmails": ["admin@example.com"],
    "readOnlyEmails": ["oncall@example.com"]
  }
}
```

| Key | |
|---|---|
| `simmer.url` | Simmer's admin port. One Simmer per simmer-mcp. |
| `simmer.token` | One of Simmer's `admin.tokens`, by convention named `mcp`. Configuration writes also need `admin.config_writable: true` in Simmer. |
| `oidc.issuer` | Your authorization server. It must issue JWT access tokens. |
| `oidc.audience` | This server's public URL, exactly: lowercase scheme and host, no trailing slash. Tokens must carry it in `aud`. |
| `oidc.jwksUri` | Optional. Where to fetch signing keys, when the issuer's public name doesn't resolve from the container. |
| `access.readWriteEmails` | May use every tool. A list or a comma-separated string. |
| `access.readOnlyEmails` | May use the read tools only. |
| `otel.*` | OpenTelemetry export: `otel.enabled`, `otel.endpoint` and `otel.serviceName`. |

Anyone on neither list is refused (403), and so is everyone when both lists are empty.
Write tools also need the `mcp:write` scope. A token with only `mcp:read` gets
`insufficient_scope`, so the client can ask the user to grant more.

**Authorization servers:** the server advertises itself as an OAuth protected resource
(RFC 9728) at `/.well-known/oauth-protected-resource/mcp`, which is how MCP clients find
the login. Clients send `resource=<oidc.audience>` (RFC 8707). Ory Hydra ignores that
parameter, so in front of Hydra, rewrite `resource` to `audience` on `/oauth2/auth`.
Otherwise tokens arrive with no `aud` and are refused.

## Run it over stdio

For one person, with no identity stack: the MCP client starts the container and
talks to it on stdin/stdout. Run it where it can reach Simmer's admin port, for
example on the Simmer host itself, over SSH, from Claude Code:

```sh
claude mcp add simmer -s user -- ssh -T <simmer host> \
  docker run -i --rm --network host --no-healthcheck \
    -e server__transport=stdio -e simmer__url=http://127.0.0.1:8080 \
    -e simmer__token -e access__stdioGrant=write -e access__stdioActor=<your name> \
    hikarisystems/simmer-mcp:latest
```

`-e simmer__token` with no value passes the variable through from the shell
that runs `docker`, so the token never appears on a command line.

| Key | |
|---|---|
| `server.transport` | `stdio`. The default, `http`, is the OIDC server above. |
| `access.stdioGrant` | `read` (the default: write tools are not listed) or `write`. |
| `access.stdioActor` | The name Simmer's audit log records for each change (`by:<actor>`). Default `stdio`. |

Logs go to stderr; stdout carries only MCP. No OIDC settings are needed.

## Tags

- `latest`, `vX.Y.Z`: releases.
- Builds of every commit are on `ghcr.io/hikari-systems/simmer-mcp`.
- Both platforms: linux/amd64 and linux/arm64.

The container runs as `nobody`, and its health check is `/app/simmer-mcp healthcheck`.

Apache-2.0.
