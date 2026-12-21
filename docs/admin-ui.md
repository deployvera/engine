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
- Every response carries `Content-Security-Policy: default-src 'none'; script-src 'self';
  style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: same-origin` (not `no-referrer`: that makes browsers send `Origin: null` on POSTs), `Cache-Control: no-store` and `X-Frame-Options: DENY`. The pages
  have no inline script, no external resource and no image. The one script is
  `/static/canvas.js` (same origin, behind the login, `text/javascript`), a progressive
  enhancement that lets the Canvas board be panned by dragging; every page works without it.
  Before this change the policy was `default-src 'none'; style-src 'unsafe-inline'; form-action
  'self'; frame-ancestors 'none'` (only `script-src 'self'` was added).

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
- `POST /logout` destroys the session. Successful logins and logouts go to the audit log, one row
  each, with the token's name; the token itself is never written anywhere. Failed logins are
  throttled and written in aggregate, as described next.
- There is no mutating action in the UI yet, so login and logout are the only requests that
  change anything. `/login` is `SameSite=Strict` and `Host`/`Origin` checked (it has no session
  to carry a CSRF token); `/logout` and every future mutating route also need the CSRF token
  (see below).

### Failed logins: tarpit and audit (`admin/throttle.rs`)

The source is the **TCP peer address** (`ConnectInfo`): the UI is plain HTTP inside the VPN with
no proxy in front, so `X-Forwarded-For` is ignored (anyone could write it). `/v1` has no such
throttle (it answers a wrong token at once and does not audit it), so this is built for the admin
login only, as a pure state machine with an injectable clock.

- **Delay.** Each failure from one source is answered after 250 ms, then 500 ms, 1 s, 2 s, 4 s and
  8 s, where it stays. A success, or ten minutes without a failure, starts over. The wait is
  `tokio::time::sleep` on the single-threaded runtime, the std mutex is never held across it.
- **Held requests are capped.** One source may have 3 login requests in progress and the daemon
  32; a further one is refused at once with `429` and `Retry-After` (the delay the source's next
  failure would wait, at least 1 s), before any database work. A request that is cancelled (the
  client went away) frees its place.
- **At most 256 sources are remembered**, and only those with failures or a request in progress.
  When the map is full, the source that failed longest ago and holds no request is forgotten and
  the newcomer starts at the 8 s delay, so a flood of fresh sources does not buy anyone a fresh
  start. What can still happen: the forgotten source also loses its count, and coming back it is a
  newcomer too (8 s while the map stays full). Pushing out a source that keeps failing needs 256
  other sources failing after it, which a VPN of a few operators does not have.
- **Audit.** Per source and 60-second window the first failure writes one row (`POST /login`, 401,
  actor `anonymous`; 403 under the token's name when a valid token lacks the `read` scope). The
  other failures in the window are only counted in memory. The count is written as one row
  `POST /login (N failed attempts from <source>)` (actor `anonymous`) by the next failure of that
  source after the window, or by its next successful login. A flood therefore costs the database
  one row per source and minute plus one summary. Limits: a count that no later request from its
  source collects is lost, and every count is lost on restart; the source address appears in the
  summary row's path only.

### CSRF tokens

Every session has a random 256-bit token (hex, made with the session id, kept in memory beside it,
never logged). Every signed-in page puts it into every form as the hidden field `csrf` (the sign-out
form in the layout today). `require_csrf`, a layer on the whole signed-in router, refuses every
request that is not a `GET` or `HEAD` unless its urlencoded body carries `csrf=<this session's
token>` (constant-time comparison): `403`, and the handler never runs. A token of another session,
an empty one and a missing one are all refused. It runs after the session check, so a request
without a session is still redirected to the sign-in page.

## Shape

- Server-rendered HTML in the `api` daemon, built with `format!` (no templating crate); every
  piece of text that did not come from a literal goes through one escape function. Nothing
  resident beyond the listener. Its memory is measured against [bench.md](bench.md) in the change
  that adds it.
- Look: one dark theme in `admin/style.css` (system font stack, local monospace stack, no external
  fonts or CDNs; DeployVera lime `#C6F35C` only for the logo mark, the active sidebar entry, hover
  borders and the sign-in button). Signed-in pages have a left sidebar (Status, Canvas, Workloads)
  and a top bar with the token name and Sign out; states are pills (green live, amber converging,
  grey stopped/asleep, red failed).
- Built (read-only): `/` (**Canvas**, the landing page after sign-in: a dotted-grid board, built
  on the server as HTML cards over an inline SVG of connectors. Columns: Edge (route count = the
  hosts of all workloads), one card per workload (id, first host, state pill, replicas, live
  release, `asleep` from the sleep state) and its newest release with its status. Cards link to
  the workload and release pages. Layout is fixed arithmetic (one row per workload, 992 px wide),
  the board scrolls inside its frame, and `canvas.js` adds drag-to-pan. It reads
  `list_workloads`, `sleep_states` and one `list_releases(limit 1)` per workload; the browser calls
  nothing), `/status` (the `/v1/status` data: component health and the summary), `/workloads`
  (id, state, hosts, current release), `/workloads/{id}` (spec summary, hosts, environment
  variable **names and scopes only, never values**, release list; credentials in a repository URL
  are dropped), `/workloads/{id}/releases/{n}` (status, error and the last 200 KB of the build log,
  escaped).
- Still to come, in the order of the operator's daily work: servers, live logs, the shadow
  report ([migration.md](migration.md) section 4), and the import verification report. Actions
  (deploy, restart, rollback) go through the management API's rules and its audit log when they
  arrive, under the rule below.

## Mutating actions (not yet built)

**No mutating route may be added without the CSRF token.** The mechanism is a layer, not a call
each handler must remember: a route that changes anything (any method but `GET` and `HEAD`) is
added to the signed-in router in `admin/mod.rs`, which `require_csrf` covers, and its form is
built with the layout's token (`pages::csrf_field`, or `pages::Viewer::csrf` from `page`). A route
added outside that router, or a mutating `GET`, breaks the rule and is a review failure. Further
rules for those handlers: check the scope of the signed-in token for the action (`read` is enough
to look, not to change), write one audit row per action through the same code as the management
API, never put a secret or an environment value on a page, and answer the form with a redirect so
a reload does not repeat it.

## Licence note

Coolify is Apache-2.0 (checked against its `LICENSE` file on 2026-12-20; it has no `NOTICE` file). Apache-2.0
may be combined into this AGPL-3.0 project. The views are **reimplemented** from how Coolify's
screens are organised and what an operator needs from them; its Blade and Livewire files are of a
different stack and are not copied. Should any file or text be adapted, it carries the header
comment and gets a `NOTICE` entry in the form [CONTRIBUTING](../CONTRIBUTING.md) describes.
