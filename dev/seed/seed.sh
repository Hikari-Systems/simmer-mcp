#!/bin/sh
# Dev identities (email + password) and the e2e OAuth client. Idempotent: an
# identity that exists is left alone; the client is PUT (created or replaced).
set -eu
PW="${DEV_USER_PASSWORD:-simmer-dev-password}"

identity() {
  code=$(curl -s -o /tmp/out -w '%{http_code}' -X POST http://kratos:4434/admin/identities \
    -H 'Content-Type: application/json' \
    -d '{"schema_id":"user_v0","traits":{"email":"'"$1"'","name":"'"$2"'"},
         "credentials":{"password":{"config":{"password":"'"$PW"'"}}},
         "verifiable_addresses":[{"value":"'"$1"'","verified":true,"via":"email","status":"completed"}]}')
  case "$code" in
    201) echo "identity $1 created" ;;
    409) echo "identity $1 exists" ;;
    *) echo "identity $1: HTTP $code"; cat /tmp/out; exit 1 ;;
  esac
}

identity rw@simmer.test "Read-write user"
identity ro@simmer.test "Read-only user"
identity outsider@simmer.test "Not on either list"
# tests/stack.rs resets this one's password through recovery on every run.
identity recover@simmer.test "Recovery test user"

# A confidential client for the e2e tests and curl: skip_consent, so the
# controller accepts consent without the page.
client='{"client_id":"simmer-mcp-e2e","client_secret":"e2e-client-secret",
  "client_name":"simmer-mcp e2e",
  "grant_types":["authorization_code","refresh_token"],"response_types":["code"],
  "scope":"openid offline_access email profile mcp:read mcp:write",
  "audience":["https://mcp.lvh.me:18080/mcp"],
  "redirect_uris":["http://127.0.0.1:9/callback"],
  "token_endpoint_auth_method":"client_secret_post","skip_consent":true}'
code=$(curl -s -o /tmp/out -w '%{http_code}' -X PUT http://hydra:4445/admin/clients/simmer-mcp-e2e \
  -H 'Content-Type: application/json' -d "$client")
if [ "$code" = "404" ]; then
  code=$(curl -s -o /tmp/out -w '%{http_code}' -X POST http://hydra:4445/admin/clients \
    -H 'Content-Type: application/json' -d "$client")
fi
case "$code" in
  200|201) echo "client simmer-mcp-e2e ready" ;;
  *) echo "client: HTTP $code"; cat /tmp/out; exit 1 ;;
esac
