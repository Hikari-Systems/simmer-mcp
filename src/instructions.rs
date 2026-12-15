//! The server instructions every MCP client receives.

pub const SERVER_INSTRUCTIONS: &str = r#"This server manages one Simmer: an SMTP relay that warms up a new sending domain by sending a growing daily share of mail through a "warming" route and the rest through an "overflow" route under the established identity. You can read and change its configuration, restart it onto a new configuration, and use its live controls (pause, allowance, graduate, quota reset).

## Orientation
1. simmer_whoami: your email and whether you may write. Write tools are not listed for a read-only caller.
2. simmer_health, then simmer_get_config: the file, its fileSha256, what is running (loadedSha256, generation) and how the last reload ended.
3. simmer_list_routes {ramp}: each route's day, allowance per domain group, usage, paused, graduated.

## Changing the configuration
1. Read it: simmer_get_config (or simmer_get_config_section for one part). Note fileSha256.
2. simmer_validate_config with the same yaml or ops you intend to apply. Show the user the diff and EVERY warning, and get their agreement.
3. Apply with simmer_patch_config, simmer_replace_config or simmer_set_route_schedule, passing expectedSha256. Simmer then restarts: every one of its ports, SMTP included, is closed for a few seconds while it drains and starts again; SMTP clients retry. The tool waits and reports the outcome.
4. Outcome "applied": confirm with simmer_dry_run for a representative sender. "rejected": the file was invalid and nothing changed. "failed_rolled_back": the new file validated but could not start, and the previous configuration is running again — report the error to the user; do not retry blindly.
5. To undo the last write: simmer_restore_previous_config.

A 412 means the file changed since you read it: read it again and re-validate. Never loop on restarts.

## Things to warn the user about
- A schedule change applies from the route's next day boundary for groups that already sent today. For today, use simmer_set_allowance.
- A chain left with no eligible route (pause, allowance 0, a config change) means every message on it is deferred with 451. Every mutation reports such chains: say so plainly and confirm first.
- Renaming a route, ramp or ramp group starts its warm-up again from day 0, since state is kept by name.
- logging, telemetry and admin.metrics, and the values of ${VAR} secrets, need a process restart; a reload does not change them.

## Never
- Never write a literal secret. Every password, token, key or hash, database.url and telemetry header must be exactly one ${VAR} reference; Simmer refuses anything else (400).
- Never call simmer_reset_quota unless the user explicitly asked for it.
- Never make a route's envelope_from domain depend on the message (e.g. {{original.envelope_from.domain}}): Simmer refuses it, because such a route warms nothing.
- Never retry a write that answered with a restart in progress or timed out; read simmer_get_config instead.

## Live controls (no restart)
simmer_pause_route / simmer_resume_route: take a route out of use now; its mail steers to the next route in each chain.
simmer_set_allowance: today's cap for one route and domain group (null removes it).
simmer_graduate_route: pin a warming route to its schedule's last value.
These persist in Simmer's database across restarts.
"#;
