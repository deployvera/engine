# Scale to zero for free-plan apps (slice 3i)

Design, 2026-12-20, decisions by marketing on the founder's delegation. A prototype exists behind
`ENGINE_SLEEP=true` (see [Spike results](#spike-results) at the end); with the flag off nothing
changes. Not built: everything under "Not done".
Intent: "never sleeps" is the paid differentiator (Studio); free apps sleep. The sleep
infrastructure lives in the engine, not in Coolify, and fits the resource rule of
[roadmap.md](roadmap.md): near zero idle overhead and **no resident process per app**.

The engine knows no plans. The platform sets two values per workload through the management API:
`sleep_after` (seconds without requests; unset means never sleeps) and, for workers without an HTTP
port, a daily runtime window (below). Free sets them, Studio leaves them unset.

## Decisions

| Item | Decision |
|---|---|
| Idle timeout, web apps | 15 minutes without requests (market standard; Render uses 15). A per-plan setting. |
| Wake, web apps | The splash page appears within 1 second and shows live progress; target total wake under 10 seconds, then the held request is served. Reasons recorded: Miller 1968 and Nielsen's 10 second attention limit; progress indicators make waits more acceptable (Myers 1985); tolerable waits without feedback are about 2 seconds, longer with feedback (Nah 2004). |
| API clients | The request is held up to 10 seconds, then `503` with `Retry-After`. |
| Workers without an HTTP port, free plan | 12 hours of runtime per day inside a window the owner picks in the panel (default 08:00 to 20:00 in the owner's time zone, UTC if unknown). The panel states the window and "Studio runs 24/7". The number is a judgement (precedent: Heroku's old free tier, about 550 to 1000 hours a month), so hours and default window are per-plan settings the platform passes, never constants. |
| Webhook-mode documentation | Yes: Telegram `setWebhook` and Discord HTTP interactions point at an engine URL, so such bots sleep and wake like web apps and need no window. Bots that hold a persistent connection (Discord gateway) cannot be woken this way and use the window. |
| Existing free apps (grandfathered) | Sleep and the worker hour budget apply only to free workloads created **after 3i goes live**. Workloads that exist at that point keep running as today, without sleep, until a new decision is made with **at least 60 days' notice**. Implemented as the per-workload policy the platform passes (`sleep_after` unset means never sleeps), **not** as a date check inside the engine: the engine stays free of plan and date logic. |
| Uptime monitors | Their pings may keep an app awake, but wake-ups by known monitor user agents count against a daily cap (a setting). Past the cap those requests get `503` with a short body and a header saying the free app is asleep, and wake nothing. Never a fake `200`. |

## Design

- **Idle detection (inbound).** The edge already owns the routing table. Caddy's per-host request
  counters are read on the existing resync (30 seconds), not per request and not per app; open
  connections (websockets, streams) count as activity. One `last_active_at` per workload is written
  only when it changes (kilobytes for a hundred apps, no new wake-ups). To be verified in a spike
  (Caddy per-host metrics, behaviour of the route flip) before the slice is built.
- **Sleep.** When `now - last_active_at > sleep_after`, the controller (same level-triggered loop)
  sets the workload to `sleeping`, **stops but keeps** the container (it keeps its disk, uses no
  memory, starts fast), and the edge points the route at the waker. Checkpoint-restore is not used
  (too fragile).
- **Wake.** The waker is a small listener inside the edge daemon. It holds the request, marks the
  workload wanted (a `NOTIFY` into the existing work queue), the controller starts the container,
  the health gate passes, the route flips back, the waker forwards the held request. Browsers
  (`Accept: text/html`) get the splash page at once, with a small status feed (waking, starting,
  health check, ready), and reload when ready. Held bodies are capped (about 1 MiB). The
  start-up cost is the app's own boot plus one Caddy reload (about 100 ms at 1000 routes,
  [bench.md](bench.md)).
- **Windowed workers.** Start and stop are timers set to the next window edge (no polling); the zone
  is an IANA name and daylight saving time is handled; outside the window the worker stays stopped
  (no manual "run now" in the first version).
- **Protection of the shared server.** A limit on concurrent wakes, a minimum awake time after a
  wake, a wake-rate cap per app against crawlers and ping storms; the same limit also bounds the
  wake storm after an engine or Caddy restart.
- Databases and volumes do not sleep with this feature.

## Measured against the budget

The waker adds a listener and a small table to the edge daemon (7 MiB today). The change that adds it
reports the idle total against [bench.md](bench.md) in the same pull request; "wake under 10
seconds" is a line of the benchmark for each sample project.

## How the prototype works

- Schema 6 adds `sleep_after_secs` (NULL: never sleeps), `asleep` and `last_active_at` to
  `engine.workloads`. Policy is set through `contract::store::set_sleep_policy` for now; there is no
  HTTP API field yet.
- **Edge.** On each sync (existing resync or `NOTIFY`, no new loop) it streams Caddy's `/metrics`,
  keeps the per-host request counters of the workloads that have a policy, and touches
  `last_active_at` of those whose counter moved or that have a request in flight. Routes of sleeping
  workloads are rewritten to the waker (`ENGINE_WAKER_LISTEN`, default `127.0.0.1:9124`, loopback
  only, refused otherwise); Caddy keeps the Host header.
- **Controller.** Level-triggered, in the same loop (`crates/controller/src/sleep.rs`). A settled
  workload (no pending release, generation applied, replicas > 0) idle for `max(sleep_after,
  ENGINE_SLEEP_MIN_AWAKE_SECS)` (default 60) is marked `asleep` and its container is **stopped, not
  removed**. Sleeping workloads are left out of normal planning, so reconcile never restarts them.
  A sleeping workload with fresh `last_active_at`, no policy any more, a queued release or a changed
  spec is woken: the kept container is started, probed on its health path every 100 ms, the routes
  move to its new published port, and only then is `asleep` cleared (one statement, one `NOTIFY`).
  A container that does not come up is halted and the normal planner redeploys the live image. At
  most two sleeps or wakes run at once.
- **Waker** (`crates/edge/src/waker.rs`). Unknown host: 404, nothing woken. Browser (`Accept`
  contains `text/html`): an immediate static page with `meta refresh` of one second (503 with
  `Retry-After: 1`, so crawlers do not index it). Everyone else: held up to 10 s, then forwarded
  straight to the app's upstream once the routing table says awake, else 503 `Retry-After: 1`.
  Request bodies up to 1 MiB (413 above, 408 for a slow sender), responses up to 1 MiB (else 502),
  at most 8 requests held at once (else 503), one wake request per workload per 2 s. The wake itself
  is a `last_active_at` update, which fires the existing `engine_work` notification.

## Open connections (the busy check)

Caddy's counters cannot see a websocket or a stream that was opened before the last configuration
load, so the controller asks the kernel instead. Before it stops a container it reads the container's
network namespace from the host (`State.Pid` from Docker, then `/proc/<pid>/net/tcp` and `tcp6`) and
counts the sockets in state `ESTABLISHED` whose **local** port is the workload's port (a connection
the app opened itself has the port on the remote side and does not count; `LISTEN`, `TIME_WAIT` and
the other states do not count either). One or more means somebody is connected: the stop is skipped
and the workload is treated as active (`touch_active`, the same clock the edge feeds), so it is looked
at again after another idle period, not on every pass, and a busy app can never occupy the two sleep
slots of a pass for ever.

