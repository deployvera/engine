# Roadmap

Updated 2026-12-20 (direction: shadow builds, then move everything and stop Coolify). Nothing here
is deployed to production; the order is chosen so every phase can run next to Coolify without
touching it, and every step that touches production waits for an explicit go.

| Phase | Content | Takes from prior art | Status |
|---|---|---|---|
| 1 | Repository, architecture document, workspace, agent that follows Docker events | bollard | done |
| 2 | Schema contract, agent writes `engine.instances`, edge turns `engine.routes` into Caddy config on `NOTIFY`, licence (AGPL then, FSL-1.1-ALv2 since 2026-12-22), cargo-deny, gitleaks | Caddy admin API | done |
| 3a | **Single-server deploy loop (done, 2026-12-19)**: contract v2 (`releases`, `workload_env`), builder (git, Dockerfile, Railpack), controller (event driven, health-gated swap, restart, rollback, recovery, stop), management API subset ([management-api.md](management-api.md), "Implemented"). Runs on one host next to the edge; no agent commands yet | kamal-proxy swap idea (no code copied), CapRover replace-if-queued, Dokploy/Kamal rollback idea | done |
| 3b-3d | Tokens and audit log, Postgres TLS, build variables (3b); isolation and resource hardening (3c); on-demand TLS permission endpoint, backups, health summary, reload benchmark (3d) | Caddy on-demand TLS, Fly/Kubernetes ideas already listed | done 2026-12-20 |
| 3e | **Measurement rig and security review**: idle memory in CI against `bench/baseline.json`, sample projects and `bench/run.sh`, first pass of [security-review.md](security-review.md) (14 findings). The comparison with Coolify runs on the production server in its own cgroup slice on copies of sample projects, off-peak, noisy numbers labelled so, and waits for an explicit go | none (own design) | engine side done 2026-12-20 |
| 3e-fix | Fix the security findings, starting with host overlap and image-source references | none | next |
| 3f | `api` flag (`runtime`), shadow-build hook, read access to private repositories (engine side done: token per release, `skipped_busy`, comparison on the admin Workloads page, schema v11); default host `<name>.<customer apex>` for new workloads ([customer-domain.md](customer-domain.md); the apex purchase and its Public Suffix List request are a founder decision and take weeks, so they start early) | none | planned |
| 3f-compose | **Docker Compose apps** (2026-12-21): `spec.compose`, sandboxed resolve, allowlist validator, engine-owned file, per-project network, routes to service:port, restart/rollback of the pinned file, per-service logs, purge flag; in-place deploy (blue/green is not done), schema v13 ([management-api.md](management-api.md), [security-review.md](security-review.md#compose-workloads)) | tugport and temps compose handling read as design references (nothing copied) | built, in review |
| 3g | **Shadow builds**: every new Coolify build is also built by the engine, build only, results compared against exit criteria ([migration.md](migration.md) section 4) | none | planned, needs a go |
| 3h | **Admin UI**, server-rendered, reachable only over the VPN ([admin-ui.md](admin-ui.md)); Coolify is Apache-2.0, screens are reimplemented with attribution where adapted | Coolify screens as the bar | planned |
| 3i | **Scale to zero** for free apps: idle sleep after 15 minutes, wake at the edge with a splash page, daily windows for workers without a port ([scale-to-zero.md](scale-to-zero.md)); before free apps move | Render/Heroku behaviour as precedent (ideas) | planned |
| 3j-3m | **Move everything, then stop Coolify**: inventory and import dry run on the server against a restored copy, cutover per project, databases last, stop Coolify; each stage needs an explicit go ([migration.md](migration.md) section 5, [tr](tr/gecis-plani.md)). One source of truth afterwards | none (own design) | planned |
| 3 | **Controller**: level-triggered reconcile loop, work queue with dedup and backoff, `generation` / `observed_generation`, placement with drain, finalizers. **Agent commands**: run, stop, health-gated swap (target state machine ported from kamal-proxy), resource limits, per-node intent log. **Edge hardening**: routes derived from *ready* instances only, on-demand TLS permission endpoint, shared certificate storage, debounced reload benchmark. Postgres connections over TLS. Remaining after 3a: multi-node placement, agent commands, per-node intent log, TLS permission endpoint | kamal-proxy `target.go` and friends (MIT), Kubernetes patterns, Coolify wait budget, Fly leases, Caddy docs | next |
| 3f-ip | **Visitor IP as the peer address** (`spec.client_ip_mode = "transparent"`, [management-api.md](management-api.md)): Caddy hands the request to a host-network HAProxy hop that connects to the container from the visitor's address; host rules by `ops/transparent-ip/apply.sh`; fail closed (503). Ports the platform's production design (`REAL_CLIENT_IP_DESIGN.md` of the API repository). **Out of scope here:** raw TCP/UDP port slots (a game or database port), IPv6 visitors, and a workload on a second node | the platform's own transparent web client IP (HAProxy `usesrc`, policy routing) | PR open, needs the host step and an explicit go |
| 3f | **Move customer apps off Coolify, slice 1 (stateless git apps)**: base directory and Dockerfile path, Nixpacks read as Railpack, private repositories on normal deploys, build cancel, health retries and start period, per-workload `noindex` and basic auth, per-workload build limits ([management-api.md](management-api.md)) | Coolify settings (behaviour only) | PR open |
| 4 | **Builder** on a dedicated host: Railpack prepare plus BuildKit frontend into a registry (Zot), per-server concurrency, replace-if-queued, releases that store image digest plus spec snapshot, rollback from a release | Railpack docs, Dokploy `rollbacks.ts` and queue (ideas) | 3a covers git/Dockerfile/Railpack builds and rollback on the same host; remaining: dedicated build host, registry, digest plus spec snapshot | planned |
| 5 | **Static sites** without a container, served from the edge disk (today `spec.publish_directory` runs Caddy in the app's own container; disk serving is a later idea), **backups** (restart-safe volume backup, S3 targets, schedules), log streaming and archive | Dokploy backup wrapper (idea), bollard logs | planned |
| 6 | **Management API** (`api` crate) and contract v2 tables (`releases`, `events`, `audit_log`, `secrets`, `volumes`, `domains`, `backups`, `tokens`); operator console built on it | [management-api.md](management-api.md), Coolify screens as the bar | planned |
| 7 | **Live moves** between nodes (new copy, health, flip route, stop old) and database moves through replication; then Coolify migration: observer on the first server, second server as the first engine node, workloads moved one by one, first server drained last | [tr/mimari.md](tr/mimari.md) sections 4 and 6 | planned |

Open measurements before phase 3 closes: Caddy reload time with a realistic route count, build
time with the dedicated build host against the 60-second target, and the real cost of the agent
next to dockerd on a node with about a hundred containers.

## Resource budget

The engine runs on the same server as the existing platform for now (decision 2026-12-20), so these
numbers are hard requirements and the engine runs under cgroup limits at low priority
([operations.md](operations.md)).

The founder's rule for the engine: **minimum storage, minimum memory, nothing running that does
not need to**. It ranks above feature breadth: a feature that breaks the budget waits.

The numbers below are **proposed budgets, not measurements**. Slice 3e builds the harness that
measures them; the first measurement becomes the recorded baseline in [bench.md](bench.md), and
**CI fails the benchmark when the total regresses by more than 10% against that baseline** (a single daemon moves about 15% between identical runs, so single daemons only warn). A budget
that turns out unrealistic is changed in a commit that says why, never silently.

| Resource | Budget | How it is kept |
|---|---|---|
| Engine daemons, idle memory (controller + API + edge on a single server, resident set, 100 idle workloads) | **at most 30 MB in total** (measured 27.0 to 29.8 MiB, [bench.md](bench.md); the per-daemon limit was dropped, the controller is the one to shrink) | Rust, one current-thread runtime per daemon, no caches that grow with the number of workloads, small connection pool |
| Engine daemons, idle CPU | under 0.1% of one core averaged over ten minutes, no wake-ups except Docker and Postgres events and the 30-second safety resync | Event driven; no polling loops (the architecture rule) |
| Added per app: processes | **zero** sidecars and helper containers; a workload is exactly its own container | Health probing, routing and logs are done by the shared daemons |
| Added per app: memory | none beyond the container's own limit; a shared edge and controller serve all apps | Same |
| Idle apps | Designed in [scale-to-zero.md](scale-to-zero.md), built in 3i before free apps move: pause or stop an app that has had no traffic for a set time and wake it on the first request through the edge, so an idle app costs close to zero memory | Edge holds the first request while the controller restarts the container |
| Container logs | capped per container by default (proposal: 10 MB x 3 files) | Docker log options set at container creation |
| Release logs in Postgres | 2 MiB per release (done); old releases' logs trimmed after a set count | Controller housekeeping |
| Images | live release and the previous one kept for rollback (proposal: the last three), the rest removed; layers shared through Docker's content-addressed store, no second copy in a registry on a single server | Controller removes superseded images after a successful deploy |
| Build cache | hard size cap with least-recently-used removal (proposal: 5 GiB per build host), run after every build | `docker buildx prune --max-used-space` or equivalent |
| Audit log and other tables | retention by age, default a year; everything else is bounded by the above | Housekeeping job |

Not counted in the 30 MB, but reported next to it so the comparison is honest: Postgres, Caddy and
the Docker daemon. If a smaller edge or an embedded store would change the total materially, that is
an architecture question for the founder, not a quiet substitution.

### Gaps today

Done in slice 3c (2026-12-20): container logs are capped (three files of 10 MB), images of old
releases and unused layers are removed (newest three releases per workload are kept), the Docker
build cache is capped (5 GB by default), every container has a default memory and process limit, and
build tools no longer inherit the controller's environment.

Release logs and audit entries are kept forever unless `ENGINE_KEEP_RELEASE_LOGS` or
`ENGINE_AUDIT_RETENTION_DAYS` is set.

Still open: the audit and release tables themselves are not partitioned or vacuumed beyond
Postgres's own autovacuum; the memory numbers above have never been measured (slice 3e); idle
apps are not paused yet.

Volumes for single-container workloads exist (`spec.volumes`, [management-api.md](management-api.md#volumes)):
stop-then-start deploys, never deleted by the engine. Still open: a disk quota and disk usage per
volume, backups, a way to delete or list them through the API, and a health check for servers that
do not speak HTTP (needed before managed databases).
