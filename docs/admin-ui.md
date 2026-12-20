# Admin UI (slice 3h)

Design, 2026-12-20; the read-only skeleton is built. The operator wants the operational views of Coolify,
reproduced for the engine: servers, applications, deployments, logs. It is for the operator
only and is **never reachable from the public internet**.

## Reachability

- A separate listener of the `api` daemon on the same single-threaded runtime (a second
  `axum::serve`; no extra thread, process or dependency), bound to the VPN (tailnet) address only.
  `ENGINE_ADMIN_LISTEN` holds a specific socket address such as `10.0.0.5:8081`; the real address
  is configuration, never written in the repository. **Unset means no listener and no cost.**
  `0.0.0.0`, `::`, a missing port and port 0 are refused at start-up with a clear error.
- It is a router of its own: `/v1` is not reachable through it and the admin pages are not
  reachable through the public listener (both are tested).
- No route to it exists in the public edge: the edge's routing table and the Caddy configuration
  never mention it, and a test says so.
- Every request must carry a `Host` equal to the listen address (or an entry of the optional
  `ENGINE_ADMIN_ALLOWED_HOSTS`, comma separated `name:port` values, for example a name on the
  VPN's DNS); otherwise 421 (DNS rebinding). An `Origin` header, when present, must be
  `http://` plus one of those values; otherwise 403 (another site's form posting here).
- Every response carries `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline';
  form-action 'self'; frame-ancestors 'none'`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, `Cache-Control: no-store` and `X-Frame-Options: DENY`. The pages
  have no script, no external resource and no image.

## Signing in

A browser navigation cannot send a bearer header, so the UI has a login of its own on top of the
same token check:

- `GET /login` shows a form; `POST /login` takes an API token and validates it with the code
  every `/v1` call uses (the bootstrap token or a stored token, revoked ones refused). It needs at
  least the `read` scope.
- On success the daemon creates a random 256-bit session id (hex) held **in memory only**: at most
  8 sessions (the ninth login evicts the oldest), 8 hours from login, expired ones pruned on
  access, all lost on restart. The cookie is `engine_admin=<id>; HttpOnly; SameSite=Strict;
  Path=/; Max-Age=28800`. It has **no `Secure` flag** because the listener speaks plain HTTP inside
  the VPN tunnel and browsers do not keep a `Secure` cookie from a plain-HTTP origin; the tunnel
  is the transport protection.
- The session keeps the token and checks it again on every request, so revoking a token (or
  taking its `read` scope away) ends its sessions at once.
- `POST /logout` destroys the session. Logins, successful and failed, and logouts go to the audit
  log with the token's name (`anonymous` when the token is unknown); the token itself is never
  written anywhere. A failed login is answered after 300 ms.
- There is no mutating action in the UI yet, so login and logout are the only requests that
  change anything, and both are `SameSite=Strict` and `Host`/`Origin` checked.

## Shape

- Server-rendered HTML in the `api` daemon, built with `format!` (no templating crate); every
  piece of text that did not come from a literal goes through one escape function. Nothing
  resident beyond the listener. Its memory is measured against [bench.md](bench.md) in the change
  that adds it.
- Built (read-only): `/` (the `/v1/status` data: component health and the summary), `/workloads`
  (id, state, hosts, current release), `/workloads/{id}` (spec summary, hosts, environment
  variable **names and scopes only, never values**, release list; credentials in a repository URL
  are dropped), `/workloads/{id}/releases/{n}` (status, error and the last 200 KB of the build log,
  escaped).
- Still to come, in the order of the operator's daily work: servers, live logs, the shadow
  report ([migration.md](migration.md) section 4), and the import verification report. Actions
  (deploy, restart, rollback) go through the management API's rules and its audit log when they
  arrive, with CSRF tokens.

## Licence note

Coolify is Apache-2.0 (checked against its `LICENSE` file on 2026-12-20; it has no `NOTICE` file). Apache-2.0
may be combined into this AGPL-3.0 project. The views are **reimplemented** from how Coolify's
screens are organised and what an operator needs from them; its Blade and Livewire files are of a
different stack and are not copied. Should any file or text be adapted, it carries the header
comment and gets a `NOTICE` entry in the form [CONTRIBUTING](../CONTRIBUTING.md) describes.
