# Scale to zero for free-plan apps (slice 3i)

Design, 2026-12-20, decisions by marketing on the founder's delegation. Nothing here is built.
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

## Open for the spike

Whether Caddy's per-host counters carry what is needed, what the route flip costs under load, and
what the first wake of a cold image costs on the production server's disk.