Safe fallbacks, all of them "stay awake":
- `/proc/<pid>/net/tcp` cannot be read (no permission: the controller needs the rights to read the
  namespace of a Docker container, in practice root; Docker on another host, rootless Docker or a
  non-Linux host): not stopped, one log line per workload, retried after the next idle period.
- The table has no listener on the port (the pid is not the container's, because the controller sees
  another pid namespace than the Docker daemon, or the app does not listen where the workload says):
  treated as unreadable. This also guards against reading the wrong process.
- The workload has no port, or a runtime that cannot count connections (the trait default): not stopped.

What it costs and what it does not cover:
- Caddy keeps an idle connection to an upstream after a request; the controller reads it as somebody
  being connected. Caddy's default idle time is about 2 minutes (measured as more than 90 s, see below; the exact default was not read from its documentation), which made every `sleep_after` below
  about two minutes behave as if it were that long for an app that had traffic. The edge now sets
  `keep_alive.idle_timeout` to 30 s on every route (`caddy.rs`). Measured with `traefik/whoami` in
  the local gate (arm64), from the end of a request through Caddy until the app was marked asleep:
  **31.8 s** with the setting, and **not asleep after 90 s** without it (the run was cut at 90 s, so the real
  figure is higher; an earlier CI run saw 120 s). So a `sleep_after` below about 30 s behaves as
  if it were about 30 s for an app that had traffic; with the planned policy (15 minutes) this
  changes nothing. The waker's own client and the controller's probe client keep no idle connections.
- An idle websocket looks the same as an idle keep-alive connection, so an app with a connected
  client never sleeps. That is the intent (stopping it would drop the client).
- A request that arrives between the look and the stop (a few milliseconds, one database round trip)
  can still hit a stopping container; the edge's route flip has the same window. Unchanged.
- The test (`crates/edge/tests/sleep.rs`) holds a raw connection open past the policy and the minimum
  awake time and checks the app stays up and sleeps normally after the close, and keeps a slow request
  running through a Caddy configuration load.

## Spike results

