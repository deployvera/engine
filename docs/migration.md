# Moving to the engine, step by step

Plan, 2026-12-19. Direction from the founder: keep building the engine, move over step by step,
**new projects start on the engine first**, old projects are looked at afterwards, and the data
Coolify holds (build and deploy history, application logs) moves with them. Nothing here touches
the production server: every step below is either engine code, a design, or a read-only look at a
*restored backup copy*.

## 1. Gate: "new projects start on the engine"

### Mechanism

The panel's API (the `deployvera/api` repository, called `api` below; not this repository's `api` crate, which is the engine's management API) owns the choice, not the engine. A project gets a `runtime` value,
`coolify` (default) or `engine`. New projects are created with the value the operator has set as
default; the operator can also set it per account or per project, which is how the first pilot runs.
Flipping the default is one setting, and it only affects projects created afterwards. The engine
is driven through the management API ([management-api.md](management-api.md)); `api` stores
the engine workload id next to the project. The panel needs no second UI at first: it shows the
same status, release list and logs, read from whichever backend the project uses.

### What must be true before the default flips (checklist)

| Area | Requirement | Engine slice |
|---|---|---|
| Security | Scoped API tokens (a deploy-only token for `api`), audit log of every write | 3b, done |
| Security | Postgres connections over TLS; API behind the edge or a private network | 3b, done |
| Builds | Build-time environment variables and secrets (many apps need them to build) | 3b, done |
| Isolation | One customer's container cannot reach another's container, network or disk; containers run with dropped privileges and enforced limits | 3c, done (re-verified in 3e) |
| Resources | Log, image and build-cache storage bounded by default; per-app overhead the engine adds is zero processes and a known disk footprint ([bench.md](bench.md), budget in [roadmap.md](roadmap.md)) | 3c, done except the measurement (3e) |
| Edge | TLS certificates on demand with the permission endpoint ("is this a registered domain"), reload time measured with a realistic route count | 3d, done (numbers in [bench.md](bench.md)) |
| Operations | Engine Postgres backed up and a restore rehearsed; controller, API and edge restart cleanly; a status check that says "engine healthy" | 3d, done except the restart drill (3g) |
| **Speed (measurable)** | Against Coolify, on the same sample projects and the same hardware, the engine is not slower in any line of [bench.md](bench.md): first build, cached build, release time, idle memory, idle CPU | 3e |
| **Resource budget (measurable)** | The idle memory budget in [roadmap.md](roadmap.md) holds in the benchmark; CI fails when it regresses by more than 10% | 3e |
| **Security review (before the gate opens)** | The review in [security-review.md](security-review.md) is done, every finding is fixed or accepted in writing; `cargo audit` and `cargo deny` run in CI | 3e |
| Shared server | The engine runs under cgroup limits at low priority, builds in their own limited BuildKit, and neighbouring applications show no noticeable latency change during an engine build or swap ([operations.md](operations.md)) | 3c done, measured in 3e and 3g |
| Integration | `api` creates, deploys, reads status and logs through the engine API; the panel shows them | 3f (in `api`) |
| Proof | An internal pilot project runs for two weeks, including a bad release, a rollback, a host reboot and a Docker restart | 3g |

### Where it runs

Decision, 2026-12-20: **on the same server for now**, next to the existing platform; a separate
server, for builds or for the engine as a whole, may come later. Because the engine then shares
CPU, memory, disk and the Docker daemon with live customers, it runs under cgroup limits at low
priority, builds run in their own resource-limited BuildKit, and the pilot must show that
neighbouring applications do not notice it ([operations.md](operations.md)). The builder sits behind
one call so a separate build host changes no API ([operations.md](operations.md), section 3).
Until the engine has customers, the pilot uses its own projects and domains only.

### Rollback plan

- **Before the default flips:** nothing to undo; the engine has no customers.
- **After it flipped, a problem appears:** set the default back to `coolify`. Projects already on the
  engine keep running there; they are not forced back.
- **A single project must leave the engine:** its source is still the same git repository, so it is
  created again in Coolify from that source with the same environment variables (`api` keeps
  the variable values; the engine API never returns them, by design), deployed there, then the
  domain is pointed back (DNS record with a low TTL set in advance). The engine workload stays
  stopped for a few days, then is deleted.
- **The engine host is lost:** workloads are rebuilt from git on a new host from the engine's
  Postgres backup (desired state) and the releases' images are rebuilt on demand; data volumes do
  not exist yet, so databases are *not* moved to the engine in this phase.
- Databases and anything with persistent volumes stay on Coolify until the engine has backups and
  volumes (roadmap phase 5).

**Status, 2026-12-20.** Slice 3b is done: scoped tokens and audit log (contract 3), Postgres over
TLS with verified certificates, build-time variables and secrets (contract 4). Everything else in
the checklist is open; the speed and security lines are gates, not nice-to-haves.

