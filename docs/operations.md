# Running the engine next to other workloads

First use on the production server, with demo workloads only: [prod-demo.md](prod-demo.md).

Decision, 2026-12-20: for now the engine runs **on the same server** as the existing platform, not
on a separate host. That makes the engine's own footprint and its effect on its neighbours a hard
requirement, not a nicety: whatever the engine does, applications managed by the existing platform
must not notice. The rules below make that enforceable and measurable. They apply until the engine
moves to its own host.

## 1. Cgroup limits for the daemons

[examples/systemd](../examples/systemd) has one unit per daemon with `MemoryHigh` and `MemoryMax`,
`CPUWeight`, `IOWeight`, `TasksMax`, and for the controller `Nice` and a lower I/O class. Values are
ceilings, not the budget: the idle budget in [roadmap.md](roadmap.md) is a few tens of MB in total.
The controller's ceiling is larger because `git`, Railpack and the Docker client run in its cgroup
during a build (they inherit its niceness and I/O class, so a build yields to running apps).

The units are examples and are **not tested in CI**; the first pilot machine is where they are
checked (`systemd-cgtop`, `systemctl show -p MemoryCurrent`).

## 2. Builds in their own cgroup, at low priority

The heavy part of a build is BuildKit, and BuildKit lives in Docker, outside the controller's
cgroup. Docker's built-in BuildKit cannot be limited separately from the Docker daemon. So builds
run on a `docker buildx` builder of the `docker-container` driver, whose BuildKit runs in its own
container with a memory ceiling and a low CPU weight:

```bash
docker buildx create --name engine-build --driver docker-container \
  --driver-opt memory=4g,cpu-shares=128,cpu-quota=200000,cpu-period=100000
docker buildx inspect --bootstrap engine-build
# controller environment:
ENGINE_BUILDER=engine-build
```

`cpu-shares=128` against the default 1024 means the build only takes CPU the other containers do not
use; `cpu-quota/cpu-period` caps it at two cores even when the machine is idle. Size both for the
host. Unset `ENGINE_BUILDER` and the engine builds on Docker's own BuildKit (fine for a test
machine, not for a shared server). CI creates such a builder and checks that its container really
carries the limits (`a_build_on_a_resource_limited_builder_...`). The build cache lives in that
builder's volume; the cache cap in `ENGINE_BUILD_CACHE_MB` is applied to it.

**Previews of pull requests never use these builders.** Their code is not reviewed, so they are built on
`engine-build-preview-<MiB>m-<millicpu>c`, one for all previews with the same limits: the workload's `build`
limits, else the engine's defaults, else 2048 MB and one CPU. It is made at the first preview.

**The cap is one total over every engine builder.** A build with its own limits (the workload's
`build` limits or `ENGINE_BUILD_MEMORY_MB` / `ENGINE_BUILD_CPUS`) runs on a builder of its own,
`engine-build-<MiB>m-<millicpu>c`, and each builder has its own cache. After every build and every
hour the controller lists the builders (`docker buildx ls`), takes those whose name starts with
`engine-build` plus the configured `ENGINE_BUILDER`, and prunes each to `ENGINE_BUILD_CACHE_MB`
divided by their number (all `engine-build-preview-...` builders together get an eighth of the cap and
share that), so the total stays under the cap whatever each one holds. A builder that
cannot be pruned is logged and the others are still pruned. Check it with
`docker buildx du --builder <name>` per builder.

**Disk guard** (controller environment; sizes in GiB):

| Variable | Default | Meaning |
|---|---|---|
| `ENGINE_MIN_FREE_GB` | 15 | A build is refused (release `failed`, the log says how much is free) while the Docker root has less free space; shadow builds end as `skipped_busy` with reason `low_disk`. 0 turns the refusal off. If the free space cannot be measured nothing is held back (logged once) |
| `ENGINE_WARN_FREE_GB` | 25 | Below this a build still runs but its release log starts with a warning. Never lower than the floor |

