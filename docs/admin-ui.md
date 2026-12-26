# Admin UI (slice 3h)

Design, 2026-12-20; the read-only skeleton is built, and the operator console for engine workloads (hand-triggered create, edit, deploy, restart, stop, start, rollback, delete, environment variables and live logs) was added on top (see "Operator console"). The operator wants the operational views of Coolify,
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
  style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; connect-src 'self'`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: same-origin` (not `no-referrer`: that makes browsers send `Origin: null` on POSTs), `Cache-Control: no-store` and `X-Frame-Options: DENY`. The pages
  have no inline script, no external resource and no image. The one script is
  `/static/canvas.js` (same origin, behind the login, `text/javascript`), a progressive
  enhancement that lets the Canvas board be panned by dragging; every page works without it.
  Before this change the policy was `default-src 'none'; style-src 'unsafe-inline'; form-action
  'self'; frame-ancestors 'none'` (`script-src 'self'` and, for the live log stream, `connect-src 'self'` were added).

## Signing in

A browser navigation cannot send a bearer header, so the UI has a login of its own on top of the
same token check:

- `GET /login` shows a form; `POST /login` takes an API token and validates it with the code
  every `/v1` call uses (the bootstrap token or a stored token, revoked ones refused). It needs at
  least the `read` scope.
- On success the daemon creates a random 256-bit session id (hex), valid for 8 hours from login.
  `engine.admin_sessions` keeps only its SHA-256 and that of the API token, so a restart or an
  update signs nobody out and the table holds nothing that opens a session. The cookie is `engine_admin=<id>; HttpOnly; SameSite=Strict;
  Path=/; Max-Age=28800`. It has **no `Secure` flag** because the listener speaks plain HTTP inside
  the VPN tunnel and browsers do not keep a `Secure` cookie from a plain-HTTP origin; the tunnel
  is the transport protection.
- The session keeps the token's hash and checks it again on every request, so revoking a token (or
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