## 2. Moving Coolify history and logs

Goal: when a project moves, its history comes with it, and nothing is lost when Coolify is
retired. Scope is design only until a backup copy has been measured.

### What exists (to verify, not assume)

From Coolify's public source, to be confirmed against a restored copy:

| Data | Believed to live in | Notes |
|---|---|---|
| Deploy history per application | the `application_deployment_queues` table (status, commit, trigger, timestamps, and the deploy log text in a column) | The big one: each build log can be hundreds of KB |
| Application runtime logs | Docker's own log files on the server (`json-file` driver), not in Coolify's database | Rotated; whatever is older is already gone |
| Scheduled task and backup execution history | separate tables | Out of scope until backups exist in the engine |
| Settings, environment variables | application tables (variables encrypted with Coolify's app key) | Variables move through the engine API, decrypted once on the operator's machine |

### Step 1: inventory (read-only, on a copy)

Restore the latest database backup to a throwaway Postgres on the operator's machine. Count rows
and bytes per table, bytes of the log columns, oldest and newest record, and how many applications
have history. Record the numbers here. No connection to the production database is made.

### Step 2: decide by size

- Deploy history is cheap to keep **as structure** (one row per deploy: status, commit, times,
  trigger) and expensive **as logs**. Plan: import structure for everything; import each log capped
  at the engine's 2 MiB per release, newest releases first; anything beyond the cap, and all
  history of projects that will not move, is archived as compressed files (one per application) on
  object storage under the operator's account, not imported.
- Runtime logs: archive the server's Docker log files for the applications that move, compressed,
  at the moment of the move; the engine's own log archive (phase 5) takes over afterwards.

### Step 3: import tool

An `engine-import` binary that reads an **export file** (a SQL dump or CSV of the chosen tables),
never a live Coolify connection, and writes through the engine's store functions:

- Releases get status mapped (`finished` to `superseded` or `live`, `failed`, `cancelled`), a new
  additive column `releases.origin` (`imported:coolify`) and the original timestamps. They carry no
  image (the image is gone), so they are history only: not eligible for rollback, shown as such.
- Idempotent (keyed by the Coolify deployment id kept in `releases.external_id`), resumable, dry
  run by default.
- Secret scrub before writing: logs often contain tokens and customer data. A pass with the same
  rules gitleaks uses, replacing matches with a marker; the scrub count is reported.
- Per project, at the moment that project moves; there is no big-bang import.

### Retention

Decision, 2026-12-20: imported logs follow the engine's normal log retention in two stages.

- **Hot, 30 days.** After import a project's logs sit in the engine's own storage, queryable through
  the same API as engine logs, for 30 days (the same period as normal backup retention).
- **Cold, forever.** After 30 days the logs leave the hot store and are kept permanently as
  compressed archive files (zstd, one file per application and month, with a small index), stored
  in the off-site backup target. They are not queryable in place; an operator retrieves one on
  demand and the engine can load it back into the hot store for a while.
- Access to the archive is limited to the operator. Customer-visible history never includes another
  customer's data (import is per application, owner kept).
- Size: the hot part is bounded by 30 days of imported logs; the cold part grows without bound by
  design, so it lives on cheap off-site storage, not on the server. The per-release log cap and the
  container log cap already limit what is imported ([roadmap.md](roadmap.md)).

Open for `engine-import` (3i), not decided yet: the exact archive layout and the retrieval command.

## 3. Order of work

| Slice | Content |
|---|---|
| 3b | Scoped tokens and audit log; Postgres TLS; build-time variables and secrets. **Done** |
| 3c | Isolation and resource hardening: an isolated shared network, container hardening, log, image and build-cache caps and GC, a scrubbed environment for build tools. **Done**; the idle-app option is still only a design |
| 3d | On-demand TLS permission endpoint, reload benchmark, engine backups and restore rehearsal, health summary. **Done** ([operations.md](operations.md) sections 5 to 7) |
| 3e | Benchmark harness (idle memory in CI with `bench/baseline.json`, `bench/run.sh` and the four sample projects, [bench.md](bench.md)) and the first pass of the security review ([security-review.md](security-review.md)); `cargo audit` in CI. **Engine side done**; the comparison with Coolify runs on the production server in its own cgroup slice, off-peak, on copies of sample projects, and waits for an explicit go; the security findings (three confirmed high or medium) become a fix slice |
| 3f | `api` integration with the `runtime` flag (coordinated release with the panel) |
| 3g | Internal pilot, two weeks, the failure drills listed above |
| 3h | Inventory of Coolify data on a restored backup, numbers recorded in section 2 |
| 3i | `engine-import` and the first imported project |

Slices 3c and 3d are done; 3e is engine-only and next. 3f needs a decision in `api`; 3h needs a backup copy
from the operator; the comparison in 3e needs a scratch machine with Coolify installed, never the
production server.