The floor also holds for the disk of `ENGINE_DATABASE_BACKUP_DIR` (backups of managed databases, off
when unset; see [databases.md](databases.md#backups)).

The controller also writes the Docker root's total and free bytes and the time into the `local` row
of `engine.nodes` once a minute (`disk_total_bytes`, `disk_free_bytes`, `last_seen_at`). A release
whose built image is larger than 1 GiB gets a warning line in its log. When the image cleanup
removes an image it sets `image_purged_at` on the releases that used it; a rollback is then not
offered those releases (the API answers 409 and says to deploy that commit again).

## 3. The seam to a separate build host

There is no separate build server for now. The builder is written so that moving it later changes
no API and no schema:

- the controller asks for exactly one thing, `builder::build(request, tools, log)`: *source
  directory in, image reference out*, with build output streamed to the release log;
- the image reference is a plain string (`releases.image`), so it can name an image in a local
  Docker today and an image in a registry tomorrow;
- a separate host means a second implementation behind the same call (run the build there, push to
  a registry, return the registry reference) plus a registry; the management API, the release table
  and the deploy swap stay as they are;
- `ENGINE_BUILDER` already points at *a builder by name*, which can be a remote `buildx` builder
  (`docker buildx create --driver remote`) as a first step.

## 4. What is measured during the pilot

Besides the lines in [bench.md](bench.md): the latency and error rate of neighbouring applications
(managed by the existing platform) while an engine build runs and while a deploy swaps, against
the same applications with the engine idle. The pilot does not pass if a neighbour's p99 latency
rises noticeably during an engine build; limits are tightened until it does not.

### Container watch (contract 31)

The controller follows Docker's event stream (`die`, `oom`, `kill`; a push, nothing is polled for
it) and once a minute makes one container list call and reads four cgroup files per running engine
container. Estimated, not measured: under 1 ms of the controller's CPU per container per minute,
one statement each for the list and the samples, no extra process and no `docker stats` stream.
Storage: 288 rows per workload and day, 7 days kept, so 80 workloads are about 160 000 rows (some
tens of MB with indexes). `ENGINE_USAGE_STATS=false` stops the CPU and memory history; the list and
the events stay, because "Şu an" needs them. While an admin page is open the facts round (once a
minute) also runs `docker system df -v` and sums the container log files.

## 5. Certificates on demand

With automatic HTTPS on (the default) the edge does not ask for certificates when it loads the
routing table. Caddy requests one at the first TLS handshake for a name, and before it does so it
asks the edge's permission endpoint, `GET http://127.0.0.1:9123/ask?domain=NAME`
(`ENGINE_EDGE_ASK_LISTEN`). The answer is 200 when `NAME` has a valid route (or sits one label below
a `*.` wildcard route) and 404 otherwise, from a copy of the host names refreshed on every sync, so
a handshake never waits for Postgres. Two things follow:

- Pointing a DNS record at the server does not make it request certificates for that name: no
  route, no certificate. The CA's rate limits cannot be burned by strangers.
- A restart does not cause a burst of certificate requests for every domain at once; each is
  requested when its first visitor arrives (a first visit pays the issuing time once).

The endpoint has no authentication because it reveals one bit and Caddy cannot send a token; keep it
on loopback (the default). It needs Caddy 2.8 or newer (the `permission` module).
`ENGINE_EDGE_ON_DEMAND=false` goes back to requesting every route's certificate when the
configuration loads. CI proves the whole chain with Caddy's own local CA instead of ACME: a
registered name gets a certificate at the first handshake, an unregistered one gets none. Real ACME
issuing is **not** exercised in CI (it would need public DNS); the first pilot domain does that.

## 6. Backup and restore rehearsal

`scripts/backup.sh` writes `pg_dump --format=custom --schema=engine` to `ENGINE_BACKUP_DIR`,
refuses a dump it cannot list, keeps the newest `ENGINE_BACKUP_KEEP` (30, the same as the 30-day
log retention) and creates files readable by their owner only. The dump holds
environment variables: encrypted when `ENGINE_SECRET_KEY_FILE` is set, else in clear text. Either
way **the copy that leaves the machine must be encrypted in transit and at rest**; the script does not copy anywhere on purpose (the off-site target is the operator's, and
the engine must not know it).

`scripts/restore-rehearsal.sh` restores the newest dump into a throw-away database, checks that the
schema version and every table came back, compares row counts with the live database
(`ENGINE_REHEARSAL_STRICT=1` fails on a difference; useful only when nothing writes in between),
and drops the throw-away database. `examples/systemd/engine-backup.{service,timer}` run both daily.
CI backs up a database, prunes, restores the dump, requires the counts to match, and requires that a
truncated dump is **rejected**.

**The key file is not in the dump.** Back up `ENGINE_SECRET_KEY_FILE` separately, in a
place that does not also hold the dumps (whoever has both has the values). If the key is lost, the encrypted
values are lost: every variable has to be entered again. The rehearsal counts rows and does not
decrypt, so it does not notice a missing or wrong key.

A real restore:

1. Create an empty database and `pg_restore --no-owner -d NAME < DUMP`.
2. Run `engine-migrate` against it (a dump from an older schema is brought up to date).
3. Put the key file of that time back and set `ENGINE_SECRET_KEY_FILE`. `engine-migrate
   encrypt-secrets` against the restored database opens every value and fails if one does not match
   the key, so it is also the check.
4. Point `ENGINE_DATABASE_URL` at it and start the controller, the API and the edge. The controller
   finds the containers by label and converges; the edge reads the routes again.

Not covered: continuous archiving (point-in-time recovery). A daily dump loses up to a day of
state; for the engine that is releases, tokens and audit rows, never customer data, and running
containers keep serving. Move to WAL archiving if that day matters.

The managed databases have backups of their own ([databases.md](databases.md#backups)). Their rows are
in the `engine` schema, so the engine's dump and that directory belong together: copy both off the
server.

## 7. "Is the engine healthy?"

`GET /v1/status` (read scope; [management-api.md](management-api.md)) answers 200 or 503 with the
failing check named. The controller and the edge write a heartbeat row on every pass (at most every
10 s and every 60 s), so a stopped or hung component shows up as silence rather than being guessed
at. A monitor should alert on a non-200 answer lasting more than a minute. Whether the engine
**restarts cleanly** after a host reboot or a Docker restart is a drill before the first cutover (3k), not something
the status check proves.

A hang that keeps the heartbeat alive is possible too (the controller runs on one thread, so one
Docker or database call that never returns freezes every job). The controller therefore watches
itself and says so in its log, once when it starts and once when it ends: a Docker call or a step of
its own loop (state read, housekeeping, sleep pass) after 60 seconds, a release job after
`ENGINE_STUCK_MINUTES` (default 10). The line names what is waiting, for example
`watchdog: docker start of <container> (release 12) is still running after 60 s` or
`watchdog: release 12 of <workload> in state built/deploying ... is still running after 600 s`. It
only reports: nothing is cancelled, and a long build or pull also trips it (the second line gives
the real duration).

## 8. Reload cost

Measured by `crates/edge/tests/reload.rs` in CI; numbers in [bench.md](bench.md). Every change of
the routing table rebuilds and loads the whole Caddy configuration. That is simple and cheap at the
sizes measured (a reload can drop the odd in-flight request; see bench.md); if a table grows past what the benchmark covers, the answer is incremental updates
through Caddy's per-route admin paths, not a different design.

## 9. Local gate (replaces CI while GitHub Actions is unavailable)

While Actions cannot run, a pull request is merged only after `scripts/local-gate.sh` has passed on
its head (or a failure is shown to exist on `main` as well). The script runs the jobs of
`.github/workflows/ci.yml` in Linux containers on one machine:

```bash
git fetch origin pull/123/head && git worktree add --detach ../pr-123 FETCH_HEAD   # or any checkout
scripts/local-gate.sh ../pr-123                            # all steps
scripts/local-gate.sh ../pr-123 fmt clippy test            # some steps
GATE_REPEAT=15 GATE_EVENTS=1 scripts/local-gate.sh ../pr-123 sleep   # flaky-test hunt, with docker events
```

It prints a table (step, PASS/FAIL, seconds, and for `test` the passed/failed/ignored counts summed
over all test binaries), exits non-zero when a step failed and keeps the full logs in a directory it
names (`GATE_LOG_DIR`, default `/tmp/gate-logs`).

| Step | CI job and step it stands for |
|---|---|
| `fmt`, `clippy`, `test` | `rust`: `cargo fmt --check`, `cargo clippy ... -D warnings`, `cargo test --workspace` (the gate adds `--no-fail-fast`) |
| `reload`, `sleep`, `backup`, `bench-smoke` | the remaining steps of `rust`: reload benchmark and Caddy memory, scale to zero end to end, backup and restore rehearsal, benchmark harness smoke |
| `idle-memory` | `idle-memory` |
| `deny`, `audit` | `deny` (what cargo-deny-action v2.1.5 runs: `cargo-deny --log-level warn --manifest-path ./Cargo.toml --all-features check`, cargo-deny 0.22.2), `audit` (`cargo audit --deny warnings`) |
| `secrets` | `secrets`: the gitleaks image over the whole history of the checkout's repository |
| `release` | `release`, only when the tested ref's `ci.yml` has it: static musl build in a `linux/amd64` container, checks, checksums, smoke test |

How it is built: a test image `gate-rust:<toolchain>` (the toolchain of `rust-toolchain.toml`, else
1.100.1; docker CLI and buildx, Railpack pinned and checksum-verified from the version `ci.yml`
names, musl-tools) and a Docker daemon of the gate's own, `gate-dind`. Postgres (default
`postgres:18-trixie`, `GATE_PG_IMAGE` overrides), the TLS Postgres on 5433, Caddy on the host
network, the resource-limited BuildKit builder `gate-engine-test` and every container the tests
start run inside that daemon. The test container shares its network namespace, so `127.0.0.1:5432`,
`:5433`, `:2019` and the published ports of the tests' containers behave as on a CI runner. A
separate daemon is used because the tests bind `:8080` and remove containers by label, which on the
machine's own Docker would clash with, and could remove, unrelated containers. Everything the gate
creates on the machine's Docker is named `gate-*`. Only `gate-dind` is privileged; the machine's
`docker.sock` is mounted nowhere, the checkout is mounted read-only into the test container only,
and nothing is written outside the worktree except the log directory. The containers are removed
at the end of every run, also after a failure or Ctrl-C. The cache volumes (`gate-dind-data`,
`gate-work`, `gate-target`, `gate-cargo`, `gate-share`) stay, but each run ends by pruning the inner
build cache and dangling images, removing `gate-dind-data` if it is over 20 GB, wiping the target
directories in `gate-target` if it is over 15 GB, and printing the size of every volume.
`cargo-deny` (pinned to the version of the action) and `cargo-audit` are installed once into
`gate-cargo` (`GATE_REFRESH_TOOLS=1` reinstalls them).

Differences from CI, which matter when reading a result:

- **Architecture.** The machine is probably arm64; CI is x86_64. Only `release` runs `linux/amd64`,
  emulated and slow.
- **`idle-memory` is not comparable with `bench/baseline.json`** (an x86_64 baseline). The gate runs
  it with `ENGINE_IDLE_ENFORCE_BUDGET=0`: the numbers are printed, nothing fails on them. Use it to
  see that the step still runs, not to judge a regression.
- **Postgres version.** The gate defaults to the production major (18); a ref whose `ci.yml` still
  names 17 is tested on 18 unless `GATE_PG_IMAGE` says otherwise.
- **Shared machine.** Timings and `reload`/`sleep` margins are those of a laptop VM; a timing test
  that fails once should be repeated (`GATE_REPEAT`) before it is called a defect.
- **Hand-copied commands.** The step bodies in `scripts/gate/steps.sh` are copied from `ci.yml`;
  change both when a CI step changes.

Needs: Docker with a Linux VM of about 8 GB, 30+ GB of free disk on the host (`GATE_MIN_FREE_GB`;
a full host disk stops the Docker VM in the middle of a run, so the gate checks before every step
and, below the limit, marks the remaining steps SKIP, cleans up and exits non-zero), network access (Docker Hub, GitHub, crates.io, ghcr.io), and a first run of
tens of minutes; reruns reuse the caches. Dev and test builds run without debug info
(`CARGO_PROFILE_DEV_DEBUG=0`) to keep the cache small.

## 10. Release binaries

Every push to `main` builds the five binaries as static `x86_64-unknown-linux-musl` executables and
keeps them for 30 days as the CI artifact `engine-<short-sha>-x86_64-musl`, with `SHA256SUMS` and
`BUILD-INFO`. Nothing is published and nothing is built on the server; download and verify steps are
in [prod-demo.md](prod-demo.md), prerequisite P1. CI runs its database tests, including the backup
and restore rehearsal of section 6, on Postgres 18.

## 11. Open items (found while gating; not fixed)

- **`ENGINE_SLEEP` flake, root cause unknown.** An earlier CI run failed the sleep test with
  "container not seen stopped". It never reproduced in the local gate (15 of 15 on `main`, then 6 of
  6 and several full runs after the sleep changes), so the cause is not found and the flag stays off
  everywhere until it is.
- **Deploys that stop part-way in `idle-memory` (found, fixed, one open question).** The step ended
  with 0, 16, 32 or 64 of 100 workloads live and the rest in `deploying` while their containers ran
  (about one run in two on an arm64 laptop; it never failed on the sleep test, which has one
  workload). The controller's log stayed silent until the watchdog said `reading the desired and
  observed state is still running after 60 s`: the loop was waiting for a query that Postgres was not
  slow to answer. Cause: the loop and every job share **one** database connection, which delivers
  answers in order and hands an answer over only when the future that asked for it is polled; jobs
  are polled only inside the loop's `select!`, so a job holding unread rows held up the loop's own
  query, and the loop never got back to the `select!`. `connection_order.rs` shows both halves
  against real Postgres. Fix: everything the loop awaits itself goes through `alongside`, which keeps
  polling the jobs. Not shown: that this was the only way to stall; if the watchdog ever names
  another call, that is a different bug.
- **Unverified on the real server: reading `/proc/<pid>/net/tcp`.** The sleep check counts open
  connections by reading that table for the container's pid. If the controller's user cannot read it,
  or sees another pid namespace, the app simply never sleeps (the safe direction); measure on the
  first real trial.
- **Not measured on x86_64.** The gate runs on arm64. The idle-memory numbers and the sleep timings
  (for example the 30 s keep-alive floor) were not repeated on the server's architecture.

## 12. Where each service listens

Customer containers reach the host through the Docker bridge gateway, so any service on the host
that listens on `0.0.0.0`, `::` or the gateway address is reachable from every customer container.
Audit of every listener of the engine (2026-12-21):

| Service | Setting | Allowed | Enforced by |
|---|---|---|---|
| `engine-api` management API | `ENGINE_API_LISTEN` (default `127.0.0.1:8080`) | loopback or a private address | start-up check (`contract::bind`), refuses `0.0.0.0`, `::` and public addresses |
| `engine-api` private API | `ENGINE_API_PRIVATE_LISTEN` (unset: none), e.g. the bridge gateway `10.0.1.1:18080` | loopback or a private address | the same start-up check; the listener accepts `shadow`-scoped tokens only (403 for any other, `ENGINE_API_TOKEN` included). It is deliberately reachable from containers, so the host firewall must allow only the platform's API container (source address or bridge) to this port and drop every other customer container and network |
| `engine-api` previews of pull requests | `ENGINE_PREVIEW_DOMAIN` (unset: none) | a domain nothing else runs on | not a listener: previews get host names below it, served by the edge ([prod-install.md](prod-install.md), step 24) |
| `engine-api` push hooks | `ENGINE_HOOK_LISTEN` (unset: none) | loopback or a private address | the same start-up check; refuses to start without `ENGINE_HOOK_URL`. It serves only `POST /hooks/{workload}` and is the one listener of the API meant to be reached from the internet, through the edge ([prod-install.md](prod-install.md), step 23) |
| `engine-api` admin UI | `ENGINE_ADMIN_LISTEN` (unset: none) | the VPN address | the same check, plus the existing port and `Host` checks |
| `engine-edge` permission endpoint | `ENGINE_EDGE_ASK_LISTEN` (default `127.0.0.1:9123`) | loopback only | start-up check, exit code 2 |
| `engine-edge` waker | `ENGINE_WAKER_LISTEN` (default `127.0.0.1:9124`) | loopback only | start-up check (existed) |
| Caddy admin API | `ENGINE_CADDY_ADMIN_URL` (engine side) and Caddy's own `admin` setting | loopback | the edge refuses a non-loopback URL; Caddy's binding itself is **not** checked by the engine: keep Caddy's default (`localhost:2019`), never `admin 0.0.0.0:2019` |
| Postgres | its own configuration (`-p 127.0.0.1:5433:5432` in [prod-install.md](prod-install.md)) | loopback or a private address | **not enforced**: operator's configuration; never publish it on the bridge gateway or `0.0.0.0` |
| Caddy public listeners | `ENGINE_EDGE_LISTEN` (default `:80,:443`) | public, intended | not restricted; in [prod-install.md](prod-install.md) it is the gateway address on purpose (the existing proxy forwards to it) |

A private address is still reachable from containers when it belongs to the host or a bridge. Keep
a host firewall rule that drops traffic from the `engine` bridge (and `docker0`) to the host's
service ports, and check from inside a container (`wget -T3 http://<gateway>:<port>`) after every
change of these settings. The checks above refuse the unsafe shapes at start-up; they cannot see
the firewall.
