# Moving to the engine, step by step

Plan, 2026-12-19, direction updated 2026-12-20. Nothing here touches the production server until
the explicit go named in each stage: every step below is either engine code, a design, or a
read-only look at a *restored backup copy*.

## Direction, 2026-12-20 (replaces "new projects start on the engine first")

1. Finish the engine and measure it (3e), then build the pieces the move needs: the `api` flag (3f),
   shadow builds (3g), the VPN-only admin UI (3h), scale to zero for free apps (3i).
2. **Shadow builds:** every new build Coolify does is also built by the engine, build only, no
   traffic, no customer impact. The results are compared (section 4).
3. **Only if the trials and the tests show no problems**, move *all* data from Coolify (projects,
   applications, variables and secrets, domains, deployment history, logs, databases and their
   backups), then stop Coolify (section 5). This is the part that must not be forgotten: the plan
   has a dry run, verification counts and a rollback path before any cutover.
4. Goal: **one source of truth.** Today the platform database and Coolify's own database describe
   the same applications and drift apart. After the move the engine's schema is authoritative for
   workloads, domains, variables and releases; the platform keeps customers, plans and billing and
   stores only the engine workload id.

Each of these stages needs an **explicit go** from the operator before it touches the production
server or customer data: starting shadow builds (they read customer repositories and build
variables), each cutover, the database moves, and stopping Coolify. The comparison with Coolify
([bench.md](bench.md)) runs on the production server inside its own cgroup slice on copies of
sample projects, with the same caveat.

The "internal pilot, two weeks" of the earlier plan is replaced by the shadow phase; a new-projects
pilot is not planned. The checklist in section 1 is still the gate for the first cutover.

## 1. Gate: what must be true before the first cutover

### Mechanism

The panel's API (the `deployvera/api` repository, called `api` below; not this repository's `api` crate, which is the engine's management API) owns the choice, not the engine. A project gets a `runtime` value,
`coolify` (default) or `engine`. New projects are created with the value the operator has set as
default; the operator can also set it per account or per project, which is how a cutover of one project runs.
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
| Proof | The shadow phase meets its exit criteria (section 4), and a bad release, a rollback, a host reboot and a Docker restart have been rehearsed on an internal project | 3g, 3k |

### Where it runs

Decision, 2026-12-20: **on the same server for now**, next to the existing platform; a separate
server, for builds or for the engine as a whole, may come later. Because the engine then shares
CPU, memory, disk and the Docker daemon with live customers, it runs under cgroup limits at low
priority, builds run in their own resource-limited BuildKit, and the shadow phase and the first cutovers
must show that neighbouring applications do not notice it ([operations.md](operations.md)). The builder sits behind
one call so a separate build host changes no API ([operations.md](operations.md), section 3).
Until a project has been cut over, the engine serves no customer traffic.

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

For the operator's own pages this is done: the admin UI copies deployment history and scrubbed logs
through Coolify's API into `engine.admin_copy` ([admin-ui.md](admin-ui.md), "The copy"). That copy
belongs to no engine workload and customers cannot see it; the plan below is for their history.

A first, manual part exists already: the admin UI's **Import from Coolify** page
([admin-ui.md](admin-ui.md)) copies application definitions (not history, logs, variables' values
or domains) into inert workloads (0 replicas, no hosts) so the operator can cut over project by
project. The `engine-import` tool below remains the plan for release history and logs.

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

Open for `engine-import` (3j), not decided yet: the exact archive layout and the retrieval command.

## 4. Shadow builds (3g)

Goal: learn, with real projects and without any customer impact, whether the engine builds what
Coolify builds, as fast, before anything moves.

- **Hook.** When `api` triggers or receives a Coolify deploy, it also sends the engine a shadow build
  of the same commit. The engine keeps a shadow workload per project (no hosts, no replicas); a
  shadow release has kind `shadow` (schema v6, with the sleep columns of
  [scale-to-zero.md](scale-to-zero.md)).
- **Build only.** The engine builds the image and stops there: no container is ever started and no
  runtime environment is copied, because a started copy of a bot or worker with real credentials
  can steal the live one's connection or send mail. Only variables of scope `build` or `both` are
  passed. (A start-up comparison happens at the canary cutover, where the real thing runs anyway.)
- **Cost kept low.** The limited builder (low CPU weight), concurrency one, a shadow build is skipped
  when more than a few are queued, a shadow build never delays a customer build (below), the image
  is removed after the report, the copied variables are deleted after seven days, and a setting in
  `api` turns the hook off at once.
