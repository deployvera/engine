# Schema contract

The engine's components and its clients talk through one Postgres schema, `engine`. It is a
contract, not an implementation detail: anything that writes the *desired* tables can drive the
engine, and nothing in the engine depends on a specific control panel.

The SQL lives in `crates/contract/schema/` as numbered files. `engine-migrate` applies them and
records the version in `engine.schema_version`. Components refuse to start against a schema older
than the version they were built for; newer schemas are fine because changes within a contract
version are additive (new tables, new nullable or defaulted columns).

## Tables and who writes them

| Table | Meaning | Written by | Read by |
|---|---|---|---|
| `engine.nodes` | Desired: the servers, their private address, `draining` flag; roles, capacity and `last_seen_at` (contract 14). The `local` row is the one node of a single-server install | client / operator | scheduler |
| `engine.workloads` | Desired: image, replicas, port, hosts, spec, `generation` | client | scheduler |
| `engine.instances` | Observed: the engine's containers on the node (state, health; `updated_at` is when either last changed; `exit_code` stays empty). Rewritten once a minute | controller | API, scheduler |
| `engine.workload_events` | Crashes and out-of-memory kills from Docker's event stream, one row per burst with a `count`; 30 days, 200 rows per workload (contract 31) | controller | API |
| `engine.usage_samples` | CPU and memory in 5-minute buckets per workload, and for the server (`subject` empty); 7 days (contract 31) | controller | API |
| `engine.routes` | Routing: host to ready upstreams (`address:port`); `workload_id` is set on routes the controller wrote | controller, or a client for static setups | edge |
| `engine.releases` | One row per deploy attempt: status, image, log, error (contract 2); `kind`, `external`, `build_stats` for shadow builds (contract 6); claim, image and idempotency columns (contract 14) | client (queues), controller (progress) | client |
| `engine.projects`, `engine.workload_projects` | The operator's projects and which workload is in which environment (contract 35) | API | API |
| `engine.api_tokens` | Management API tokens: SHA-256 of the token, scopes, usage, revocation (contract 3) | API | API |
| `engine.audit_log` | One row per state-changing or refused API call; no request bodies (contract 3) | API | API |
| `engine.workload_env` | Environment variables of a workload; `scope` says runtime, build or both (contract 2, scope in 4) | client | controller |
| `engine.host_topology` | One row: the controller's sanitized snapshot of every container on the host (jsonb), `collected_at`, and `wanted_until` (set by the API while an admin Host page is open; the controller collects only then) (contract 9) | controller (snapshot), API (`wanted_until`) | API |
| `engine.container_actions` | The operator's start/stop/restart requests: container, action, token name, `status` (`pending`, `running`, `done`, `failed`, `refused`), detail; never deleted (contract 9) | API (inserts), controller (executes) | API |
| `engine.release_credentials` | A repository read token for one shadow release, encrypted like `workload_env`, at most an hour, deleted when the release ends (contract 11) | API | controller |
| `engine.coolify_import` | Which Coolify resource the operator copied into which workload: `coolify_uuid`, `kind`, `workload_id` (deleted with the workload), `spec_hash` of the mapped fields, variable *names* only, `imported_at`, `imported_by` (contract 12) | API (admin UI import) | API |
| `engine.coolify_inventory` | One row: the last successful Coolify answer, allow-listed fields only (jsonb), and `taken_at` (contract 15) | API | API |
| `engine.admin_copy` | The admin UI's copy of Coolify's resources, deployment history (with scrubbed build logs), backup runs, and the last traffic reports; allow-listed fields only, rows are never deleted (contract 20) | API | API |
| `engine.traffic` | One row per workload and hour: request counts by status class, bytes, a latency histogram and at most 50 failing paths without queries (jsonb); no visitor address; rows older than 8 days are deleted; deleted with the workload (contract 30) | edge | API |
| `engine.node_requests` | Unlogged: a question of the API that only the controller can answer (parts, one part's action, volumes, a registry login) and its answer; a row lives for seconds (contract 32) | API (asks), controller (answers) | controller, API |
| `engine.registry_credentials` | Logins of private registries, one per host: user name, encrypted password (NULL after a delete: the host is remembered), `for_customers` (contract 32) | API | controller |
| `engine.backup_target` | The one bucket for copies of backups: address, access key id, sealed secret key, `keep_days` (contract 37) | API | controller, API |
| `engine.backup_copies` | One row per backup that has or had a copy: `status`, tries, `place` and `object` of the finished copy, `upload_place`, `upload_object` and `upload_id` of one under way, a requested fetch (contract 37) | controller; API (requests) | API |
| `engine.compose_purge` | A request to delete the named volumes of a deleted Compose workload's project (`workload_id`, `requested_at`); without a row the volumes are kept (contract 13) | API | controller |
| `engine.trash` | Workloads deleted in the admin UI that can still be brought back: name, kind, when, by whom, `expires_at` (7 days), `reused`, and `snapshot` with the deleted rows as they were stored (contract 34) | API; the controller removes expired rows | API |
| `engine.heartbeats` | One row per long-running component (`controller`, `edge`): when it last finished a pass and a few facts (contract 5) | controller, edge | API (`/v1/status`) |

Contract 7 (scale to zero, off unless the components run with `ENGINE_SLEEP=true`, see
[scale-to-zero.md](scale-to-zero.md)) adds three columns to `engine.workloads`: `sleep_after_secs`
(client; NULL means never sleeps), `asleep` (controller: the container is stopped but kept and the
edge routes the hosts to the waker) and `last_active_at` (edge and waker: last request seen).

Contract 8 adds one partial index, `releases_open_idx` on `engine.releases (status)` for the four
states a release is in flight (`queued`, `building`, `built`, `deploying`); no column changes.

Contract 9 (host topology and container actions, see [admin-ui.md](admin-ui.md)) adds the two tables
`engine.host_topology` and `engine.container_actions` and the channel `engine_host` (an action was
queued, or an admin page started looking). It is purely additive: binaries built for contract 8
keep working against a version 9 database (`check` accepts newer schemas) and ignore the tables.
Migrate before starting the new API and controller.

Contract 10 loosens two CHECK constraints of `engine.container_actions` (`container_id` may be
`host`; `action` may also be `prune-builder` or `prune-images`) and adds a `facts` object to the
`host_topology` snapshot JSON. Binaries of version 9 never write such rows.

Contract 11 (shadow builds on private repositories, see [migration.md](migration.md) section 4)
adds the table `engine.release_credentials` (`release_id`, `git_token`, `expires_at`; written by the
API with the request, read and deleted by the controller; one hour at most) and the release status
`skipped_busy` for shadow releases (never started because a customer build was queued or building,
or the host load was above `ENGINE_SHADOW_MAX_LOAD`). Binaries of version 10 keep working against
a version 11 database. Rollback notes are in the header of `0011_shadow_compare.sql`.

Contract 12 (manual import from Coolify, see [admin-ui.md](admin-ui.md)) adds the table
`engine.coolify_import`: `coolify_uuid` (primary key), `kind`, `workload_id` (unique, foreign key to
`engine.workloads` with `ON DELETE CASCADE`), `spec_hash` (SHA-256 of the mapped git URL, ref,
strategy and port; a different hash later means Coolify changed), `env_names` (variable names, never
values), `imported_at`, `imported_by`. Purely additive: binaries of version 11 keep working against
a version 12 database and ignore it. Migrate before starting the new API. Rollback notes are in the
header of `0012_coolify_import.sql`.

Contract 13 (Docker Compose workloads, see [management-api.md](management-api.md)) adds the column
`engine.releases.compose` (jsonb, nullable: the sanitized Compose file the controller runs with its
images pinned, its hash, and the checkout its bind mounts point into; it holds the values of the
workload's variables at build time, so it is as sensitive as `workload_env` and the API never returns
it) and the table `engine.compose_purge`. Purely additive: binaries of version 12 keep working
against a version 13 database and ignore both. Migrate before starting the new controller and API.
Rollback notes are in the header of `0013_compose.sql`.

Contract 14 (the node record and the release ledger of the decision record `multi-node.md`, sections 3
and 4) is additive and changes no behaviour by itself. `engine.nodes` gets `roles` (`control`, `run`,
`build`, `edge`; default all four), `memory_mb`, `cpus`, `disk_total_bytes`, `disk_free_bytes` and
`last_seen_at`, and a row `local` (address `127.0.0.1`): `workloads.node_id IS NULL` still means
that node. `engine.releases` gets `claimed_by`, `claimed_at` and `attempts` (the controller writes
them when it takes a queued release; `lease_expires_at` is reserved, nothing renews or reaps leases
yet), `image_digest`, `image_bytes` and `built_node_id` (written after a successful build, and
`image_digest` also when a registry's image goes live;
`image_digest` is today the local Docker image id, `sha256:...`, and becomes the registry manifest
digest once images are pushed), `client_request_id` (the optional key of a deploy request;
a partial unique index on `(workload_id, client_request_id)` makes a repeated request return the
first release) and `image_purged_at` (set when the image was removed from the node). Binaries of
version 13 keep working against a version 14 database and ignore the columns. Migrate before
starting the new controller and API. Rollback notes are in the header of
`0014_nodes_and_release_ledger.sql`.

Contract 15 (the engine's copy of the Coolify inventory, see [admin-ui.md](admin-ui.md)) adds the
one-row table `engine.coolify_inventory` (`data`, `taken_at`). Binaries of version 14 keep working
and ignore it. Migrate before starting the new API. Rollback notes are in the header of
`0015_coolify_inventory.sql`.

Contract 16 adds `engine.workloads.uid` (uuid, set by the database, never changed): the identity of
a workload that a later one with the same id does not share; volumes carry it as the `engine.uid`
label. Binaries of version 15 keep working and ignore it. Migrate before starting the new
controller and API. Rollback notes are in the header of `0016_workload_uid.sql`.

Contract 17 makes `engine.routes.workload_id` a foreign key (`ON DELETE CASCADE`), so a route cannot
outlive its workload; hand-written routes keep `NULL`. Binaries of version 16 keep working. Rollback
notes are in the header of `0017_routes_of_workload.sql`.

**Contract 18** (scheduled tasks) is additive: `engine.scheduled_tasks` (name, cron expression in
UTC, command, timeout, enabled, `last_tick` = the last minute claimed; written by the API, and
`last_tick` by the controller) and `engine.task_runs` (one row per run with status, exit code and
the end of the output; inserted by the controller for ticks and by the API for "run now"). A
partial unique index allows one queued or running run per task. Both are deleted with their
workload. `spec.post_deploy` needs no column, but binaries before 18 cannot read a workload that
has it (`spec` refuses unknown fields), so set it only after every component is updated. Rollback
notes are in the header of `0018_scheduled_tasks.sql`.

`spec.install_command`, `spec.build_command` and `spec.start_command` need no column either, but
older binaries cannot read a workload that uses any of them (`spec` refuses unknown fields; unset
fields are not written). Set them only after every component is updated, and remove them before
going back to an older version. The same goes for `spec.cgroup_parent`; this removes it everywhere:
`UPDATE engine.workloads SET spec = spec - 'cgroup_parent' WHERE spec ? 'cgroup_parent'`. Backups keep
the spec of their database, so an older binary cannot restore a backup that was made with the field.

`spec.pre_deploy`, `spec.www_redirect`, `spec.dockerfile_target` and `spec.tags` are JSON fields too,
left out while unset, so no migration. A binary from before them refuses a workload that has one
set (unknown field): unset them before a rollback of the engine.

**Contract 20** (the admin UI's copy of Coolify, see [admin-ui.md](admin-ui.md)) is additive: the
table `engine.admin_copy`. Older binaries ignore it. Migrate before starting the new API. Rollback
notes are in the header of `0020_admin_copy.sql`. Version 19 is unused.

**Contract 21** (database backups) is additive: `engine.backup_schedules` (one per database, deleted
with it), `engine.database_backups` (one row per backup with the workload's id, `uid` and spec, size,
sha256 and error) and `engine.database_restores`. The last two have no foreign key to the workload:
they outlive it. A partial unique index allows one queued or running backup per database. `migrate`
applies every version that is not recorded; `/v1/status` compares the highest version only.

Volume backups use the same three tables without a migration: a row whose `spec` has no `database`
is one. Binaries from before cannot read such rows; see
[volume backups](databases.md#volume-backups) before going back.

One writer per table keeps reasoning simple. `instances` has no foreign key to `nodes` on
purpose: an agent may report before its node is registered.

Contract 29 adds `engine.database_jobs` (the API queues `stats` and `rotate`, the controller
answers; `secret` holds the new password encrypted and is emptied when the job succeeds, and by
a later successful rotation), `engine.vpn_releases` (what each release publishes on the VPN address), the
backup triggers `upload` and `safety`, `database_restores.in_place` and `.safety_backup`, and a unique
index on `spec ->> 'vpn_port'`.
Migrate before starting the new controller and API. Rollback is in the header of
`0029_database_tools.sql`.

## Notifications

Every change of `engine.routes` runs `NOTIFY engine_routes` (statement-level trigger). The edge
`LISTEN`s, then reads the table, so a change can never fall between the two. Consumers coalesce
bursts into one reload.

`engine_work` wakes the controller: any change of `engine.workloads`, every new
`engine.releases` row, a saved or enabled task and every "run now". Releases do not fire on update, so the controller's own progress
bookkeeping never wakes it. `NOTIFY` is lossy by nature, so the controller also resyncs on a timer.

## Operator notifications and shared variables (contract 24)

| Table | Written by | What |
|---|---|---|
| `notify_channels` | API | Discord, Slack, Telegram or generic webhook, its events; `target` and `extra` sealed |
| `notifications` | API, controller (`unhealthy` only) | queue: `queued`, `sent`, `failed`, `suppressed`; kept 7 days, at most 5000 rows |
| `env_sets`, `env_set_vars` | API | shared variable sets; values sealed |
| `workload_env_sets` | API | which workload uses which set (deleting a set in use is refused) |

`env_pairs` and `build_pairs` merge a workload's own variables with those of its sets: an own name
wins, then the set that comes first by name.

## Files of stored Compose texts (contract 25)

`service_files` (`workload_id`, `service`, `path`, `content`, `bytes`) is written by the API and read
by the controller when it builds a release: files the operator mounts read-only into the services of
a workload with `spec.compose.text`. `content` is sealed like `workload_env.value`; `bytes` is the
size of the clear text. The rows go with the workload. `releases.compose` has one more field for
these workloads, `text`: what the release was built from. The table is additive, but a binary of
version 24 cannot read a workload whose spec has `compose.text`, so create the first one after the
controller and the API are both updated. Rollback notes are in the header of `0025_service_files.sql`.

## Repository access and deploy on push (contract 28)

| Table | Written by | What |
|---|---|---|
| `git_access` | API | per workload and kind (`ssh`, `token`): the sealed private key or token, the public key, the `host:port` it is for, the confirmed host key |
| `push_deploy` | API | the sealed hook secret, on or off, watch paths, `paused_at` (set by a rollback) and `last_refused_at` |
| `push_deliveries` | API | accepted deliveries: id, body hash, branch, commit, result, release; the newest 200 per workload. Both the id and the hash are unique per workload |

The rows go with the workload. The controller reads `git_access` when a build has no one-off token.
Unlike the older sealed places, nothing is written here without `ENGINE_SECRET_KEY_FILE`. The tables are
additive: an older binary ignores them, so private repositories fail to clone and pushes do nothing.
Rollback notes are in the header of `0028_git_access.sql`.

## Deploying (contract 2)

A workload has a `source` (a git repository, or an image) and a `spec` (health check, limits,
drain time, build strategy). A client queues work by inserting a release:

- `status = 'queued'`: build the source (Dockerfile in the repository, otherwise Railpack), then deploy.
- `status = 'built'` with an `image`: deploy that image (image sources, restarts, rollbacks).

The controller builds, starts a new container next to the live one, waits until it passes the
health check, moves the route, then retires the old container after `drain_seconds`. If the new
container never becomes healthy the release is `failed` and the old one keeps serving.
`workloads.generation` counts changes of the desired state; `observed_generation` is the generation
whose replicas and routes the controller has applied. Container-level changes (environment, port,
limits) take effect at the next deploy or restart.

## Shadow builds (contract 6)

`releases.kind` is `normal` (the default; every row that exists before contract 6) or `shadow`.
A shadow release is queued like a build, goes through the same queue, concurrency limit and build
variables (scope `build` or `both` only), and is never deployed: the controller measures the build,
removes the image and sets the terminal status **`shadowed`** (`failed` and `cancelled` as for any
release). The `releases.status` check allows `shadowed`, and a second check
(`releases_shadow_never_runs`) refuses a shadow row in `built`, `deploying`, `live` or `superseded`.

| Column | Meaning |
|---|---|
| `kind` | `normal` or `shadow` |
| `external` | JSON, written when queued: what the platform saw the other builder do, `{"status": "finished" \| "failed" \| "cancelled", "seconds": number}` |
| `build_stats` | JSON, written by the controller when the build is done: `{"seconds": number, "image_bytes": number or null, "strategy": "dockerfile" \| "railpack"}`; `seconds` covers fetching the source and building |

Everything that picks releases to run, keep or show filters on `kind = 'normal'`: the latest release
the planner looks at, rollback targets, the newest-N windows of image and log retention and the
deploy history. Queued shadow releases are never replaced by newer ones (each is a data point), and
a normal release of the same workload is built before a queued shadow one.

## Stateless git apps (no schema change)

Everything below is stored in the existing `workloads.source` and `workloads.spec` JSON, and read
back by older binaries as unknown-field errors only if they parse a workload written with them
(deploy the engine before writing these fields):

- `source` (git): `base_directory`, `dockerfile`.
- `spec`: `health.retries`, `health.start_period_secs`, `build {memory_mb, cpus}`,
  `edge {noindex, basic_auth {username, password_hash}}`; `strategy` `nixpacks` is stored as
  `railpack`.
- A release queued with a repository token (`POST .../deploy`) uses `engine.release_credentials`
  like a shadow build, and the controller deletes the row as soon as the clone is done. A release
  can end as `cancelled` through `POST .../cancel` (the status already existed); the controller
  watches it and stops the build.
- The edge joins `engine.routes` with `engine.workloads` on `workload_id` and reads
  `spec -> 'edge'` and `spec ->> 'client_ip_mode'`; hand-written routes have neither (header mode).
  For a `transparent` workload the controller writes the container's `ip:port` on the `engine`
  network as the route's upstream (header mode: `127.0.0.1:<published port>`); no schema change.

## Isolation and retention (controller behaviour, no schema change)

Every container the controller starts gets the same hardening: all capabilities dropped except
`CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETUID`, `SETGID`, `KILL` and `NET_BIND_SERVICE`;
`no-new-privileges`; Docker's default seccomp profile; not privileged; a process limit (512) and a
memory limit (512 MiB unless `spec.limits.memory_mb` says otherwise; no swap); logs kept by Docker's
`local` driver at three files of 10 MB at most; and the shared `engine` bridge network, on which
containers cannot talk to each other (the edge reaches them through a port published on loopback).
Docker's init is process 1, so orphaned processes are reaped. `spec.cgroup_parent` puts the containers
of one customer service under a shared limit as well ([management-api.md](management-api.md)).
Two optional `spec` fields tighten it further: `read_only` (read-only root file system with a 64 MB
in-memory `/tmp`) and `user` (numeric `uid` or `uid:gid`; unset keeps the image's user).

Cleanup, run after deploys and builds and at most hourly: images of releases older than the newest
three per workload (and not live) are removed together with unused layers, the Docker build cache is
kept under 5 GB, a release's log is emptied once 50 newer releases exist (the release row stays),
audit entries older than a year are deleted. Defaults and the variables that change them:
[examples/engine.env.example](../examples/engine.env.example).

## Writing a client

Insert or update the desired tables in your own transaction; bump `workloads.generation` when
you change a workload's spec. For a static setup, write `engine.routes` directly:
[examples/routes.example.sql](../examples/routes.example.sql).

Contract 30 adds `engine.traffic` and a trigger on `engine.workloads` that fires `engine_routes`
when `spec -> 'edge'` changes. Migrate first. A binary from before this contract cannot read a
`spec.edge` that holds `maintenance`, `redirects` or `headers` (unknown fields are refused), and an
older edge then does not serve those hosts at all: remove the rules before going back.

Contract 32 adds the two tables above and `engine.scheduled_tasks.service` (the Compose service a task
runs in). A task with an empty `cron` is a saved command. `engine_requests` is the channel of
`node_requests`. Older binaries ignore all of it. Migrate first, then start the controller before the
API: until then the new pages say that the controller did not answer. Rollback is in the header of
the migration.

## Compatibility rules

- A change is a new numbered SQL file; released files are never edited.
- Within version 1, changes are additive. Removing or repurposing a column needs a new major
  version of the contract and a migration period where both are supported.
- `spec` carries references to secrets, never values. The values are in `workload_env.value`,
  `service_files.content`, `releases.compose` (its `file`), `release_credentials.git_token`, and
  `git_access.secret`, `push_deploy.secret`, `registry_credentials.password` and
  `backup_target.secret_key` (the last four are
  never stored in clear text). With `ENGINE_SECRET_KEY_FILE`
  set they are stored as `engine-sealed:v1:<key id>:<base64>`, without it in clear text. The columns
  and the schema version are the same in both cases. Read and write them through `contract::store`;
  a binary older than this format hands the encrypted text on as if it were the value, so run
  `engine-migrate decrypt-secrets` before going back to one.

## Known limits

Postgres connections use TLS with a verified certificate (rustls). `sslmode=disable` means
plaintext; anything else means TLS against the system roots, or against `ENGINE_DATABASE_CA_FILE`
when the server uses a private CA. A database on another host must say `sslmode=require` in the URL,
or the components refuse to start, unless `ENGINE_DATABASE_ALLOW_PLAINTEXT=true` says the network is
private. Loopback and Unix sockets may stay plaintext. The check includes the host name, so the
certificate must name the host you connect to. The same settings apply to the agent, controller,
edge, API and `engine-migrate`.

## Version 27: release snapshot and build without cache

`engine.releases` gains `no_cache boolean NOT NULL DEFAULT false` (set by the deploy request, read
by the controller at build time) and `snapshot jsonb` (written by the controller when it starts on
a release). `snapshot` maps a name to a digest, never to a value: `r:<spec field>`, `r:env:<KEY>`,
`r:file:<service>:<path>` for what a restart applies, `b:...` for what only a build applies. A
digest is HMAC-SHA256 with the secret key (`k:`), or without a key SHA-256 salted with the
workload's uid (`s:`), cut to 16 bytes. A restart, rollback or recovery keeps the `b:` entries of
the release that built the image (a Compose release keeps all of them). Settings the edge applies
at once (hosts, `edge`, `www_redirect`, `tags`, `client_ip_mode`) are left out. Releases made
before this version have no snapshot and are not compared. Migrate before starting the new
controller and API; older binaries ignore both columns.

## Version 31: container events and usage history

Two new tables, `engine.workload_events` and `engine.usage_samples` (see the table list), and the
controller starts to fill `engine.instances`. A repeat of the same kind within 10 minutes of the
last one raises `count` instead of adding a row. Numbers 28 to 30 belong to branches that land
separately: `migrate` applies every version that is not recorded, in any order, so merging needs
only the union of the `MIGRATIONS` entries (sorted) and `SCHEMA_VERSION` = the highest of them.
The new controller also heartbeats as `sampler`. Older binaries ignore both tables.

## Version 36: previews of pull requests

`engine.push_deploy.previews` is the switch. `engine.preview_env(workload_id, key, value, scope)` holds the
preview variables, always sealed. `engine.previews` has one row per pull request of a workload: `number`,
`title`, `state` (`open`, `refused`, `closed`, `removed`, `expired`, `off`), `reason`, `commit_id`, `event_at`
(the forge's clock, epoch seconds), `pushed_at` and `preview_id`, the workload made for it. A row outlives its
preview by 90 days, so that a late event is known as one. A trigger deletes the workload with the row;
deleting the parent cascades to both. The controller ends previews without a push for 7 days. An older binary
lists previews as ordinary workloads and keeps serving them. In the trash (version 34) a deleted workload keeps
its switch and its preview variables; its previews are gone and come back with the next push. 37 belongs
to another branch.

## Version 33: locks, mutes, e-mail channels, token expiry

`engine.env_locks(workload_id, key)`: variables whose value the admin UI never shows; rows are only
added. `engine.notify_mutes(workload_id)`: nothing is queued for these. `engine.api_tokens.expires_at`
(null: never). `notify_channels.kind` also takes `email`. A notification whose `event` starts with
`recovered:` is the "düzeldi" message of the row named in its `ref`. 32 belongs to another branch.
Older binaries ignore the new tables and column, so they accept expired tokens: revoke before a
rollback.

## Version 34: the trash

`engine.trash` holds what a delete in the admin UI removed. The delete and the copy are one
transaction, and so are the restore and the removal of the entry. `snapshot` has the workload's row,
the `uid` of each linked database, the last live commit, and the rows of `workload_env`, `env_locks`,
`workload_env_sets`, `service_files`, `git_access`, `push_deploy`, `scheduled_tasks`,
`backup_schedules`, `notify_mutes` and `workload_projects` (while its project exists). Values are copied as stored: sealed ones stay sealed, and
`encrypt-secrets` and `decrypt-secrets` convert them there too. They open only under the same
workload id, which is why a restore keeps the id. It also keeps the `uid`, so the volumes and
backups belong to the workload again.

Not copied: releases and logs, routes, task runs, traffic, crash events, push deliveries, one-off
clone tokens and node requests. Backups, restores, database jobs and usage samples do not reference
the workload's row and stay where they are. `contract/tests/trash.rs` fails when a new table
references `engine.workloads` and is on neither list.

`reused` is set when a later workload with the same id is deleted. The volumes of a Compose project
carry the id but no `uid`, so such an entry is not brought back. Image cleanup keeps the last image
of every entry. The controller removes expired entries in its hourly cleanup and never a volume.
Migrate before starting the new API and controller. With an older controller nothing breaks, but
entries stay after their seven days (they are no longer shown) and the image may be gone.

## Version 35: projects and environments

`engine.projects(id, name)` and `engine.workload_projects(workload_id, project_id, environment)`:
the operator's grouping in the admin UI, written and read by the API only. A project with a
workload in it cannot be deleted; a deleted workload takes its row with it. They are tables and not
`spec` fields so that an older binary still reads every workload. Older binaries ignore them.

## Version 37: copies of backups in a bucket

Two new tables, `engine.backup_target` and `engine.backup_copies` (see the table list), and the
channel `engine_offsite`. Channels that listen to `backup` also get the new event `backup_copy`. A copy
row goes with its backup row, so the controller keeps backup rows that have a copy. Older binaries
ignore the tables, but their cleanup of old backup rows does not spare those rows: the objects stay in
the bucket and are no longer listed. Rollback notes are in the header of `0037_offsite_backups.sql`.
36 belongs to another branch.
