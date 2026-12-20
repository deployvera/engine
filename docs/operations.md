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
log retention) and creates files readable by their owner only. The schema holds environment
variables in clear text, so **the copy that leaves the machine must be encrypted in transit and at
rest**; the script does not copy anywhere on purpose (the off-site target is the operator's, and
the engine must not know it).

`scripts/restore-rehearsal.sh` restores the newest dump into a throw-away database, checks that the
schema version and every table came back, compares row counts with the live database
(`ENGINE_REHEARSAL_STRICT=1` fails on a difference; useful only when nothing writes in between),
and drops the throw-away database. `examples/systemd/engine-backup.{service,timer}` run both daily.
CI backs up a database, prunes, restores the dump, requires the counts to match, and requires that a
truncated dump is **rejected**. A real restore:

1. Create an empty database and `pg_restore --no-owner -d NAME < DUMP`.
2. Run `engine-migrate` against it (a dump from an older schema is brought up to date).
3. Point `ENGINE_DATABASE_URL` at it and start the controller, the API and the edge. The controller
   finds the containers by label and converges; the edge reads the routes again.

Not covered: continuous archiving (point-in-time recovery). A daily dump loses up to a day of
state; for the engine that is releases, tokens and audit rows, never customer data, and running
containers keep serving. Move to WAL archiving if that day matters.

## 7. "Is the engine healthy?"

`GET /v1/status` (read scope; [management-api.md](management-api.md)) answers 200 or 503 with the
failing check named. The controller and the edge write a heartbeat row on every pass (at most every
10 s and every 60 s), so a stopped or hung component shows up as silence rather than being guessed
at. A monitor should alert on a non-200 answer lasting more than a minute. Whether the engine
**restarts cleanly** after a host reboot or a Docker restart is a drill before the first cutover (3k), not something
the status check proves.

## 8. Reload cost

Measured by `crates/edge/tests/reload.rs` in CI; numbers in [bench.md](bench.md). Every change of
the routing table rebuilds and loads the whole Caddy configuration. That is simple and cheap at the
sizes measured (a reload can drop the odd in-flight request; see bench.md); if a table grows past what the benchmark covers, the answer is incremental updates
through Caddy's per-route admin paths, not a different design.
