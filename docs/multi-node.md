<!-- SPDX-License-Identifier: AGPL-3.0-only -->
# Decision record: more nodes, a separate build server, and the disk

Status: decided 2026-12-22 on the operator's direction (grow sideways later, build on a separate
server later, keep the 200 GB disk, a second identical server is likely). **This record changes
no running system.** Section 9 lists what is built now; everything else is a decision to keep
the data model and the trust boundaries right, not code.

How this was checked: a read-only audit of the code at main `6bd1c79` (before Compose and the transparent client IP merged) (every "today" cell below
carries a file reference), the platform repo's `docs/ops/MULTI_SERVER.md` (Coolify era, 2026-12-16),
and the Google Drive and rclone documentation pages named in section 8. Disk figures are the
operator's measurement of 2026-12-22; "after" figures do not exist yet (section 7).

## 1. Principles

1. **One node is the special case, not the model.** Today's single server is a node with every
   role. No new code may assume "this host".
2. **Stateless moves, stateful stays.** Moving a stateless app is a redeploy elsewhere. A workload
   with data (volume, database) is pinned to its node and moves only by an explicit, announced
   operator action.
3. **Nodes dial in; nothing dials out to a node's database.** A node never gets a Postgres URL.
4. **No work depends on cold storage.** Deploys, health checks and the running app never wait for
   a registry mirror or Google Drive.

## 2. Requirements against today

| # | Requirement | Today (evidence) | Gap | When |
|---|---|---|---|---|
| 1 | Node is a record; every workload, instance, route, log source carries a node id | `engine.nodes(id, address, draining, labels)` and `workloads.node_id` exist (`0001`); `instances.node_id` is written by the agent. Nothing reads `nodes`; the API always writes `node_id = NULL` (`api/src/workloads.rs:287`); the controller lists the local Docker only. | No `local` row, no roles, no capacity or disk columns, `heartbeats` is keyed by component only, `routes` has no node | **Now** (rows and columns); code that reads them: later |
| 2 | No code path assumes localhost | `HOST_ADDRESS = "127.0.0.1"` (`controller/src/runtime.rs:28`), `connect_with_local_defaults` in controller, host facts and API, `docker buildx --load`, `df`/`systemctl` shell-outs, API reads logs from the local socket | Whole runtime is one host | **Later**; rule from now: new code takes the address from the node record |
| 3 | Build is a queue a build node pulls from; output is an image by digest in a registry | `releases` rows are the queue; claim is `UPDATE … WHERE status='queued'` with no owner or lease; image is a tag string `engine/<id>:<n>` in the local Docker (`work.rs:404`); no digest column, no registry | No digest, no `built_on`, no lease, no attempt count | Columns **now**; registry and remote builder **later** |
| 4 | Per-node identity, rotation, revocation, least privilege; a compromised build node reaches no customer data | All daemons share one `ENGINE_DATABASE_URL`; the builder lives inside the controller and reads build variables and git tokens in clear text; no per-component role | No job API, no node tokens, no roles | Decision **now**; roles and API **before the second node** |
| 5 | Placement: per-node accounting, drain, moving stateless apps | `admission.rs` sums memory and CPU per `node_id` pool, capacity from the API host's own environment, lock is a process-local mutex; `scheduler` is a pure function with tests; `draining` is never read | Not DB-backed, no disk accounting, no drain or move API | **Later** (the lock fix is in section 9 only if it grows) |
| 6 | Edge routes and certificates work when the app is on another node | `routes.upstreams` is a free `address:port` list (`edge/src/caddy.rs:41`), so the edge is already address-agnostic; only the controller writes `127.0.0.1`. Certificates live in Caddy's local store | Node publish address, firewall path, certificate sharing between two edges | Decision **now**; code **later** |
| 7 | Private networking between one customer's services across nodes | One shared `engine` bridge per host | None designed | Decision **now** (section 5) |
| 8 | Failure: node offline, split brain, duplicate job | One controller per database via a session advisory lock (`controller/src/lib.rs:44`); `fail_interrupted` fails every `building` row at start (`work.rs:102`); no idempotency key on deploy | Lease, attempts, reaper | Columns **now**; behaviour **later** |
| 9 | Disk is a budget | No free-space check anywhere; cache prune targets the main builder only (`builder/src/lib.rs:98`); images pruned to the newest 3 releases per workload (`ENGINE_KEEP_IMAGES`); `rollback_target` offers a release even when its image was pruned (`store.rs:409`) | Section 7 | **Now** (guard, cap, purge marker) |

## 3. Node record and roles

- `engine.nodes` stays the one table. Add `roles text[]` (`control`, `run`, `build`, `edge`; default
  all four), capacity (`memory_mb`, `cpus`, `disk_total_bytes`, `disk_free_bytes`) and `last_seen_at`.
  Insert a `local` row. **`node_id IS NULL` keeps meaning "the local node"**, so nothing written
  today has to be rewritten.
- Rule for new tables: a row that lives on a node carries `node_id` (default `local`).
- `heartbeats` becomes `(component, node_id)` and `routes` gains the node of its upstream when the
  first remote node exists, not before (both are cheap, additive changes then).