Every session has a 256-bit token (hex, a hash of the session's secret id, so it survives a restart
without being stored; never logged). Every signed-in page puts it into every form as the hidden field `csrf` (the sign-out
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
- `/favicon.svg` is the DeployVera mark (copied from the panel), the one thing served without a
  session besides `/login`; the CSP allows `img-src 'self'` for it.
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
  (id, state, hosts, current release; below the table the last 20 shadow builds with the engine's and Coolify's results side by side, read-only), `/workloads/{id}` (spec summary, hosts, environment
  variable **names and scopes only, never values**, release list; credentials in a repository URL
  are dropped), `/workloads/{id}/releases/{n}` (status, error and the last 200 KB of the build log,
  escaped).
- Operator console for engine workloads: see [below](#operator-console-engine-workloads).
  Still to come: the shadow report ([migration.md](migration.md) section 4) and the import
  verification report.

## Operator console (engine workloads)

Everything here is done **by hand**: each action is one click on a button of a page, nothing is
scheduled and nothing runs by itself. The handlers (`admin/ops_routes.rs`) call the same internal
functions as the `/v1` endpoints (`workloads::create`, `workloads::update`, `workloads::remove`,
`lifecycle::*`, `releases::env_replace`, `logs::container_logs`), so validation, host-conflict and
node-admission rules exist once. The forms (`admin/workload_form.rs`) only turn text fields into
the JSON those functions take and refuse what is not even a number.

| Where | What it does | Scope |
|---|---|---|
| `/workloads/new` | Create form: id, git URL + branch/tag/commit or image, build strategy, static site (publish directory, SPA), port, hosts, replicas (0 or 1). Closed sections hold health check and drain time, memory/CPU limits, `read_only` and user, base directory, Dockerfile path and stage, build limits, volumes (one `name:/path` per line; removing a line keeps the Docker volume), basic auth (user name and a password of 8 to 72 bytes, hashed with bcrypt cost 10 on the server, never rendered back) and noindex. A refused form comes back filled, without secrets. `POST /v1/workloads`. | `write` |
| `/workloads/{id}` (tab "Genel") | Besides the settings, a "Konteynerler" card: the workload's containers in the host snapshot (state, health, restarts, cpu, memory and limit, Docker's status text, link to `/host/c/{id}`) with the snapshot's age. Matched on whole names: `engine-<id>-r<release>`, or for Compose the project network `dv-<id>_default`; a Compose service with its own `network_mode` is not listed. | `read` |
| `/workloads/{id}/edit` | Edit form, prefilled with the same fields. Sends only the fields that differ (`PATCH`); the rest of the spec is kept. Replicas are the start/stop buttons. A source URL shown without credentials is not re-sent unless changed. | `write` |
| Yayınla (header): Yayınla, Önbelleksiz yayınla, Yeniden yayınla (aynı commit); Yeniden başlat (header) | `lifecycle::deploy` (`ref` of the live commit, `no_cache`), `restart`; each with a line saying what it does. | `deploy` |
| Release page: why it failed, Yeniden yayınla (aynı commit), Önbelleksiz yayınla, Yeniden başlat (live release), Bu sürüme dön, changes since the previous live release | Same functions. The reason comes from a rule table over the error and the end of the log (`admin/explain.rs`); an unknown cause says so and shows the last error lines. | `read` / `deploy` |
| Notes above a workload | "Son yayın başarısız" with the reason; "Yayınlanmamış değişiklik var" with the names of changed settings and variables (never values) and Yayınla; a release older than 10 minutes with İptal et. While a release is under way `/static/follow.js` re-reads the header, the deployments list and the release card every 4 s, only while the page is visible, and stops afterwards. | `read` |
| Cancel (release page and deployments tab, on a queued or building release; not shadow builds) | `releases::cancel`; nothing typed. A finished or already deploying release answers 409. | `deploy` |
| Deploy (optional ref) / Restart / Start | `lifecycle::deploy`, `restart`, `start`. | `deploy` |
| Stop / Roll back (pick a release) | `lifecycle::stop`, `rollback`; **type the workload id**. | `deploy` |
| Delete | `workloads::remove`; **type the workload id**. | `write` |
| Environment | Names and scopes are listed, **values are never rendered**. "Save variable" adds or replaces one (write-only password input), "Remove variable" drops one (**type the id**). Both read the stored variables inside the handler, change one, and call `env_replace`, so the others are kept; values live only in that request's memory. "Toplu yapıştır" (`/workloads/{id}/env/bulk`, at most 64 KB) takes `.env` text and adds or replaces those variables with one `env_change`: a replaced one keeps its scope, a new one is `runtime`, an empty value is refused, and an error names only the line and the variable. | `write` |
| `/audit` ("İşlem geçmişi") | `engine.audit_log` newest first (the query behind `GET /v1/audit`): time (UTC), who, method, path, result; 100 per page with a link to older rows; a text filter. Read only. | `admin` |
| `/tokens` ("API anahtarları") | The tokens of `GET /v1/tokens`: name, scopes, created, last used, expiry, revoked. "Anahtar oluştur" (`POST /tokens`: name, one scope, days, 90 filled in, empty for no expiry) calls the `/v1` create; the token is on that answer only. "İptal et" (`POST /tokens/{id}/revoke`, **type the token's name**) calls the `/v1` revoke; the token of the current session is refused. Every attempt is an audit row. | `admin` |
| Release history and release page | The git commit (7 characters, the whole one on hover): the release's own `source_ref`, or for a restart or rollback that of the build its image came from. | `read` |
| "Alan adları" (tab "Genel") | Per stored host (own and Compose-routed; at most 10, together) whether DNS leads to this server: ours, Cloudflare's proxy (explained, not an error), partly, elsewhere, or no record. Wrong ones show the A/AAAA record to create, with copy buttons (`/static/clip.js`; without it the values are selectable). For a name that leads here (or through Cloudflare) the certificate our edge serves: issuer, end date, and what a browser would refuse it for. Lookup 2 s, handshake 4 s, cached 60 s; "Yeniden kontrol et" (`POST .../rules/recheck`) drops the cache. | `read` |
| `/workloads/{id}?tab=traffic` ("Trafik", not for databases) | Maintenance mode (on behind a dialog that says what happens; note and allowed addresses; off with one button; every state pill says "Bakım modunda"), requests/2xx/3xx/4xx/5xx, p50/p95 and bytes for the last hour (this clock hour and the previous one), 24 h and 7 d, two SVG charts, the 10 top failing paths without queries, redirect rules and, folded, extra response headers. Each change is a `PATCH` of the spec (`admin/rules_view.rs`). | `read`; changes `write` |
| Scheduled tasks (workload page) | List with cron, command, timeout and state; a form that creates or replaces a task by name (a replaced one stays enabled or disabled); enable, disable, remove (**type the workload id**); the last 10 runs with exit code and output. Not shown for Compose workloads. The post-deploy command is shown with the workload's details and set through the API. | `write` |
| Run now | Queues one run of a task. | `deploy` |
| Database (general tab of a managed database) | Connection fields with a hidden password, reveal, new password, VPN access, size, connections, version and the biggest tables. See [databases.md](databases.md). | reveal, rotate, VPN: `admin` |
| Backups (page of a managed database, or of a single-container workload with volumes) | The schedule, "back up now", the list with state, size, duration and error, and the restores. Restoring into a new database, or into a stopped workload's empty volumes, and moving an application's link **need the source's id typed**. For volumes the tab says that a copy of a running application is not one moment in time. Problems also show on `/status` and `/verify`. | `write` |
| `/workloads/{id}/logs` (tab "Çalışma kaydı") | With Docker access: the last 200 lines as text; `/static/logview.js` replaces them with the server-sent event stream `/workloads/{id}/logs/stream` (the `/v1` follow path, same origin). Without a script the page still shows the tail. Without Docker (production) a `dv-` workload shows the collected log instead ([below](#çalışma-kaydı-runtime-logs)). | `read` (collected log: `admin`) |

**Rules, enforced by the server (`admin/ops.rs::check`), not by what a page shows:**

1. Every mutating action is a `POST` on the signed-in router, so the session and the CSRF layer
   cover it (a missing or wrong `csrf` is a 403 before any handler runs).
2. The session's token scopes decide: deploy actions need `deploy`, create, edit, environment and
   delete need `write`, `admin` includes all. A read-only session sees the pages **without the
   buttons**, and a hand-made POST gets 403 with the reason.
3. A workload whose id starts with `shadow-` belongs to the shadow-build automation: its page is
   read-only and **every** mutating action on it is a 403 for everybody, `admin` included, checked
   before scope and confirmation (also when creating one by hand).
4. Destructive actions (stop, roll back, delete, environment remove, and an edit that changes
   hosts) need the workload id typed exactly, in a field next to the button; otherwise 400. This
   works without JavaScript.
5. Every outcome is a row of the audit log with the session's token name as actor: success (303,
   delete 200), the API's refusals (400, 404, 409, ...) and the console's own (403 scope or
   shadow, 400 missing confirmation). Paths are `/workloads/{id}/actions/{action}`,
   `/workloads/{id}/edit`, `/workloads/{id}/create`, `/workloads/{id}/env/set/{NAME}` and
   `/workloads/{id}/env/remove/{NAME}`, `/workloads/{id}/tasks/{name}/{verb}`; the `workload_id` column is filled from them. A variable's
   name is audited, its value never is, and a response or error never echoes one.
6. After a success the browser is redirected to the workload page with `?done=<code>`; only a fixed
   list of codes has text, anything else shows nothing.

Limits: forms are capped at 4096 bytes by the listener (the task form at 8 KiB), so a variable value is at most about
3.5 KB here (the API takes 16 KiB). Setting or removing a variable is read-modify-write, not atomic;
with one operator that is fine. The log stream is checked at connect time only: it does not end
when the session expires, only when the browser closes it or the slow-client cut-off of the `/v1`
path applies. The CSP gained `connect-src 'self'` for the log stream (and nothing else: still no
inline script, no external host).

### Domain checks: what the operator configures

- `ENGINE_PUBLIC_ADDRESSES`: comma-separated addresses visitors' DNS must lead to (IPv4, and IPv6
  if the edge listens on it). Unset: addresses are listed but not judged, and no record is shown.
- `ENGINE_EDGE_PROBE`: `address:port` where TLS for those names is answered (default: the first
  IPv4 of the list, port 443). It is the only address the certificate check ever connects to;
  what a customer's DNS says is compared, never dialled. A name that leads elsewhere is not
  probed, so that no certificate order is started that cannot succeed. Behind a front proxy that
  terminates TLS this shows the proxy's certificate, which is what visitors get.

## Host: live topology and container actions (contract 9)

The **Host** page shows every Docker container on the server, not only the engine's workloads:
engine workloads, Coolify applications and databases, Coolify core (`coolify`, `coolify-db`,
`coolify-redis`, `coolify-realtime`, `coolify-proxy`), tailnet proxies and anything else. The board
groups them **by customer** (default, `?group=customer`), **by network** (`?group=network`; a card names the further networks it joins, "also on: ..."), or **by owner** (`?group=owner`: engine / coolify app / coolify core / system). Camera (Host board): the content is one element moved with translate/scale, like the Canvas. Left-drag
on empty space (4 px threshold, not on cards) and middle-drag pan, the wheel or a trackpad pans both
axes (shift+wheel is horizontal), pinch or ctrl/cmd + wheel zoom around the cursor, buttons (−, % to
reset, +, fit) in the corner and the keys `+` `-` `0`; 25%–200%, the content is laid out `width / zoom`
wide so zooming out shows more columns. Remembered per page in localStorage (`engine-host-view:`) and kept
across the live refresh. Pages with a board (Host, Canvas) fill exactly the window below the top and
filter bars and never scroll as a page; everything moves inside the board. The controls are `hidden` markup that `canvas.js` reveals, so
without JS there are none. The group boxes flow in as many columns as the window is wide (CSS
`columns: 300px`, a box never splits). A search box (`?q=`, matches name, image, uuid, customer number, email,
project, plan) filters on the server and live in the browser. A card shows state (with health),
image, cpu, memory, restarts and Docker's status text; it links to `/host/c/{id}` with the details,
the owner and the actions. `/host/actions` lists the last 50 requests and their outcome.

### Who does what (the API still has no Docker access)

- The **controller** (`controller/src/host.rs`, the same thread, its own database connection)
  collects. While an admin Host page was opened in the last minute (`host_topology.wanted_until`,
  extended by the API at most every 30 s and announced with `NOTIFY engine_host`) it lists the
  containers (**one list call**, nothing per container) and writes **one row** of
  `engine.host_topology` every 5 s. Restart counts, health, start time, cpu and memory come from a
  **slow pass** (inspect + one stats sample of each running container, 4 at a time) that runs as a
  task of its own at most once a minute (it took ~40 s for 141 containers), never delays the 5 s
  list, and whose last finished result is merged into each snapshot by container id; the snapshot
  carries its age (`detail_age_secs`, shown on the Host page). With nobody looking it collects
  nothing. The snapshot is built only from
  fields on an allow-list: short id, name, image `repo:tag` (digest dropped), networks, published
  ports, state, health, restart count, start time, Docker's status text, cpu %, memory. Environment
  variables, command lines, mounts and label **values** are never read into it (the labels
  `engine.managed`, `coolify.managed` and `coolify.name` are looked at only to classify the
  container and extract the Coolify resource uuid; `coolify.*` label names are from memory of
  Coolify's behaviour and are unverified, the container name is the primary source).
- The **API** renders the page from the last snapshot (marked *stale* after 30 s, *no snapshot yet*
  when none) and serves `/host.json` (session + `Host`/`Origin` guard, `no-store`; states, stats,
  no owner data). `canvas.js` polls it every 5 s with `fetch` (same origin) and updates the pills
  and numbers with `textContent`; if the set of containers changed it reloads. Without JS the page
  shows the last snapshot.
- **Actions.** `POST /host/actions` (`container`, `action` = `start|stop|restart`, `confirm`,
  `csrf`) is on the CSRF-covered router and needs a token with the **`admin` scope** (a read token
  can look, not touch). The API takes the container from the latest snapshot, applies
  `contract::host::protected_reason`, requires for stop and restart that `confirm` equals the
  container's name exactly, and allows 10 accepted actions per token name and minute (429 after).
  Every outcome, refusals included, is a row of `engine.container_actions` (and an audit row in the
  usual `audit_log`). An accepted one is `pending`; the controller claims it (`running`), inspects the
  container **again** and checks the protected list against what Docker says now, executes it
  (stop and restart wait 10 s) and records `done`, `failed` or `refused`. A request nobody finished
  in 5 minutes is marked failed. Logs of containers are not part of this page; see [Çalışma kaydı](#çalışma-kaydı-runtime-logs).

**Protected list** (cannot be started, stopped or restarted from here; shown disabled with the
reason, enforced by the API and again by the controller, by container name first so a wrong
`kind` cannot unprotect anything): `coolify`, `coolify-db`, `coolify-redis`, `coolify-realtime`,
`coolify-proxy`, every other name starting `coolify-`, `engine` and every name starting `engine-`
(name the engine's own Postgres `engine-postgres` or similar), any name containing `tailscale` or
`tailnet`, and every container carrying the engine's own labels (engine workloads belong to the
controller; use the management API).

**Your own list.** If the platform itself runs as ordinary Coolify resources (a website, an API),
put their resource uuids in `ENGINE_PROTECTED_RESOURCES` (comma separated) so one wrong click
cannot take them down: every container of a listed resource is shown disabled ("part of the
platform itself: act on it in Coolify") and refused. Set the same value for `engine-api` and
`engine-controller` and restart both; either one alone still refuses, but only the API draws the
buttons disabled. Unset or empty means none; a malformed entry stops the daemon at start-up.

### Which customer owns a container (on demand, nothing stored)

The engine has no access to the DeployVera database and keeps no copy. When a Host page is rendered
the Coolify resource uuids on it that are not in the in-memory cache go to the DeployVera API in
**one batched request** (at most 500 uuids, single flight, 2 s timeout):

```
POST $DEPLOYVERA_OWNER_LOOKUP_URL            (plain http:// on an internal/tailnet address)
Authorization: Bearer $DEPLOYVERA_OWNER_LOOKUP_TOKEN
{"uuids":["<a-z0-9, 20-32 chars>", ...]}

200 {"owners":{"<uuid>":{"kind":"application|database|service","customer":"DV-1234",
     "email":"...","service_label":"...","plan":"...","project":"..."}}}
```

A uuid the platform does not know is left out (or `null`). Unknown fields are ignored; `customer` is
required; strings are cut to 32 / 254 / 60 / 60 / 80 characters and stripped of control characters,
and everything is escaped when drawn. The cache lives in memory only: 10 minutes for a hit, 2 for an
unknown, at most 5000 entries, gone on restart, so no customer address is ever written to the
engine's database or logs. The 5 s poll never asks. If the request fails or times out the page is
drawn without owners and says `sahip bilgisi alınamadı`; with the two variables unset the lookup is
off and the page says `sahibi bilinmiyor`. Set `DEPLOYVERA_OWNER_LOOKUP_URL` and
`DEPLOYVERA_OWNER_LOOKUP_TOKEN` together (the daemon refuses to start with only one). The engine's
HTTP client has no TLS, so the URL must be `http://` to an internal address; this is the **one**
outbound destination of `engine-api`, so if the unit restricts outbound traffic
(`IPAddressAllow=`), allow exactly that address and port.

## Coolify explorer, Taşıma kontrolü and Sunucu (contract 10)

**Coolify** (`/coolify`) is a read-only view of Coolify's REST API v1, to check Coolify's own data
from here. `COOLIFY_API_URL` (for example `http://10.0.1.1:8000/api/v1`; plain `http://` on a
private address, the engine's HTTP client has no TLS) and `COOLIFY_READ_TOKEN` (create it in
Coolify with the **`read`** permission only) are set together or not at
all; unset, the page and Taşıma kontrolü say Coolify is not configured. It is fetched when a page is
opened (or `?refresh=1`, honoured at most every 5 s), and every 5 minutes by engine-api on its own
(the first time at start), one fetch at a time, 20 s timeout (Coolify's `/databases` alone takes
~5 s), fresh in memory for 60 s. An older answer is shown at once with a "refreshing" note and its
age while one background task fetches the new one (a cold cache never makes a page wait either);
after a failure nothing is retried for 10 s and an older answer is shown with a note.

Each successful answer is also stored in `engine.coolify_inventory` (contract 15), with the same
allow-listed fields and nothing else. After a restart the pages show that copy with its age while
Coolify is asked, and keep showing it if Coolify does not answer. A stored copy is never treated as
current: Taşıma kontrolü does not compare it with the host and Import refuses to write from it. If the
database read or write fails, it is logged and the pages work from memory. An answer with no
project, application or database at all does not replace the copy, and with the two settings removed
the pages keep showing it. Endpoints (all `GET`):
`/servers`, `/projects`, `/projects/{uuid}`
(environments), `/applications`, `/databases`, `/services`, `/databases/{uuid}/backups` (schedules
with executions), `/deployments`. Their exact shapes were written from memory of Coolify's API and
are **unverified against a live Coolify**: every field is optional, and a missing one just shows `-`.

Secrets cannot reach a page because the code copies **only allow-listed fields** (never filters out
bad ones), and only strings, numbers and booleans (objects and arrays are dropped; 200 characters,
control characters removed; `user:password@` removed from `fqdn` and `git_repository`):

| Resource | Fields kept |
|---|---|
| server | uuid, name, ip, description, is_reachable, is_usable |
| project / environment | uuid, name, description / id, name |
| application | uuid, name, fqdn, git_repository, git_branch, build_pack, status, limits_memory, limits_cpus, environment_id, ports_exposes, base_directory, dockerfile_location (the last three are read for the import) |
| database | uuid, name, type (or database_type), status, is_public, public_port, image, environment_id |
| service | uuid, name, status, description, environment_id |
| backup schedule / execution | uuid, enabled, frequency, database_backup_retention_amount_locally / status, size, created_at, finished_at |
| deployment | deployment_uuid (or id), application_name, status, commit, created_at |

Applications, databases and services link to their Host cards by uuid (`/host/c/{id}`), and a
container's page links back with `/coolify?q=<uuid>`.

**İçe aktar / Import from Coolify** (`/import`, contract 12) copies Coolify *application
definitions* into engine workloads by hand, so projects can be cut over one at a time later. It is
not `engine-import` ([migration.md](migration.md), which reads a dump for release history); it uses
the same read-only Coolify token and the same owner lookup as the pages above, and it is never
scheduled: nothing happens unless the operator posts the form.

- **Dry run (`GET /import`).** Every Coolify application with the workload it would become: id
  `cf-<coolify uuid>`, git URL and branch, strategy, port, owner (from the owner lookup), project
  and environment, and its state: not imported, imported and up to date, **Coolify changed** since
  (the stored `spec_hash` differs from the hash of what Coolify says now), or imported and no longer
  mappable. Nothing is written. Databases and Coolify services are listed as "not supported yet"
  with the reason; the Coolify project `DeployVera` (the platform itself) is listed apart and never
  ticked by default.
- **Mapping.** `dockerfile` becomes strategy `dockerfile`; `nixpacks` and `railpack` become
  `railpack`. A static site (build pack `static`, or `nixpacks`/`railpack` with `is_static`) becomes
  `railpack` with `spec.publish_directory` (Coolify's publish directory, `/` when empty),
  `spec.spa` (`is_spa`) and port 80; Coolify's custom nginx configuration and build commands are not
  copied. The two switches are only on `GET /applications/{uuid}`, so the dry run reads one per
  application; a row whose switches cannot be read is unsupported (`settings`). A `static` app with a
  `package.json` is built by the engine, where Coolify serves it unbuilt.
  Unsupported, with a code and a reason on the page: `dockercompose`,
  `dockerimage` (an image workload would need registry credentials), an unknown build pack,
  `unsupported_path` (a base directory or Dockerfile location that `builder::clean_relative_path`
  refuses; its message is shown), `git_url` (not an `https://` URL;
  an ssh one is refused here, because the import has no key yet: create the application by hand and
  use its Git tab; an `owner/repo` value is read as github.com and noted), `git_ref`,
  `id`. The port is the first of `ports_exposes` (several or none are noted). A base directory other
  than `/` becomes `Source::Git.base_directory`; for `dockerfile`, a location other than
  `/Dockerfile` becomes `Source::Git.dockerfile` (both are part of the hash).
- **Import (`POST /import`).** Same session and CSRF layer as every post, a token with the `write`
  scope, and the typed words `import N`, N being the number of ticked rows (at most 100 per post,
  the form body is capped at 4 KiB). The server re-reads Coolify and decides per row again (the form
  is not trusted): a created workload has **0 replicas and no hosts** (Coolify keeps the domains;
  the host moves at cutover), a git source, the strategy and the port. The **names** of the
  application's variables (`GET /applications/{uuid}/envs`, only the `key` field is read) go into
  `engine.coolify_import.env_names`; **values are never read or copied**, and no `workload_env` row
  is written. The workload and its mapping row are one SQL statement. Posting a row again is a
  no-op; a row whose Coolify data changed is **updated only when ticked and posted**: source, port
  and strategy, bumping `generation`; replicas, hosts and the rest of the spec stay. Every post is
  audited (`POST /import` with the status); refusals write nothing.
- **Coolify is only read.** The client has one request site, a `GET`; a unit test refuses any other
  verb in its source and the integration test records every request a mock Coolify receives.
  Endpoint shapes, `ports_exposes`, `base_directory`, `dockerfile_location` and `/applications/{uuid}/envs`
  included, are from memory of Coolify's API and **unverified against a live Coolify**.

### The copy (contract 20)

`engine.admin_copy` holds what the pages otherwise ask Coolify live, so they stay complete once
Coolify is switched off: the fields above per resource, deployment history (deployment uuid, status,
commit, message, what started it, times), backup runs, the auto-deploy setting, the names and flags
of variables, and the last traffic report of each window. The resource page asks Coolify first and
uses the copy, with a note and its age, when there is no answer. A resource, deployment or backup
run that Coolify stops returning is marked (`gone_at`) and kept.

A copy is started with **Şimdi kopyala** on the Coolify page (`write` scope, audited) or every
`COOLIFY_COPY_INTERVAL_MINUTES` (at least 15; unset or 0 is off, and a bad value stops the start).
The page shows progress, counts, failures and the last result. It sends one request at a time with
500 ms between them. The first run costs about one request per project and database, two per
application, and one per 10 deployments. Once everything is copied a run costs one request per
application, plus the settings and variable names when they are over an hour old and the environments
and backups when they are over ten minutes old. Rows are keyed by Coolify's own ids, so a run can be repeated or
cut off anywhere. Five failures in a row end a run; the next one carries on.

- **Build logs come from Coolify's database.** Its API leaves `logs` out unless the token has
  `read:sensitive`, and such a token also reads variable values and passwords. So
  `ops/coolify-logs/import.sh [days]` (0 is all) reads them from `coolify-db` on the server and pipes
  them to `engine-api import-coolify-logs`, which scrubs and stores them. It only fills copied
  deployments that ended and have no log, so it can be repeated; `engine-coolify-logs.timer` runs it
  hourly. `engine-coolify-follow.service` (`follow.sh`) feeds the same command without end: every
  two seconds the deployments that changed, running ones included, with the names (never the values)
  of their application's variables. While it is alive (`run`/`deployments` in `engine.admin_copy`,
  under a minute old) the pages read the history from the copy and do not ask Coolify's API, which
  sends megabytes of logs along. All of it goes away with Coolify.
- A log is stored without the entries Coolify marks as hidden, capped at 2 MiB (its first part and
  its last 256 KB), and scrubbed (`admin/scrub.rs`): private keys, passwords in URLs, the values of
  `UPPER_CASE=` assignments and of the application's own variables by name, `Bearer` values, known
  token prefixes and long random words become `***`. It **cannot** recognise a short password
  printed on its own, a lower-case hexadecimal key, or the later words of an unquoted value with
  spaces. The log page (`/workloads/coolify/{uuid}/deployments/{deployment}`) therefore needs the
  `admin` scope.
- History is read up to 10,000 deployments per application. Owner names and e-mails are not copied.

**Taşıma** (`/move`, and one line on Şu an) says how much is on the engine. Moved: an engine
application (no database, no ready-made service) with a live release and a domain. Waiting: a
running Coolify application none of whose domains any engine workload serves (the old copy of a
moved one keeps running). Stopped ones are only counted. Without the inventory there is no
percentage.

**Taşıma kontrolü** (`/verify`) compares Coolify with the host, on demand, and only reports (no fixing).
Rules, each with a severity, the resource, a link and one line: Coolify says running but no
container carries the uuid (high); Coolify says running but its containers are not (high); Coolify
says exited but a container runs (medium); no container exists for a stopped resource (low);
container of a `coolify app` kind whose uuid Coolify does not know, an orphan (medium); a database
with no enabled backup schedule (medium), a scheduled backup that never ran, whose last execution
did not succeed, or whose last success is older than 26 h (high); a public database (high); a
resource without an owner in DeployVera (medium; only when the owner lookup is configured and
answered).

**Sunucu** (`/server`) shows the host itself and refreshes while open (`follow.js`, every 5 s).
Hostname, kernel, uptime, load, cpus, memory, swap (`/proc`) and the disk use of `/` and
`/var/lib/docker` (`df`) are read by the API as the page is made. The rest comes from the
controller, which adds `facts` to the snapshot in a background task while a page is open, the next
collection a minute after the last one finished, stamped with their own collection time (older than
150 s the page says so, and blames the controller only when its heartbeat is stale): Docker version,
`docker system df` (as Docker prints it, 60 s timeout; a failed run keeps the previous figures), `systemctl is-active` of `engine-controller`, `engine-api`,
`engine-edge`, `engine-edge-firewall.timer`, `engine.target`, `docker`, `tailscaled`, and the age of
the newest file in `ENGINE_BACKUP_DIR` (set that variable for the controller to see it). Two
maintenance actions go through the same queue and audit as container actions (a row with
`container_id` `host`): `prune-builder` (`docker builder prune --force --filter until=24h`) and
`prune-images` (`docker image prune --force`, dangling images only). The operator types `onayla`
(not a container name); admin scope, CSRF and the 10 per minute limit apply; the controller refuses
any other action name for the host target. Nothing else exists: no reboot, no package upgrade, no
volume prune, no `system prune -a`. Migration 10 only loosens two CHECK constraints of
`engine.container_actions` to allow those rows.

## Workloads (everything), Coolify resource detail and Erişim

**Workloads** (`/workloads`) is one table: the engine's workloads plus every Coolify application,
database and service (name, kind, owner `customer · plan` from the owner cache, status pill,
domains from `fqdn` split on commas, `repo @ branch` or image, the newest deployment with short
commit and age, a link to the container's Host card, and, when traffic is available, requests and
5xx in the last 24 h). Filters (`kind`, `status` = running/stopped/other, `q` over name, domain,
customer, email, source) and sorting (`sort` = name/kind/owner/status/deploy/requests/errors,
`dir` = asc/desc) are query parameters handled on the server, so it all works without JS. `customer` (exact code) is a filter too. A row's name and its `Manage`
link open `/workloads/coolify/{uuid}` for a Coolify resource or the existing workload page for an
engine one.

**Resource page** (`admin/resource.rs`): breadcrumb customer / project / resource, status, domains
as links, the action bar top right, and plain-link tabs (`?tab=`): General (owner, allow-listed
fields, backup schedules with executions for a database, traffic over 1, 7 and 30 days), Containers,
and for an application Deployments and Environment (below). The bar is the Host page's own forms posting to
`/host/actions`, so every rule of [Host](#host-live-topology-and-container-actions-contract-9)
applies unchanged; Stop and Restart open a field for the typed container name (`<details>`, no
script). It is drawn for an `admin` session only, protected containers get disabled buttons, and a
resource with several containers has one bar per container on the Containers tab. An `admin` session
also has the "Çalışma kaydı" tab ([below](#çalışma-kaydı-runtime-logs)).

**Asked on demand** (`admin/appinfo.rs`, applications only, read token, nothing cached; a failure is
a short note in the tab). Checked against Coolify's v4.7.13 source, not against a live server:

- Deployments: `GET /deployments/applications/{uuid}?skip=&take=20` returns `{count, deployments}`,
  newest first (`?tab=deployments&skip=20` pages). `logs` is never picked. (`GET /deployments`, which
  the table's "Last deployment" and Taşıma kontrolü still use, lists running deployments only.)
- Git section on General: repository, branch, base directory and build pack from the cached list,
  auto-deploy from `settings.is_auto_deploy_enabled` of `GET /applications/{uuid}`, and the commit of
  the last finished deployment (and of the last attempt when that differs; previews excluded) among
  the newest 20. The Git host is never asked, so nothing says whether the branch has moved on.
- Environment: names from `GET /applications/{uuid}/envs` with the build, runtime and preview flags.
  `value` and `real_value` are never picked. Deployments come from Coolify's `/deployments` list, which only holds recent ones, and
are matched to an application by its name. Secrets cannot appear: the same allow-list as the
Coolify page applies.

**Erişim** (`/access?days=1|7|30`) is the access map, from request statistics the DeployVera API
keeps: `POST` to the owner lookup URL with its trailing `/owners` replaced by `/traffic` (same
bearer token, no new setting; any other URL shape turns the feature off) with
`{"uuids":[...at most 500...],"days":N}`; answer
`{"days","traffic":{"<uuid>":{"requests","s2xx","s3xx","s4xx","s5xx","avg_ms","unique_ips",
"last_request_at","countries":[{"code","requests"}]}},"totals":{"requests","unique_ips","countries"}}`
(a uuid without traffic is absent; totals cover only the uuids sent, so all application and
service uuids go in one call, in batches of 500 beyond that and their totals are added). It shows
totals, a world map, the countries as a table underneath (flag emoji, `??` is a globe), the 20
busiest resources with owner, 4xx/5xx rate and average time, and a per-customer roll-up, as plain
HTML/CSS bars.

The map is inline SVG written on the server (no script, no image, no external request; a country's
`<title>` gives its name, request count and share). Countries are shaded in five steps on a
logarithmic scale of their requests. The shapes are `crates/api/src/admin/world-map.txt`, Natural
Earth (public domain, see `NOTICE`), rebuilt with `scripts/build-world-map.py`. Requests with an
unknown country (`??`) and codes that have no shape are counted beside the map, not dropped.
`ENGINE_SERVER_LOCATION=lat,lon` (decimal degrees, for example `52.5,13.4`; optional, an invalid
value stops the start) adds a curved line from each country's centre to the server, thicker for
more requests; unset, no lines are drawn and the page says so. The location is never guessed. A
country on the map or in the table is a link (`/access?days=N&country=XX`) that narrows the
busiest-resources list to the resources with requests from it, counting only those requests;
the report keeps countries per resource, so this needs no new data. It carries no client address
and no city (the traffic endpoint has none). The engine keeps up to 250 countries per resource and in the totals; the
engine used to keep ten, and the map shows only the countries the API sends. Fetched on
demand, the last report of each range kept in `engine.admin_copy` and shown with its date when no
newer one can be fetched, cached in memory for 5 minutes per range, 5 s timeout (10 s for 30 days), one request set
at a time. None of these pages ever waits for Coolify or the traffic endpoint: a cold cache shows
a loading note with a 3 s reload while the fetch runs in the background, and an old answer is
shown while a new one is fetched.

## Çalışma kaydı (runtime logs)

Two logs, two names: **Derleme kaydı** is what a build printed (tab "Yayınlar"), **Çalışma kaydı**
is what the running containers print. Each page links to the other.

`engine-api` has no Docker access and Coolify's API refuses logs for its token, so the source is the
log collector that already runs on the server (`app_logs.py`, installed by the platform; about 2 s
behind live, kept while the project exists, old days fetched from remote storage). It is read
through `ops/app-logs/`: `engine-app-logs.socket` (`/run/engine-app-logs.sock`, `root:engine` 0660,
at most 4 connections) starts one hardened root process per request. One JSON line goes in (at most
4 KB, 5 s), one JSON document comes out (`days`, `tail`, forward `read`); log text never goes to the
journal. `tail` is the newest 1000 lines or 512 KB of a day over all containers, read from the end
of the files; a sealed `.gz` part has no end to seek to and is streamed once with only those lines
held. The API takes at most 2 MB per answer, 2 at a time, and gives up after 30 s.
`ENGINE_APP_LOGS_SOCKET` unset: the tab says the feature is off
([prod-install.md](prod-install.md), step 22).

- **Who:** the `admin` scope, like build logs. The resource must be one the inventory, the copy or
  the engine knows. Keys are the Coolify uuid or the engine id `dv-<12 hex>`; other engine ids are
  not collected.
- **Shown:** newest lines at the bottom with UTC time, short container name (one colour per
  container, so the old and the new one of a redeploy differ) and a mark on stderr. The page opens
  at the last 200 lines of the newest day; `/static/logview.js` asks for it again about every 4 s,
  adds the new lines, and waits while the reader has scrolled up or the tab is hidden. Scrolling up
  fetches 500 older lines at a time (`until=<time>`), on into earlier days. Day selector, container
  filter, "Günün başı" with forward pages of 500 lines (by container, then time).
- **Every log box** (this one, build logs, the live stream): search, colours by level and by token,
  copy, download, full screen. An application's own ANSI colours are not shown: the scrubber drops
  escape codes, they can split a secret's name from its value. Without a script the text is there.
- **Scrubbing** is the build log's (`admin/scrub.rs`), with the application's variable names. It is
  applied to what one page shows: a private key block whose first line is on an earlier page is not
  recognised as a block.

Reader test: `APP_LOG_MODULE=/path/to/app_logs.py python3 ops/app-logs/test_engine_app_logs.py`; the
same variable makes `cargo test -p api --lib` drive the real reader from the Rust client.

## The corner of every page

`/now.json` (`admin/now.rs`, drawn by `/static/now.js` every 5 s while the tab is visible): how busy the cores were since the last look (never above 100 %), the 1, 5 and 15 minute load averages (warn above the core count, bad above twice it),
memory and disks of the host `engine-api` runs on, and the queued or running builds of the engine
and of Coolify (`GET /deployments`, 3 s at most; no answer is said, not hidden). All tabs share one
answer of at most 4 s. No log text and no owner.

## Şu an, Olaylar and Geçmiş

`/suan` (first menu entry, where a login lands; the map stays at `/`) lists only problems, most
serious first, each with one button: an engine component down; an app not running, restarting in a
loop (Docker says `restarting`, or 3 crashes within 15 minutes) or failing its health check; a
disk at 90 % or more; a memory kill in the last 24 hours; a failed last deploy (with the sentence
of `explain.rs`); a failed or late backup; a release under way for over 30 minutes; a disk at
80 % or more; Coolify not answering. Coolify resources count when their status says restarting,
degraded or running unhealthy, or their newest copied deployment failed (as old as the last copy);
a bare `exited` may be a stop by hand and counts for nothing. Host containers that are not the
engine's count when restarting or unhealthy, from the topology snapshot when it is under 3 minutes
old. Workloads stopped by hand or asleep are never listed. With nothing to show: "Her şey yolunda",
apps running, last deploy, last backup. The page asks again every 30 s while visible
(`follow.js`, `data-every`). The menu badge is `problems` in `/now.json`, recounted at most every
30 s and without asking the controller for a new host snapshot. All `read`.

`/events` and `/workloads/{id}/events` (tab "Geçmiş") merge releases, container events, state
changing audit rows (restart, stop, start, rollback, deploy, settings, variables by name,
backups), backups and failed task runs; newest 100. Who did it is shown to `admin` only, like the
audit log. The workload page also shows which settings and variable names each deploy changed, and
CPU and memory charts (24 h and 7 d, server-rendered SVG, dashed limit line). `/server` has the
server's charts and "Diski ne dolduruyor": Docker's images, build cache and volumes (15 largest
with their owner), container log sizes and free space, collected by the controller while a page
is open.

## Canvas, Customers and search

**Canvas** (`/`) is read-only. The server sends nodes and links as JSON (embedded in a
`<script type="application/json">` block with every `<` escaped, refreshed from `/canvas.json` every 30 s
while the tab is visible and on focus); `/static/topology-layout.js` (pure layout) and `/static/topology.js` (cards, camera, input) lay them out and draw them, setting text only
through `textContent`. Zones are customers (`unknown` for resources the owner lookup does not know); inside a
zone, groups are Coolify project / environment. Cards show name, status, first domain, owner, requests 24 h
and the containers of the resource. Links are derived, never edited: application to the databases of the same
environment and customer, and edge to every application with a domain. All links are drawn by default (thin,
muted, 1.25 px whatever the zoom); the hovered or selected card lights its own links and fades the rest. The
edge-to-application links share one trunk per zone (edge to the zone's top-left port, then a fan inside the
zone). A `links` button hides them (`localStorage` `engine-canvas-links`). Zones are packed in a 2D grid whose
shape follows the board (shelf packing, widest-fit by aspect ratio; edge and engine first, `unknown` last) and
sized by their content. Cards and whole zones (by the header) can be dragged (4 px threshold, any zoom, a card
stays in its zone); positions live only in the browser (`localStorage` `engine-canvas-pos:<path>`, 300 ms
debounce, at most 1000 entries) and `reset layout` clears them. Nothing is sent to the server or Coolify. Camera: one world element with `translate/scale`, left-drag on empty space and
middle-drag pan (4 px threshold), the wheel pans, ctrl/cmd+wheel and pinch zoom around the cursor, 25-200 %,
buttons and ctrl/cmd +/-/0 step 1.2, fit uses 48 px padding (88 px at the bottom, for the toolbar); the camera is kept
in `localStorage` `engine-canvas-view:<path>`. Clicking a card selects it and opens a side panel (details,
domains as links, owner, traffic, links, Open); a quick double click opens the detail page; Esc closes. Filters
`?customer=` and `?project=` and a highlight box (Enter fits the matches). Without script the same data is a
plain list. Nothing on the page posts anything.

**Canvas views and evidence.** There is no application to database wire without evidence: a DeployVera
record (`links` on database entries of the owner lookup, `via` `managed` or `connection`) or the app's container
environment naming the database's resource uuid (`via` `env`, found by the controller's slow pass; only the
yes/no relation is stored, never an env name or value). The side panel lists the via; a database without
evidence says `Connected apps: none recorded`. Two views, `Edge` (default) and `Customers` (`?view=`, kept in
`localStorage`). `Edge` is a hub with its clusters in rows on its left and right (the layout is pure and deterministic, in
`/static/topology-layout.js`; fixed card sizes, nothing measured, no live number in the ordering). Platform
lanes come first, then customers by height (`unknown` last); the number of clusters per row and side is the one
that makes the whole board closest to 16:10. A cluster is the customer card on top of a frame; below it one
labelled block per **service** (see below) and in it the projects in a column and the databases linked to them in
a column beside it, so the project-to-database curves stay in the gap between the two. A block with many
projects wraps into several columns and the frame is never taller than twice its width (the squarest wrapping
wins). Nothing is drawn from the customer card to each of its projects: the frame and the blocks say who
belongs where. Every row has a gap above it that carries the links of the clusters further out: the hub to a
soft curve, a flat run along that gap, a soft curve into the customer card, always leaving and entering sideways,
so no link crosses a card; each link has its own port on the hub, its own turn and its own lane, so no two links
lie on top of each other (they may cross). The thickness and brightness of the hub-to-customer link follow the
customer's traffic. Every customer is open by default, a chevron collapses it (`collapse all` / `expand all`,
`engine-canvas-collapsed`). Our own processes are always-open lanes (groups DeployVera: Coolify project
`DeployVera` with no owner; Coolify: core containers; Engine: `engine*` containers and workloads; Host
helpers: tailscale, loopback), read from the host snapshot; the Host board's By-customer view lists the same
lane first. The camera opens on everything when that is readable, otherwise at 55 % round the hub (`hub` brings
that view back; `fit` shows everything, with 88 px kept free at the bottom for the toolbar); a double click on a
customer card zooms to its cluster (on any other card it opens the detail page). `Customers` packs the zones in
a 2D grid, cards and zones can be dragged (browser-only, `engine-canvas-pos`, `reset layout`), links are on by
default (`links` button).

**Services on the map.** A service (hizmet) is the customer's plan that owns projects and databases and shares
one pool of cpu, memory and disk. The owner lookup already returns it per resource as `service_label` (the
`label` of the DeployVera service the deployment or the database belongs to), and the Canvas JSON
puts it on every node as `service`. When any card of a customer has one, the Edge view draws one block per
service, labelled with it, and a block `No service` for the cards without one; a customer with none keeps the
plain `Projects` / `Databases` blocks. Cards are grouped by the label only (`service_label` is a display
label, not a key: two services of one customer with the same label would share a block). A node may also carry
an optional `service_id`, which is then the grouping key and `service` only the label; the owner lookup does not
send one yet, so adding `service_id` to the `/internal/engine/owners` answer (and passing it through `owners.rs`
and `canvas.rs`) is all it takes to tell same-named services apart. A project-to-database link whose ends are in
different blocks is still drawn, but may cross cards.

**Customers** (`/customers`, `/customers/{code}`): one row per customer from the owner cache (containers,
running, apps, dbs, domains, requests 24 h; search and sorting by query string). A customer page lists the
Host cards of its containers and its Coolify resources with domains as links (`https://`, new tab,
`rel="noopener noreferrer"`; anything that is not a plain domain or an http(s) URL stays text), repository,
status, last deployment and traffic 24 h / 7 d. **Search**: the top-bar box (`/search?q=`) finds customers,
domains, engine workloads (id, host, tag; customer for an imported `cf-` one), Coolify resources and containers; the Host search also matches domains and the Coolify name (joined
by the container's resource uuid), and Host cards show the Coolify name as the title with the container name as
the small line and the first domain underneath.

## Veritabanları

- **A database's own page** (`admin/dbtools.rs`): the tools are POSTs under
  `/workloads/{id}/database/…` and `/workloads/{id}/backups/…`, `admin` scope, audited. The upload is
  the one multipart form: its `csrf` field must be the first part, because only the head of the body
  is read before the file is streamed to disk. `/static/copy.js` adds the copy buttons; without
  script the values are selected by hand.
- **Yeni veritabanı** (`/workloads/new/database`, `write`): id, engine and version (from
  `DatabaseEngine` in the contract), memory and CPU limit. It calls `workloads::create` without a
  password, so the engine generates one. The spec has no backup settings: the schedule is set on the
  database's "Yedekler" tab. The database runs after "Yayınla".
- **Veritabanı bağlantıları**, on an application's environment tab (`POST /workloads/{id}/databases`,
  `write`): adds an entry to `spec.databases` through `workloads::update`; the engine composes the
  URL at deploy (docs/databases.md). The default name is `DATABASE_URL`, `REDIS_URL` or
  `MONGODB_URL`. If the name is already a stored, linked or shared variable, the workload id must be
  typed. "Bağlantıyı kaldır" (`POST /workloads/{id}/databases/{database}/unlink`, `write`, the
  application's id typed) removes the entry and nothing from the database. The network closes at
  once; the variable goes with the next deploy or restart.
- **Bağlantı bilgileri**, on a database's page: host, port, database name, user and the linked
  applications. No password and no URL.

## Mutating actions

The container actions above are the first mutating routes. The rule stands for every later one:

**No mutating route may be added without the CSRF token.** The mechanism is a layer, not a call
each handler must remember: a route that changes anything (any method but `GET` and `HEAD`) is
added to the signed-in router in `admin/mod.rs`, which `require_csrf` covers, and its form is
built with the layout's token (`pages::csrf_field`, or `pages::Viewer::csrf` from `page`). A route
added outside that router, or a mutating `GET`, breaks the rule and is a review failure. Further
rules for those handlers: check the scope of the signed-in token for the action (`read` is enough
to look, not to change), write one audit row per action through the same code as the management
API, never put a secret or an environment value on a page, and answer the form with a redirect so
a reload does not repeat it.

## Bildirimler and Ortak değişkenler (contract 24)

`/settings/notifications` and `/settings/shared`. Reading needs a signed-in token, every change the
`admin` scope; there is no `/v1` endpoint, so a runtime token reaches neither.

- **Channels:** Discord (`https://discord.com/api/webhooks/...`), Slack
  (`https://hooks.slack.com/...`), Telegram (bot token and chat id), generic webhook (JSON with
  `event`, `workload`, `name`, `release`, `time`, `link`, `text`, and
  `X-Engine-Signature: sha256=<HMAC-SHA256 of the body>`). At most 20. Addresses and keys are
  sealed, never shown again and never logged.
- **Events and repeat limit** (per channel and workload): deploy failed (10 min), deploy succeeded
  (1 min, off by default), backup failed or overdue (60 min), scheduled task failed (60 min), disk
  below the warning level (6 h), crashed or unhealthy after being live (60 min).
- **Sending:** `engine-api`, every 10 s, 5 messages a pass, 5 s timeout, up to 5 tries (after 2,
  4, 8, 16 minutes). It reads the last hour of releases, backups, task runs and the node row. The
  controller queues only `unhealthy` (once a minute), because the API has no Docker access.
- **Destinations:** HTTPS only; the name is resolved, refused unless every address is public
  (no loopback, private, link-local, metadata or carrier-grade NAT), and that address is connected
  to. No redirects; only the status line of the answer is read.
- **Shared variables:** server-wide sets, attached per workload on its "Ortam değişkenleri" tab
  (engine workloads belong to no project). Applied at the next deploy or restart.

## Hazır servisler, Yeni servis and the Servis tab (contract 25)

`/workloads/new/service`, linked from Projeler, is the gallery of ready services; it needs the
`admin` scope. Cards (name, one sentence, memory, the project's site, a licence note where the
licence restricts offering it to customers) can be searched (`q`) and narrowed to a category
(`kat`). "Kur" (`?template=id`) asks for a name, a domain and only what a person must choose, such
as an admin e-mail and password. "Kur ve yayınla" (`POST /workloads/new/service/{template}`) makes a
stored-text Compose workload with its variables in one statement and queues a deploy. Generated
secrets are 64 random hex digits and are never shown. A template with any secret is refused while
`ENGINE_SECRET_KEY_FILE` is not set. The installed text starts with `# hazır servis: <id>`; while it
does, the Servis tab shows the "Kurulumdan sonra" notes (first login, what to back up). Compose
volumes are **not** covered by the engine's backups.

A template is a folder of `crates/api/src/admin/templates/`: `compose.yml` (named volumes only,
exact image tags, `mem_limit` and a health check on every service) and `meta.json` (card, routed
service and port, variables as `generated`, `asked` or `fixed`, notes, source URLs and the date they
were read). A new folder is also added to the list in `admin/gallery.rs`; its unit test runs every
template through the compose policy. Changing a template does not touch installed services.

The raw form (`?template=bos`, or `?template=id&metin=1` pre-filled from a template) has a name, the
text, the addresses (one `service:port host host` per line) and the variables (`NAME=value` per
line). Saving it does not deploy: add the files, then press Yayınla.

Such a workload has a "Servis" tab with the text, the addresses and the files. Everyone who can sign
in reads the text and the names and sizes of the files; changes need `admin`. Changing the addresses
or deleting a file asks for the workload's name. "Aç ve düzenle" (`/workloads/{id}/files/open`) shows
one file's content in a form, to `admin` only; every opening is an audit row.
When the live release runs another text (after an edit or a rollback), the tab shows that one too.
Its general tab has no "Ayarları düzenle"; limits and other fields of the spec are changed through
`PATCH /v1/workloads/{id}`. The handlers are those of [management-api.md](management-api.md), and
every attempt is in the audit log.

## The Git tab (contract 28)

`/workloads/{id}?tab=git`, for every workload with a git source. Reading needs `read`, the buttons
need `write`. Handlers are in `admin/git_routes.rs`, drawing in `admin/git_view.rs`; both use the
functions behind [`/v1/workloads/{id}/git`](management-api.md#private-repositories-and-deploy-on-push).

- **"Depo erişimi".** For an https address, a field for an access token. For an ssh address, "Anahtar
  oluştur", then the public key with a copy button and the steps for GitHub, GitLab and Gitea; for
  a server the engine does not know, reading and confirming its fingerprint comes last. "Bağlantıyı dene" opens
  a page with the branches or with what went wrong.
- **"Otomatik yayın".** On and off, the address to paste, the secret (on the page right after switching on or
  renewing, and never again), watch paths, and the last 20 deliveries with their result.
- After a rollback every tab of the workload shows that deploy on push is paused, with "Devam ettir".
- Without `ENGINE_SECRET_KEY_FILE`, or without the hook listener, the card says which step of the
  installation is missing and draws no button that would fail.
- **"Önizlemeler".** The [previews of pull requests](management-api.md#previews-of-pull-requests): the switch, one
  line per open or refused preview (number, title, address, last push, state, "Yayınları", "Sil"), and the
  preview variables, by name only. When something is not set up, one sentence names the first missing
  thing and there is no switch. Drawing and handlers are in `admin/previews_view.rs`
  (`POST /workloads/{id}/previews/{on|off|remove|env|env-remove}`). A preview's own page says which application
  it belongs to and has no buttons. Lists, search and "Şu an" leave previews out; the tile of an
  application says how many are open.
- "Dalları getir" in the deploy dialog and in the source form fills the branch field's suggestions
  (`POST /git/branches`, `static/git.js`). Without JavaScript the branch is typed.

## Kolay kullanım

**Menu.** Daily pages first, then settings, server, and "Coolify'dan taşıma" last.

**Command palette.** "Ara" in the top bar or Ctrl+K / Cmd+K (`/static/kolay.js`). `GET /palette.json`
is fetched once per page load, on first open: pages, workloads with their tabs and hosts, Coolify
resources, customer codes and e-mails. No value of anything is in it, and it holds only what the
session may open (no tokens, audit or create pages below their scope). Matching ignores case and
Turkish letters. "Yayınla: x" and "Yeniden başlat: x" are links to `/workloads/x#deploy|#restart`,
which only open the page's own dialog. A `<dialog>` with a combobox and a listbox.

**Forms.** With the script, a refused POST leaves the page as it is: the message appears next to the
input named by the answer's `data-field`, which gets focus. What was typed never leaves the browser
a second time, so secrets are kept without being echoed. Without the script a refusal is its own
page, as before. Long forms warn before unsaved changes are lost.

**Environment.** "Değerleri göster ve düzenle" (`POST /workloads/{id}/env/reveal`, `admin`,
audited, `no-store`; not for databases) shows the workload's own variables as a table and as `.env`
text. `POST .../env/edit` (`admin`) writes what differs; a name taken out of the text is removed and
needs the workload id typed. The text view is left out above 20 KB; variables with an empty value
are not in it and are not touched. `POST .../env/preview` answers with names only (added, changed,
removed). "Kilitle" (`POST .../env/lock`, `write`) makes a name write-only for good: no page shows
its value and there is no unlock, also after the variable is removed and added again. A lock hides a
value from the admin UI only: who may deploy can still print it from the application.

**Confirmations** (with the consequence written): deleting a notification channel and a shared
variable (type the name), detaching a shared set, removing a backup schedule, a redirect or a header
rule, and turning deploy on push off.

**Refresh.** Task runs, backups and restores under way refresh in place (`follow.js`).

**Notifications.** E-mail needs `ENGINE_SMTP_HOST`, `ENGINE_SMTP_USER`, `ENGINE_SMTP_PASSWORD`,
`ENGINE_SMTP_FROM` and optionally `ENGINE_SMTP_PORT` (465: TLS; other: STARTTLS); without them the
channel is refused. "Deneme gönder" sends at once. A workload can be muted on its Ayarlar tab
(`POST /workloads/{id}/mute`, `admin`). A sent failure is followed by one "Düzeldi" message: a failed
deploy by a later successful one, a backup or task by a later success, low disk by free space, an
unhealthy application after 10 quiet minutes with a live release. While an unhealthy, backup, task
or disk problem has not recovered, repeats are held back for 24 hours. Three or more crashes of a
container count as unhealthy.

**Yedek hedefi** (`/settings/backup-target`, `admin`): the bucket for copies of backups. Kaydet,
"Bağlantıyı dene" (`POST .../test`) and "Hedefi kaldır" (`POST .../delete`). The secret key is
write-only; left empty it stays. Without `ENGINE_SECRET_KEY_FILE` there is no form, only the reason.
On a workload's Yedekler tab each backup shows its copy ("Uzakta da var", "Yalnız uzakta", …) and the
button "Uzağa kopyala"; İndir on one that is only in the bucket fetches it first. Failing copies are on
"Şu an" and are the notification event "Yedeklerin uzak kopyası alınamıyor".
See [databases.md](databases.md#copies-in-a-bucket).

**Rapor indir.** `GET /workloads/{id}/report.txt`: state, hosts, variable names, last release, error
explanation, last 60 build and 100 run log lines. Every value the workload is given (4 characters or
more) is blanked, then the log masker runs. A Compose application's run log is not included.

## Parçalar, Komutlar, Diskler and İmaj depoları (contract 32)

- **Parçalar** (`/workloads/{id}?tab=parts`, Compose workloads): state, image, uptime and restart count
  of each service, a link to its log, and Başlat, Durdur, Yeniden başlat (`deploy` scope). Each dialog
  says what will happen. Stopping a part with an address asks for the workload's name. The page asks
  the controller once when it opens, at most 6 s, and does not refresh itself.
- **Çalışma kaydı** of a Compose workload has one link per part (`/workloads/{id}/logs?service=web`).
- **Görevler ve komutlar** (`?tab=tasks`): "Komutlar" are saved commands with a "Şimdi çalıştır" button,
  "Zamanlanmış görevler" also have a time. In a Compose workload the form asks which part runs it.
  A name belongs to one of the two lists: saving a command cannot replace a task's schedule.
- **Diskler** (`?tab=volumes`): place, size and last backup of each volume. "Dosyalara bak"
  (`/workloads/{id}/volumes/{volume}`, `admin`) lists directories and downloads one file at a time.
- **İmaj depoları** (`/settings/registries`, `admin`): add, test and delete registry logins. Without
  `ENGINE_SECRET_KEY_FILE` there is no form, only the reason.
- **Çöp kutusu** (`/settings/trash`): applications, services and databases deleted here in the last 7
  days. "Geri al" (`POST /workloads/{id}/trash/{entry}/restore`, `write`, and `admin` for a service with
  a stored Compose text) brings back settings, variables, files, tasks, the backup schedule, links
  and git access under the same name, and deploys what was live: the last image, or for a Compose
  workload the last live commit. A workload that was stopped stays stopped. The page after a delete
  has the same button. A domain, link, shared variable set or VPN port that is no longer free is left
  out and named on the answer page. A name in use, or a node without room, refuses the restore and
  the entry stays. "Kalıcı sil" (`.../purge`) needs the name typed. No volume is deleted, here or
  after the 7 days. `cf-*` workloads do not go to the trash, and their delete dialog says so. While
  a database's password is being changed, it cannot be deleted.

There is no terminal. [security-review.md](security-review.md) says what one would need.

## Licence note

Coolify is Apache-2.0 (checked against its `LICENSE` file on 2026-12-20; it has no `NOTICE` file). Apache-2.0
may be combined into this FSL-1.1-ALv2 project. The views are **reimplemented** from how Coolify's
screens are organised and what an operator needs from them; its Blade and Livewire files are of a
different stack and are not copied. Should any file or text be adapted, it carries the header
comment and gets a `NOTICE` entry in the form [CONTRIBUTING](../CONTRIBUTING.md) describes.

## Changing an application (through the DeployVera API)

The engine still writes nothing to Coolify or to the platform database. With
`DEPLOYVERA_ADMIN_ACTION_TOKEN` set (and the owner lookup configured), the resource page of an
application (`/workloads/coolify/{uuid}`) asks the DeployVera API to make the change:

- **Unlock first.** Enter a platform admin's email and current 2FA code. The API answers with a
  grant that lasts 10 minutes. It is kept only in your session in the engine's memory: not in a
  cookie, the page, the database or a log. Logout, expiry or a `LOCKED` answer drops it. The email
  and code are passed on and not kept.
  With `DEPLOYVERA_ADMIN_NO_UNLOCK=true` this step is left out ([prod-install.md](prod-install.md));
  only for a page that the VPN alone can reach.
- **Controls** (admin scope only): Deploy, Restart, Stop (type the application's name), Start in the
  top bar; branch and auto-deploy under General; add, replace or remove a variable under
  Environment; Roll back under Deployments. Databases and services keep the container switches,
  and so does the Host page of a single container.
- **Variable values are write only**: never shown again, logged or put in the audit log, which
  names the variable only. The platform's answer says whether it restarts the application or a new
  deployment is needed.
- **Answers.** Each change is one request; while one runs, another for the same application is
  refused. If no answer arrives in 20 seconds the page says the result is unknown: check
  Deployments before trying again. Nothing is retried by itself.
- Every attempt is a row of the audit log (`/coolify/<uuid>/<action>` and the outcome). Thirty a
  minute per token, unlock tries included. Resources in `ENGINE_PROTECTED_RESOURCES` take none.

The API side: `POST .../admin/unlock` and `.../admin/actions` next to the lookup's `/owners` URL,
on the same internal address, with the engine's own secret as bearer token.

## Application settings and tags

The create and settings forms also have the two deploy commands, the www redirect, the Dockerfile
target stage and tags ([management-api.md](management-api.md)). A command's timeout is kept; change
it through the API. Tags show on the project list and on "Tüm kaynaklar", and both searches match
them.

The import also copies install, build, start, pre-deploy and post-deploy commands, the www redirect
(only when Coolify has both names) and the Dockerfile target. The preview says that a command
exists, never what it is; commands are read from the application's own page and are not stored in
the inventory copy. Coolify returns commands only to tokens that may read sensitive values (seen in
`ApplicationsController::removeSensitiveData` of its `v4.x` branch), so with a `read` token they
are missing: the page says so and the engine's fields are left as they are.

## Projects, tags, bulk actions and copies (contract 35)

`admin/organize.rs`, `admin/bulk.rs`, `admin/clone.rs`. Engine workloads only; Coolify projects
are shown as before.

**Projects.** `/projects` has "Projelerim"; `/projects/own/{id}` groups a project's workloads by
environment ("Canlı" first). Creating, renaming, deleting and moving need `write`. A workload is
moved from its general tab; an empty environment means "Canlı", any name up to 30 characters works,
and an environment exists while something is in it. Only an empty project can be deleted. A
`dv-*` workload cannot be moved: its project belongs to the DeployVera platform, which the engine
has no name for, so the card only says so.

**Tags.** `?tag=` on `/workloads` and on a project's page, with one chip per tag; no script needed.
The general tab edits the tags of any workload, including a stored Compose service (which needs
`admin`, like every change of one). The platform replaces the whole spec when it updates a `dv-*`
workload, so tags set here can be lost there.

**Bulk actions** (`deploy` scope): "Yeniden yayınla", "Yeniden başlat", "Durdur", "Başlat" on
ticked rows. "Hepsini seç" (`?pick=all`) leaves customers' workloads, databases and protected ones
(`cf-<uuid>` of `ENGINE_PROTECTED_RESOURCES`, and names like `engine-*`) unticked. `/bulk/review`
lists what will be affected and changes nothing; `/bulk/run` does it, one result line each. At most
20. Databases are never stopped in bulk, and a stop needs "durdur" typed. Each item has its own
audit row, the same as its single button. A deploy only queues a release, so the build slots limit
what builds at once; a resent confirmation reuses the releases of the first (`client_request_id`).

**Kopyala** (`/workloads/{id}/clone`, `write`; "Hemen yayınla" also needs `deploy`): a new workload
with the source and settings. Not taken: domains (new ones can be typed; a Compose route without
one is dropped), disk and database data, git access and push deploy, backup schedules, notification
mute, maintenance mode, www redirect, `cgroup_parent`, VPN port, a user name or password inside the
source address. Variables, locks, shared sets (`admin`), Compose files and database links come only
when ticked. Scheduled tasks come switched off. A database gets a new password. Without
`ENGINE_SECRET_KEY_FILE` nothing secret is copied, so a database cannot be copied either. The copy
is made with 0 replicas; if filling it fails it is removed. `dv-*` workloads cannot be copied, and a
new id cannot start with `dv-` or `shadow-`. A crash in the middle leaves a stopped copy: delete it
and copy again.