- **Report per build:** engine result and time, image size, the strategy it chose, and for Coolify the
  result and time that `api` passes along. A disagreement is a finding to explain, never an average.
- **Exit criteria** (a judgement, fixed before the data arrives): at least 14 days and at least 100
  builds, every project built at least three times; build-success parity of at least 99% with every
  disagreement explained; median build time not slower than Coolify's; the measured overhead
  inside the resource budget.
- Read access to private repositories (decided for 3f): a read token per release, https only, minted
  by the platform for the one repository and passed with the shadow-build request; the engine keeps
  it for an hour at most and never writes it to a release, log or error. No deploy key or ssh
  identity lives on the engine host ([security-review.md](security-review.md), finding 12).

**Implemented in the engine (schema v6):**

- `POST /v1/workloads/{id}/shadow-builds` (deploy scope) queues a shadow release of a git workload,
  with the platform's own result (`external`) if known; 429 with `Retry-After` above
  `ENGINE_SHADOW_MAX_QUEUED` (default 3) queued or building shadow builds engine-wide (exact:
  the count and the insert run under a transaction-scoped advisory lock).
- The controller builds it through the normal queue and limiter with build variables only, records
  `build_stats` (seconds, image bytes, strategy), removes the image and ends it `shadowed`. Nothing is
  started, no runtime variable is read, no route or replica count changes; shadow releases are
  invisible to deploy, restart, rollback, retention and the deploy history.
- `GET /v1/shadow/report?since=` (read scope): totals, parity of the engine's result with the
  platform's, median seconds on both sides and the list of disagreements (error cut to 300 characters;
  no variables, no logs).
- Customer builds come first, and shadow builds run one at a time. A shadow build that would start
  while a normal release is queued or building, or while the host's one-minute load is above
  `ENGINE_SHADOW_MAX_LOAD` (default 70% of the CPUs), is not started: it ends as `skipped_busy` with
  the reason in `build_stats`, and the platform may queue it again. Nothing waits for the host to
  quiet down. While a shadow build runs, the controller looks every 5 seconds (a poll that exists only
  while one runs), and when a normal release is queued it stops the shadow build (it kills the build
  client; BuildKit is expected to cancel a build whose client went away, as it does after the build
  timeout, but a leftover step is not ruled out and ends with the build cache cleanup) and queues it
  again, so the customer build waits at most those 5 seconds; the stopped build is then skipped if the
  customer build is still there. Under steady customer traffic most shadow builds are skipped; that
  is the intended cost control, and the report counts them (`skipped_busy`) instead of mixing them
  into the parity numbers. A CPU weight was not used: builds share one permit (concurrency one), so a
  weight between a shadow and a customer build would never apply, and per-build CPU limits in
  `docker buildx build` (`--resource cpu-shares=...`) exist only in newer buildx with a BuildKit
  that supports per-step limits, cover only `RUN` steps and not fetching, planning or export.
- Private repositories (schema v11): `POST .../shadow-builds` takes `git_token`; see
  [management-api.md](management-api.md). A failed shadow build records an `error_class`.
- The admin **Workloads** page lists the last 20 finished shadow builds: engine result, seconds, image
  size, strategy, error class or skip reason, and Coolify's result and seconds from `external`, with
  a "Same" column that says whether both builders agreed; a failed build opens to its error and the
  last 1500 characters of its log.
- `GET /v1/status` counts normal releases only; `summary.releases.shadow_queued` shows the shadow queue.

**Not implemented yet:**

- The hook in `api` (the platform side): sending a shadow build for every Coolify build, passing
  Coolify's result and time, and the setting that turns it off.
- The shadow workload per project (its creation and the copy of build-scope variables) and the
  deletion of the copied variables after seven days.
- The exit-criteria evaluation (14 days, 100 builds, three per project): the report gives the raw
  numbers per window, not the verdict.

## 5. Moving everything (3j to 3m)

Principles: per project and reversible until Coolify is stopped; every stage waits for an explicit
go; **no secret leaves the server**; counts and hashes in all reports, never values.

### What moves

