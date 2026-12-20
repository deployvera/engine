# Prior art: what we take, what we only learn from, what we leave

Goal: do not reinvent wheels. This is a review of open-source projects we looked at (2026-12-18,
read from their public repositories, nothing run). It decides, per capability, what to port or
use, what to copy only as an idea, and what to avoid. [NOTICE](../NOTICE) records every piece of
third-party code that actually lands in the repository.

## Licence rules

- The engine is AGPL-3.0-only. Code under **MIT, Apache-2.0, BSD and ISC** may be copied or
  adapted if the notice is kept. **MPL-2.0** code is used as an unmodified dependency, not copied
  into our files (its file-level copyleft would follow the copied file).
- **BSL, SSPL, source-available and proprietary licences: nothing is taken**, not even snippets
  (HashiCorp Nomad is BSL-1.1; Dokploy's `proprietary` directories use the Dokploy Source Available
  License). Ideas from public documentation are fine; code is not.
- Every copied or adapted piece gets (1) a header comment `// Adapted from <project> <path> (<licence>)`
  in the file and (2) an entry in `NOTICE` with source, licence and copyright. See
  [CONTRIBUTING](../CONTRIBUTING.md).
- This is engineering practice, not legal advice. Have a lawyer confirm before relying on it for a commercial offering.

## Projects reviewed

