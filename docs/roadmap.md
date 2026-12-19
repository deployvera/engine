# Roadmap

Updated 2026-12-19 with the findings of [prior-art.md](prior-art.md). Nothing here is deployed to
production; the order is chosen so every phase can run next to Coolify without touching it.

| Phase | Content | Takes from prior art | Status |
|---|---|---|---|
| 1 | Repository, architecture document, workspace, agent that follows Docker events | bollard | done |
| 2 | Schema contract, agent writes `engine.instances`, edge turns `engine.routes` into Caddy config on `NOTIFY`, AGPL licence, cargo-deny, gitleaks | Caddy admin API | done |
| 3a | **Single-server deploy loop (done, 2026-12-19)**: contract v2 (`releases`, `workload_env`), builder (git, Dockerfile, Railpack), controller (event driven, health-gated swap, restart, rollback, recovery, stop), management API subset ([management-api.md](management-api.md), "Implemented"). Runs on one host next to the edge; no agent commands yet | kamal-proxy swap idea (no code copied), CapRover replace-if-queued, Dokploy/Kamal rollback idea | done |
| 3b-3e | **Gate: new projects start on the engine** (3b done 2026-12-20: tokens, audit, TLS, build variables) ([migration.md](migration.md), [tr](tr/gecis-plani.md)): scoped tokens and audit log, Postgres TLS, build-time variables and secrets, on-demand TLS, backups and limits, `api` `runtime` flag, two-week internal pilot, rollback to Coolify per project. Runs on a separate host, not the production server | Caddy on-demand TLS, Fly/Kubernetes ideas already listed | 3b done, 3c next |
| 3f-3g | **Coolify history and logs move with each project**: read-only inventory on a restored backup copy, then `engine-import` from an export file (history as structure, logs capped and scrubbed, the rest archived) | none (own design) | planned after the inventory |
| 3 | **Controller**: level-triggered reconcile loop, work queue with dedup and backoff, `generation` / `observed_generation`, placement with drain, finalizers. **Agent commands**: run, stop, health-gated swap (target state machine ported from kamal-proxy), resource limits, per-node intent log. **Edge hardening**: routes derived from *ready* instances only, on-demand TLS permission endpoint, shared certificate storage, debounced reload benchmark. Postgres connections over TLS. Remaining after 3a: multi-node placement, agent commands, per-node intent log, TLS permission endpoint | kamal-proxy `target.go` and friends (MIT), Kubernetes patterns, Coolify wait budget, Fly leases, Caddy docs | next |
| 4 | **Builder** on a dedicated host: Railpack prepare plus BuildKit frontend into a registry (Zot), per-server concurrency, replace-if-queued, releases that store image digest plus spec snapshot, rollback from a release | Railpack docs, Dokploy `rollbacks.ts` and queue (ideas) | 3a covers git/Dockerfile/Railpack builds and rollback on the same host; remaining: dedicated build host, registry, digest plus spec snapshot | planned |
| 5 | **Static sites** served from the edge disk, **backups** (restart-safe volume backup, S3 targets, schedules), log streaming and archive | Dokploy backup wrapper (idea), bollard logs | planned |
| 6 | **Management API** (`api` crate) and contract v2 tables (`releases`, `events`, `audit_log`, `secrets`, `volumes`, `domains`, `backups`, `tokens`); operator console built on it | [management-api.md](management-api.md), Coolify screens as the bar | planned |
| 7 | **Live moves** between nodes (new copy, health, flip route, stop old) and database moves through replication; then Coolify migration: observer on the first server, second server as the first engine node, workloads moved one by one, first server drained last | [tr/mimari.md](tr/mimari.md) sections 4 and 6 | planned |

Open measurements before phase 3 closes: Caddy reload time with a realistic route count, build
time with the dedicated build host against the 60-second target, and the real cost of the agent
next to dockerd on a node with about a hundred containers.