## 4. Build queue, registry and trust

- **Queue.** `releases` stays the queue. Added now: `claimed_by`, `claimed_at`, `lease_expires_at`,
  `attempts`, and `client_request_id` (unique per workload, makes a repeated deploy request
  idempotent). Today the controller records its claim; it does not yet renew or reap leases.
- **Output.** After a build the engine records `image_digest` (today the local image id, which is
  a sha256 of the image config; once images are pushed, the registry manifest digest),
  `image_bytes` and `built_node_id`. Rollback and every later copy of an image are keyed by the
  digest, never by the tag.
- **Registry.** Later: a small registry (the design docs name Zot) next to the control node,
  builds push to it with no `--load`, run nodes pull by digest. Its data directory is on the same
  disk, so the gain is compression and shared layers, not free space. Not measured yet.
- **Build node trust boundary (decision).** A build node never receives a database URL. It talks
  to the engine API with its own credential, scope `build`, and may only: claim a job, read the
  inputs of **the job it holds** (source reference, build configuration, that release's git
  credential and build variables), append log, report the result, and push to the registry with a
  push-only credential. It cannot read other workloads' variables, runtime variables, running
  nodes, or the control database. A compromised build node can therefore at worst waste builds and
  push a wrong image under a digest nobody has asked a run node to pull. Single-node mode runs the
  same code path in-process.
- **Node identity.** The node opens the connection (outbound only). One credential per node,
  random, stored hashed, with created, last-seen and revoked timestamps and a documented rotation
  (new credential accepted alongside the old for a window, then the old revoked). A revoked node
  gets 401 at its next call and its jobs expire by lease.
- **Database roles.** Before a second node exists, the daemons stop sharing one role: one login
  role per component with the grants of `SECURITY.md` (the agent writes instances only, the edge
  reads routes only). Not done now because it changes every deployed unit file and the install
  steps; it is listed so it is not forgotten.

## 5. Placement, edge and networking

- **Accounting.** Admission moves from process environment to the node record (capacity in
  `nodes`, usage summed per `node_id`) with a Postgres advisory lock instead of a process mutex.
  Disk joins memory and CPU as an accounted resource per node (image bytes by digest, volumes,
  logs).
- **Drain.** `draining` stops new placements. Draining a node redeploys its stateless workloads
  elsewhere with the usual health-gated swap (new copy up, health, route flip, old copy stopped).
- **Stateful pinning.** A workload with a volume or a database requires `node_id` and is never
  moved or rescheduled automatically. A move is an operator action with a write freeze, a dump or
  volume copy, verification (row counts and checksums, as in `migration.md`), the switch, and the
  reverse path kept. A node that is offline is not a reason to start a second copy of a stateful
  workload.
- **Edge.** The edge stays on the control node. A remote run node publishes its container on its
  private address and the controller writes `privateaddress:port` as the upstream. The edge code
  does not change. Traffic between nodes travels over a private network (the existing
  Tailscale setup or WireGuard), never over the public interface; a run node accepts that port
  only from the edge. Certificates are issued and stored by the one edge; a second edge instance
  is **not** planned (Caddy on-demand certificates are not shared between instances without
  shared storage), so TLS never terminates on run nodes.
- **Private networking across nodes: decision.** No overlay network. All containers of one
  customer service (apps and its databases) are placed on one node, as `docs/ops/MULTI_SERVER.md`
  of the platform repo already does, so the per-host bridge is enough. Cross-node private
  traffic for one customer is out of scope until a customer needs a service larger than a node;
  then a host-level WireGuard mesh with explicit per-service rules, not a Docker overlay.
- **When to add a node.** The platform repo's thresholds apply unchanged (free RAM p95 under
  4 GB over 7 days, swap in constant use, CPU pressure p95 above 25%, about 180 containers,
  reserved paid RAM above 80%, Docker root at 75% disk), with lead time 3 to 4 working days.
  Buying or renting the second server is the operator's decision.

## 6. Failure

- **Node offline.** A run node whose heartbeat is older than a grace period is marked `down` in
  the UI and its instances unknown. Stateless workloads are rescheduled only after the lease
  expires **and** an operator confirmation in the first version; automatic rescheduling is a later
  option. Stateful workloads are never rescheduled.
- **Split brain.** One controller per database stays (session advisory lock). A node that lost
  contact keeps running its containers (fail static) and receives no new work. Two writers cannot
  both hold the lock.
- **Duplicate job.** A claim sets `claimed_by`, `attempts + 1` and a lease; the result is accepted
  only from the current holder of the current attempt (compare-and-set on those three). A pushed
  image is addressed by digest, so a repeated push is harmless. `fail_interrupted` is replaced by
  an expired-lease reaper when the second controller or a build node exists.

## 7. Disk

Measured by the operator on 2026-12-22 (root disk 197 GB, 74% used): Docker's loop file 140 GB
(78%), images 90.7 GB (227 images, 130 in use, 87 unused ones, about 29 GB), build cache 15 to
21 GB against a 10 GB policy (`docker builder prune` freed nothing because records are shared),
volumes 12 GB. One trial: a Railpack build of one project gave 268 MB against 1.58 GB before
(one project, not a general figure).