| Project | Licence (checked in the repo) | Language | Verdict |
|---|---|---|---|
| Coolify | Apache-2.0 (confirmed against the repository's `LICENSE` on 2026-12-20), no `NOTICE`, no proprietary paths | PHP/Laravel | Take designs and the operator-facing screens ([admin-ui.md](admin-ui.md)): reimplemented, files are not copied (different stack); any adapted piece gets the header and a `NOTICE` entry. Leave the polling and queue architecture |
| Dokploy | Apache-2.0 **except** every `proprietary` directory (Source Available Licence): 41 paths, among them SSO, SCIM, audit log, custom roles, whitelabel, licence keys, forward-auth. `enterprise.ts` files talk to a paid licence server | TypeScript, Go agent | Ideas and Apache parts only; never touch `proprietary` or `enterprise` code |
| CapRover | Apache-2.0 (copyright BigZee Ventures); GitHub shows "NOASSERTION" only because the file starts with a copyright line. Avoid its `pro` code | TypeScript | Small ideas; weakest on UI breadth |
| Kamal | MIT | Ruby | Ideas (rolling deploys, lock, rollback) |
| kamal-proxy | MIT | Go | **Best code to port**: health-gated target state machine |
| Railpack | MIT | Go | Use as a binary plus its BuildKit frontend; model its plan JSON |
| Caddy | Apache-2.0 | Go | Our edge; used through its admin API, not copied |
| Traefik | MIT | Go | Ideas only (event-driven Docker provider); open-source ACME cannot be shared across instances |
| Kubernetes / k3s | Apache-2.0 | Go | Controller patterns as ideas; `kube-rs` as a structural reference |
| Fly.io | corrosion and flyctl Apache-2.0; flyd and fly-proxy closed | Rust, Go | Ideas from public posts only |
| Nomad | **BSL-1.1** | Go | Ideas from public docs only, no code |
| Bollard | Apache-2.0 | Rust | Use as a dependency (already do) |
| Pingora | Apache-2.0 | Rust | Considered for the edge; not chosen |

## Capability by capability

| Capability | Best source | Action | Phase |
|---|---|---|---|
| **Reconcile loop** (desired vs observed) | Kubernetes controllers (`client-go/util/workqueue`, `pkg/controller/deployment`); structure of `kube-rs` | Idea, own code: level-triggered loop, work queue keyed by workload with dedup and exponential backoff, `generation` / `observed_generation`, finalizers via soft-delete. `NOTIFY` only says "look now"; a periodic full resync is the safety net because `NOTIFY` is lossy | 3 |
| **Health-gated swap, zero downtime** | kamal-proxy `internal/server/target.go`, `health_check.go`, `load_balancer.go` (MIT); Coolify `ApplicationDeploymentJob.php` wait budget `startPeriod + (retries+1)*(interval+timeout)` | **Port** the target state machine (adding, healthy, unhealthy, draining), "wait until healthy, then swap, then drain, if never healthy keep the old one"; drain cancels websockets at once and others at a deadline | 3 |
| Rolling update arithmetic | Kubernetes `maxSurge` / `maxUnavailable` (`pkg/controller/deployment/rolling.go`) | Reimplement (pure arithmetic) | 3 |
| **Node drain** | Kubernetes cordon + eviction + disruption budget; Nomad drain with deadline and migrate (ideas only); Fly cordon plus "start but do not register" for blue-green | Idea: `draining` flag exists; drain job moves one workload at a time and checks `healthy_after_move >= min_available`; nodes about to drain are all marked first | 3 |
| Edge routing config | Caddy admin API (`POST /load`, JSON fields `reverse_proxy`, `health_checks`, `load_balancing`); Coolify `fqdnLabelsForCaddy` / `fqdnLabelsForTraefik` and Dokploy's Traefik file provider as design references | Own code (already in `crates/edge`). Do not port label generation: we render Caddy JSON directly | 2 done, 3 |
| TLS / Let's Encrypt | Caddy automatic HTTPS and on-demand TLS (`apps.tls.automation.on_demand.permission` with an `ask` endpoint; the older `ask` field is deprecated); kamal-proxy `tls_on_demand_url` idea | Use Caddy; implement the permission endpoint backed by Postgres ("is this a registered domain"); test against the staging CA | 3 |
| Builds | Railpack docs `running-railpack-in-production`, `buildkit-frontend`; Coolify and Dokploy `railpack.ts` (they agree) | Drive `railpack prepare --plan-out ... --info-out ...` (exit 75 = retry, 1 = cannot plan), then build with the `railpack-frontend` through `buildx`/`buildctl` straight to the registry. Model `railpack-plan.json` in serde. Pin the CLI and frontend versions together. Single platform only | 4 |
| Build queue | Dokploy `in-memory-queue.ts` (FIFO per application, N parallel per server), CapRover "a newer queued build replaces the older one" | Idea: in-process queue per build host, replace-if-queued, per-server concurrency. Avoid Coolify's DB-row + Redis worker queue | 4 |
| **Rollback** | Dokploy `services/rollbacks.ts` (stores the image *and* a snapshot of the app configuration); Kamal (rollback = normal deploy of a kept version) | Idea: a release row holds image digest plus a spec snapshot; rollback creates a new generation from it | 4 |
| Resource limits | Coolify `generate_compose_file` mapping (`limits_memory`, `memswap`, `reservation`, `cpus`, `cpu_shares`, `cpuset`); Dokploy `calculateResources` | Trivial: apply through bollard `HostConfig` and `update_container` | 3 |
| Volume and database backups | Dokploy `volume-backups/backup.ts` (`createRestartSafeBackupCommand`: stop, tar, start) with rclone to S3; Coolify `DatabaseBackupJob`, `VolumeBackupJob` (multiple S3 targets) | Idea: restart-safe wrapper, several S3 targets, schedule plus retention; databases through native dump or replication, not file copy | 5 |
| Log collection | Dokploy websocket log handlers and Vector option; bollard `logs()` stream | Agent streams logs through bollard to the API (SSE) and to an archive; no extra shipper by default | 5 |
| Multi-server connection | CapRover `ClusterSsh.ts` hardening flags (BatchMode, 0600 identity file); Coolify ssh ControlMaster; Dokploy HMAC-signed, one-hour server-connect token; Dokploy agent that pushes metrics and opens no inbound port | Ours is not SSH: an agent per node (already). Take only the install-token idea and the SSH hardening for the one-time bootstrap script | 3 |
| Static sites | Railpack `staticfile` provider (embeds Caddy) | Our own: no containers, edge serves from disk | 5 |
| One-click templates | CapRover `captain-sample-apps`, Coolify service templates | Idea for later; templates are data, not engine code | 7 |
| Deployment lock | Kamal host-directory lock (no TTL, goes stale) | Do **not** copy; use Postgres advisory locks / row leases with a TTL (Fly machine leases are the better idea) | 3 |
| Per-node durable intent log | Fly `flyd` (public posts) | Idea: the agent keeps a small local log of in-flight operations so a controller outage never leaves half-finished work | 3 |

## What we do **not** take from Coolify

These are the problems that motivated the engine:

- **Constant polling.** `ServerManagerJob` runs every minute and fans out `ServerConnectionCheckJob`,
  `ServerCheckJob` and storage checks per server; Sentinel pushes status but polling stays as a fallback.
- **Status drift.** The database is a cache of Docker state, rebuilt by `PushServerUpdateJob`
  (about 45 KB) and `ContainerStatusAggregator`. We keep *desired* and *observed* apart and never
  guess one from the other.
- **Build queue.** Database rows with `lockForUpdate`, Horizon workers, and recovery functions such as
  `fail_unattended_deployment` that show how fragile it is.
- **Monolithic deploy job.** `ApplicationDeploymentJob.php` is about 395 KB with shell commands built from strings.

## Facts that corrected our own design

- Caddy shares certificates between instances only through shared **storage**: the core ships
  `file_system` only; Redis, S3 or SQL backends are third-party plugins (maintenance unverified).
  Plan: a shared filesystem between the two edges, or a custom `xcaddy` build. Traefik's open-source
  edition cannot share Let's Encrypt state across instances at all, which still favours Caddy.
- Every Caddy admin change re-provisions the **whole** configuration; there is no cheap single-route
  update. The edge already coalesces `NOTIFY` bursts into one full `POST /load`; keep it that way and
  benchmark reload time with a realistic route count (not measured yet). Set `grace_period` and
  `stream_close_delay` so long websockets do not stall reloads, and keep the admin API on loopback.
- Let's Encrypt limits (50 certificates per registered domain per week, 5 per identical name set)
  make the on-demand permission endpoint mandatory, and it must answer fast: it runs inside the TLS handshake.
- Bollard v0.22 sharp edges worth wrapping: exec output can end silently mid-frame, image pulls can
  stall, timeouts are not reliable (wrap calls in `tokio::time::timeout`), there is no health-check
  helper (read `inspect_container`), and `chrono` or `time` must be chosen exactly once. Open issues were not re-tested against 0.22.
- No mature Rust project covers "Docker orchestrator with agent and Postgres state". Closest finds
  (`triandamai/shipyard`, MIT, young; `gotempsh/temps`, Apache-2.0; `backmeupplz/tugport`, MIT) are
  unreviewed; skim for structure only. `joveptesg/Pier` is AGPL-3.0 under another owner: read for ideas, do not copy.
  There is no `shipyard-rs/shipyard`.

## Not checked

Rendered Traefik/Caddy label output, actual S3 upload paths, Caddy reload time at thousands of
routes, third-party Caddy storage plugin quality, trademark terms of the reviewed projects, and
how fixed the Bollard issues are in 0.22.

## Implemented so far, and what was taken

Single-server slice, 2026-12-19. Nothing below is copied or adapted source; each line says which
idea was used.

| Part | Idea from | What we did ourselves |
|---|---|---|
| Health-gated swap (`controller/src/swap.rs`) | kamal-proxy: start the new target next to the live one, route only once it answers, keep the old one when it never does, drain afterwards | Own Rust over bollard; probe is a plain HTTP GET (`<500`); also treats a restarted container as unhealthy |
| Replace queued builds (`work.rs`) | CapRover: a newer queued build replaces older ones | Done in SQL on `releases` (older `queued` rows become `cancelled`) |
| Rollback and restart as releases (`management API`) | Dokploy rollbacks (image plus snapshot), Kamal (rollback is a normal deploy) | A release row holds the image; rollback and restart enqueue a new `built` release and pass the same swap |
| Railpack build (`builder`) | Railpack docs and the integration scripts of its own repository (CLI `prepare` flags, `buildx` call with the frontend image) | Own process driver and log capture; frontend version pinned in code and CI |
| One controller per database | Common Postgres practice (advisory lock) | `pg_try_advisory_lock` at start |
| Bearer token with constant-time compare | Common practice | `subtle` crate |

The Phase 3 line "port the target state machine" in the table above was narrowed to "use the idea":
in a single-server setup the engine owns the container directly, so there is no load-balancer
target to model; the state machine will matter again when the edge or agents balance several
copies.