| Data | Source | Target | Verified by |
|---|---|---|---|
| Projects and applications | Coolify database | `workloads` (source, port, strategy, limits) | count per project and per source kind |
| Variables and secrets | Coolify database, encrypted with its application key | `workload_env` (scope `runtime`, `build` or `both`) | count, and a salted hash of every value compared on both sides; values never printed |
| Domains | Coolify database | workload hosts; certificates are issued again by the edge | set of hosts per workload equal |
| Deployment history | `application_deployment_queues` | `releases` with `origin = imported:coolify` | count per application, oldest and newest timestamps |
| Logs | deploy logs in the table, runtime logs in Docker's log files | capped per release; 30 days hot, then a zstd archive per application and month in the off-site target ([section 2](#2-moving-coolify-history-and-logs)) | byte count and sha256 per archive file; scrub count |
| Databases | Coolify-managed containers and volumes | engine workloads with volumes (needs roadmap phase 5) | per table row counts and a checksum, before and after |
| Database backups and their schedules | Coolify's backup tables and files | engine backup records and files | file count, bytes, sha256 |
| Persistent volumes, file storages | Coolify | engine volumes | file count and bytes |
| Scheduled tasks, webhooks, deploy keys | Coolify | engine equivalents | count |
| Users, plans, billing | platform database | stay where they are | not moved |

### Where it runs

Inventory and import run **on the server, over the operator's SSH session**, against a restored copy
of the Coolify database in a throwaway Postgres container on the local interface only (deleted after
the run), reading Coolify's application key in place. Nothing secret goes into a repository, CI,
the operator's laptop or a log. The engine target for a dry run is a scratch engine database, not the
live one.

### Stages

1. **3j inventory and dry run.** Restore the copy, count tables and bytes ([section 2](#2-moving-coolify-history-and-logs)),
   then `engine-import --dry-run` into the scratch database and produce the verification report: every
   count above, source against target. The real run does not start until the report shows no
   difference that is not explained.
2. **3k cutover, one project at a time.** Order: an internal non-critical project, then free apps
   (after scale to zero, [scale-to-zero.md](scale-to-zero.md)), then paid apps, **databases last**. Per
   project: import, lower the DNS TTL in advance, deploy on the engine, check it next to the running
   Coolify copy (health, logs, a request through the edge with a host header), switch the domain,
   watch, leave the Coolify copy stopped for 30 days.
   Volumes and databases are copied and compared by the scripts of [data-move.md](data-move.md).
3. **3l databases.** Dump with a write freeze in an announced off-peak window, restore on the engine,
   verify row counts and checksums, switch the applications. A **reverse-dump rehearsal** must have
   succeeded first, so a rollback after writes landed on the engine copy is possible. Zero downtime
   (logical replication) only for a database where the inventory shows a customer needs it.
4. **3m stop Coolify.** When every project has been on the engine for 30 days without a rollback, stop
   (not delete) Coolify and keep its database and volumes for another 30 days. The mirror columns
   that hold Coolify identifiers in the platform database stay until then, because rollback uses them.

### Rollback

- Before a project's domain switches: delete the engine workload; Coolify never stopped.
- After the switch: switch the domain back to the Coolify copy, which is still stopped but intact;
  start it, check it, then stop the engine workload. For a database, restore the reverse dump into
  the Coolify database first.
- After Coolify is stopped: start it from its kept database and volumes; projects that changed on the
  engine since (new releases, new variables) are re-created there from git and `api`'s variable
  values, as in the per-project rollback of section 1.

## 6. Order of work

| Slice | Content |
|---|---|
| 3b | Scoped tokens and audit log; Postgres TLS; build-time variables and secrets. **Done** |
| 3c | Isolation and resource hardening. **Done** |
| 3d | On-demand TLS permission endpoint, reload benchmark, backups and restore rehearsal, health summary. **Done** ([operations.md](operations.md) sections 5 to 7) |
| 3e | Measurement rig (idle memory in CI, `bench/run.sh`, sample projects) and the first pass of the security review. **Engine side done** ([bench.md](bench.md), [security-review.md](security-review.md)); the Coolify comparison waits for a go; the findings become a fix slice (the first three first) |
| 3e-fix | Fixes for the security findings, starting with host overlap and image-source references |
| 3f | `api` integration with the `runtime` flag, shadow hook (coordinated release with the panel) |
| 3g | Shadow builds (section 4) |
| 3h | Admin UI, reachable only over the VPN ([admin-ui.md](admin-ui.md)); parallel to 3g |
| 3i | Scale to zero for free apps ([scale-to-zero.md](scale-to-zero.md)); done before free apps move |
| 3j | Inventory on a restored copy, then the import dry run (section 5) |
| 3k | Cutover per project |
| 3l | Databases |
| 3m | Stop Coolify |

3f needs a decision in `api`; 3j needs the operator at the server; 3g, 3k, 3l and 3m each need an
explicit go.