What the code says about the engine's own share (read, not measured on the server): the engine
keeps the newest 3 release images per workload (`ENGINE_KEEP_IMAGES`; the install docs set 2) and
caps the cache at `ENGINE_BUILD_CACHE_MB`, but the prune runs on `ENGINE_BUILDER` only, so the
extra builders created for per-workload build limits (`engine-build-<MiB>m-<millicpu>c`) are never
pruned: a plausible cause of a cache above its cap, **to be confirmed with `docker buildx ls` and
`docker buildx du` per builder on the host**. Whether the 87 unused images are the engine's or
the platform's is **not established**; the engine only runs demo workloads today and prunes its own
tags.

**Targets** (engine-managed storage per node, reviewed after the first measurement):

| Item | Target |
|---|---|
| Free space floor | New builds are refused below 15 GB free on the Docker root, a warning in the admin UI below 25 GB (the stop condition of `prod-demo.md`) |
| Build cache | One total cap across **all** engine builders, default 5 GiB, enforced after every build and hourly |
| Local release images | Running image plus the newest 2 releases per workload; older ones leave the node |
| Image size | Recorded per release; a warning in the release log above 1 GiB |
| Logs on the node | Container logs 10 MB x 3 (today); release logs 50 per workload; application logs older than that are archived, not kept |

**Cleanup never touches** volumes, an image a container uses, the workload's current release, the
release before it (the fast rollback), or anything not labelled by the engine.

**Rollback and cold storage.**

1. Hot: the running image and the previous release stay on the node.
2. Warm (later): a registry on the control node keeps releases by digest, compressed, shared layers
   once.
3. Cold (later): older releases leave the node as compressed content-addressed archives to the
   encrypted remote on Google Drive (rclone `crypt`), after upload and verification. If Drive is
   unreachable the local copy stays and an alert fires; deploys never wait for it.
4. Rollback order: local, then registry, then Drive, then rebuild from the commit. A restore shows
   as "restoring" with the measured time. That time is **not measured yet**; the assumption that
   most rollbacks hit the previous release (kept locally) must be checked against rollback data we
   do not have in the engine yet.
5. Live data (images that run, volumes, databases) never sits on a Drive mount. Archives of
   customer code can hold baked-in secrets: encrypted remote only, the credential held by the one
   component that uploads, and project deletion removes the cold copies as well.

**Google Drive facts used** (from the pages named, as read by a research run on 2026-12-22; check
the quotes again on the page before relying on them): 750 GB upload per user per 24 hours
(<https://knowledge.workspace.google.com/admin/drive/storage-and-upload-limits-for-google-workspace>),
files up to 5 TB, 500,000 direct children per folder, API quota of 325,000 units per minute per
user per project (<https://developers.google.com/workspace/drive/api/guides/limits>); rclone
reports about 2 files per second, asks for an own `client_id` because the shared one is retired
during 2026, and `--drive-use-trash=false` is needed for deletes to free quota at once
(<https://rclone.org/drive/>); crypt stores no hashes, integrity is `rclone cryptcheck`
(<https://rclone.org/crypt/>). Trashed files count against storage until permanently deleted
(<https://support.google.com/drive/answer/2375102>). A personal 5 TB plan page was not read.
Design consequences: release archives are few and large (fine); logs are batched into one
archive per application per day (tens of thousands of tiny files would hit the file rate and
folder limits); our own database holds the index (object name, plaintext sha256, size, release,
Drive file id), not Drive listings; local copy deleted only after `cryptcheck` passes; alert when
daily upload nears 600 GB; real throughput measured with an own `client_id` before this is
primary storage.

**Before and after.** Before is the paragraph above. After does not exist: it is filled in from
`docker system df` and `docker buildx du --builder <each>` on the host before and after the
guard and cap changes of section 9 are installed, which needs the operator's go for the install.

## 8. Not decided here

Buying a second server; the registry product and where its data directory lives; the Drive
account and its credentials; automatic rescheduling of stateless workloads; the application log
archive format (separate work in the platform repo).

## 9. Built now, as separate pull requests

1. **Schema `0014` and recording** (`0013` went to Compose) (additive): `nodes` roles, capacity and `last_seen_at` plus a
   `local` row; `releases` `image_digest`, `image_bytes`, `built_node_id`, `claimed_by`,
   `claimed_at`, `lease_expires_at`, `attempts`, `client_request_id`, `image_purged_at`. The
   controller fills digest, size and claim fields; nothing else changes behaviour.
2. **Disk guard and cap**: prune every engine builder under one cap, refuse builds under the free
   floor, warn on large images, mark `image_purged_at` when the pruner removes an image and make
   `rollback_target` skip purged releases.

Later, in this order: node credentials and the build job API, per-component database roles,
registry push and pull by digest, DB-backed admission with an advisory lock, drain and move,
cold archive of releases and logs.