Measured on GitHub's shared runners (Ubuntu, Postgres 17, `caddy:2`, Docker, image
`traefik/whoami:v1.10`), so noisy; the numbers come from `cargo test -p edge --test sleep --
--nocapture` and the idle-memory job of the pull request.

**Caddy per-host counters: usable, with three conditions.**
- JSON: `apps.http.metrics = {"per_host": true}` (marked experimental by Caddy; a per-server
  `metrics` is deprecated). The admin API serves them at `/metrics` as Prometheus text:
  `caddy_http_requests_total{handler,host,server}` and `caddy_http_requests_in_flight{...}`.
- Caddy keeps these counters **per loaded configuration**: every changed configuration load starts
  them from zero (an unchanged load is skipped and keeps them). A bare "did the counter change"
  comparison therefore mistakes a reload for traffic or hides one-request-per-sync traffic (our first
  CI run woke a sleeping app that way). The edge reads the global
  `caddy_config_last_reload_success_timestamp_seconds` in the same page: when it moved, the counter is
  the traffic since the previous load, otherwise it is compared with the last value. Covered by unit
  tests, and by the end-to-end test (an app with a request a second never sleeps; an idle one does).
- Only hosts matched by an exact host matcher get a label; wildcard routes would be `_other`, so a
  workload with a wildcard host never sleeps. A request that matches no route is not counted at all
  (checked: no series for an unknown host), so a stranger cannot grow Caddy's memory.
- Cost: `/metrics` is about 10 KB with no hosts and 16 KB with 100; the edge streams it line by line
  (one chunk and one line in memory, filtered to the hosts of workloads with a policy). Caddy's
  resident set with 100 routes: 16.2 MiB without, 16.5 MiB with per-host counters.
- Open connections: `caddy_http_requests_in_flight` shows a request or websocket in progress, but it
  lives in the same per-configuration registry, so a connection opened before a configuration load is
  invisible after it. The controller therefore does not rely on it; it looks at the container's own
  TCP table before every stop ([Open connections](#open-connections-the-busy-check)).

**Route flip.** A flip is an ordinary Caddy load (about 100 ms at 1000 routes, [bench.md](bench.md)),
and a load of an unchanged table is skipped by Caddy. In the end-to-end test the flip had already
happened by the time the held request was answered (the waker forwards to the upstream itself, so
the flip is not on the wake's critical path); the first request through Caddy after the held answer
needed no extra wait.

**Times** (kept container, already created; `whoami` starts in well under a second, a real app's boot
time is added on top):

| What | Measured (two CI runs) |
|---|---|
| Idle app goes to sleep after a policy of 3 s (edge and controller resync 1 s) | 3.3 s |
| Splash page for a browser | 1.5 to 3.3 ms |
| Controller side of a wake (start, probe every 100 ms, route moved) | 121 to 445 ms |
| Wake seen by a request held at the waker | 128 to 190 ms |
| Wake seen by a browser reloading the splash page | 162 to 487 ms |

First wake of a cold image (needs a pull) was not measured: the container is created at deploy time,
so a wake never pulls.

**Idle memory** (`scripts/idle-memory.sh`, release builds, 100 idle workloads, resident set in kB;
three runs of the same job in one pull request, so the spread is the run-to-run noise):

| | controller | api | edge | total |
|---|---|---|---|---|
| flag off, run A | 12636 | 7612 | 6940 | 27188 |
| flag off, run B | 13244 | 7584 | 7192 | 28020 |
| flag on, 100 workloads watched, 10 asleep | 13760 | 7676 | 6796 | 28232 |

The flag adds a listener and a reqwest client to the edge and one query per controller pass; the
difference is inside the noise. Threads stay at one per daemon. Worst case transient memory of the
waker under attack: 8 held requests at 1 MiB in and 1 MiB out, 16 MiB, then released.

## Not done

- Workers without an HTTP port (the daily window), and the per-plan settings that feed it.
- The management API fields (`sleep_after`) and anything in the panel; the policy is set through
  `contract::store` only.
- The splash page's live progress feed (waking, starting, health check, ready): the page only
  reloads once a second.
- The cap on wake-ups by known uptime-monitor user agents, and the 503 for them past the cap: a
  monitor that pings every minute keeps an app awake like any visitor.
- Open connections: fixed by the busy check above (an app with an established inbound connection is
  not stopped). What remains is the keep-alive floor of about 30 seconds described there.
- Websocket upgrades and streaming through the waker (it buffers, up to 1 MiB each way); only the
  first request after a wake can use it.
- Wildcard hosts never sleep; several nodes (the waker and the controller assume one).
- A kept container that fails to start is not retried; the normal redeploy of the live image takes
  over (and the route points at the dead port until it is up).
- Idle detection is as coarse as the edge's resync (60 s by default), so `sleep_after` should be
  several minutes.
