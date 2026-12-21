# Live demos on the production server: runbook

Status: **proposal for review, 2026-12-20. Nothing here has been run on the server.** The first
server step waits for the operator's go and for the maintenance window of tonight (Docker, the
platform database, a reboot) to be finished.

**Since 2026-12-21 the ordered command list is [prod-install.md](prod-install.md)**, written after the
read-only checks R1 to R7 and the operator's decisions (two demo hosts with per-host certificates,
one static proxy route file, admin on the tailnet address). Where this runbook and that list differ,
that list wins. GitHub Actions is off: wherever this text says CI builds the binaries or hosts the
artifact, read the release step of the local gate (`scripts/local-gate.sh . release`), whose
output directory holds the same binaries, `SHA256SUMS` and `BUILD-INFO`.

Scope: the engine runs **on the same host as the existing platform** with a few **internal demo
workloads** (our own sample apps) and **shadow builds of our own projects**. No customer workload,
no customer data, nothing of the existing platform is changed except one added route file in its
reverse proxy (section 3). The rules of [operations.md](operations.md) apply: the neighbours must
not notice.

## 1. Decisions in this proposal

| Question | Proposal | Why |
|---|---|---|
| Engine Postgres | **A separate container** (`postgres:18-trixie`, pinned by digest at install time, see section 4; the same major as the platform's database, so one major version to track and patch; CI tests on 18 too), its own volume, its own role and database, published on loopback only, memory ceiling 256 MiB | The platform's own database is being upgraded and is critical: sharing it couples our upgrades, backups and failures to it. The engine needs LISTEN/NOTIFY and a few connections, nothing the platform database has to carry. Cost: about 50 to 100 MiB resident (to be measured) |
| Who owns ports 80/443 | **Traefik keeps them.** The engine's Caddy listens on a private address and port only; Traefik forwards the demo hostnames to it | Nothing about public ingress changes; Caddy's own HTTPS is switched off (`ENGINE_EDGE_AUTO_HTTPS=false`), Traefik terminates TLS with the certificates it already issues |
| Demo hostnames | `demo-<name>.apps.deployvera.com`, one Traefik router per name (or one `HostRegexp` router), no new DNS record if the existing wildcard record covers them (to verify) | A name under the existing wildcard needs no DNS change. A separate customer apex is not bought for now ([customer-domain.md](customer-domain.md) is a future plan) |
| Admin UI | `ENGINE_ADMIN_LISTEN` on the tailnet address only (for example `10.0.0.5:8081`); no Traefik route, no public route | [admin-ui.md](admin-ui.md); read-only |
| Binaries | Built **in CI** as **static `x86_64-unknown-linux-musl`** binaries, never on the server | A build on the server takes memory and disk from the neighbours; static binaries make the server's glibc irrelevant; the artifact is pinned and checksummed and the install step verifies the sha256 (prerequisite P1) |
| Scale to zero | **Off** until the two sleep must-fixes are merged (no halt with established inbound connections; the flaky stop test explained). Then on for demo workloads only | A sleep bug that stops a busy app is not acceptable |

## 2. Prerequisites (before the server is touched)

- **P1. A release job in CI**: builds `engine-agent`, `engine-api`, `engine-controller`, `engine-edge`,
  `engine-migrate` in release mode for `x86_64-unknown-linux-musl` (static; confirm the server is
  x86_64 in R1; the dependencies need to build for musl, checked in that job), uploads them with a
  `SHA256SUMS` file as a workflow artifact, pinned by run id and commit.
  **Exists now** (the `release` job of `.github/workflows/ci.yml`): it runs on every push to `main` and
  on manual dispatch, after the `rust` job passes, never on pull requests. It builds the five binaries
  for `x86_64-unknown-linux-musl`, strips them, fails if any has an interpreter or a shared library,
  runs `engine-migrate` against a throwaway Postgres 18 and uploads the artifact
  `engine-<short-sha>-x86_64-musl` (30 days; `SHA256SUMS` and `BUILD-INFO` with the commit, rustc
  version and date). It publishes nothing and uses no secrets. Download and verify:

  ```sh
  gh run list -R deployvera/engine --workflow CI --branch main --status success --limit 5
  gh run download <run-id> -R deployvera/engine -n engine-<short-sha>-x86_64-musl -D engine-dl
  (cd engine-dl && sha256sum -c SHA256SUMS && cat BUILD-INFO)
  ```

  Compare `commit` in `BUILD-INFO` with the commit that is to be deployed. The file mode is lost in
  the artifact download: `chmod 755` the binaries after verifying. Run it on another branch with
  `gh workflow run ci.yml --ref <branch>`.
- **P2. The sleep must-fixes, the PSL wildcard check and the admin hardening merged** (admin UI
  stays off on the server until the hardening is in). CI's Postgres service is on 18 already.
- **P3. Demo sources: existing public repositories of ours, nothing new is published.** Read on
  2026-12-20 (public, no secrets needed to start):
  - `hello-deployvera` (MIT): a tiny Node web app, no Dockerfile (the **Railpack** path), reads
    `PORT`, health at `/healthz`. Git-built demo 1.
  - `deployvera-template-mcp-server`: Node with a `Dockerfile` (the **Dockerfile** path), reads
    `PORT`, health at `/health`; it starts without `MCP_AUTH_TOKEN` (every request is then
    refused as unauthorised), so a placeholder value or none is enough. Git-built demo 2.
  - One **well-known public image** as an image-source demo (a web echo or a static web server):
    create, health-gated swap, rollback, hosts and, later, sleep with nothing of ours involved.
  - `deployvera-template-whatsapp-bot`, `-voice-webhook` (Node, Dockerfile) and `-n8n` (Dockerfile)
    are **shadow-build** subjects (section 9), not served demos: they need real credentials to do
    anything useful, so they get placeholder build variables only (a shadow build never starts the app).
  Demos only have to start and pass the health check. Never a real secret; placeholder values only.
  The samples under `bench/samples` stay in this private repository.
- **P4. Worker check: not supported today (read in the code, 2026-12-20).** A workload without a
  port fails its release with "the workload has no port" (`crates/controller/src/work.rs`), and
  the health gate needs a published port and an HTTP answer below 500
  (`crates/controller/src/swap.rs`). So **there is no worker demo**: the demos are web apps only.
  Workers need a "no port, running is healthy" mode, designed together with the daily window of
  [scale-to-zero.md](scale-to-zero.md); until then they are out of scope for the engine.
- **P5. The server's maintenance (03:00 UTC tonight) finished and the operator's go.**

## 3. Read-only checks first (no change on the server)

Each prints a fact that this runbook assumes. Record the answers in the PR before step 1.

| # | Question | Command (read-only) |
|---|---|---|
| R1 | Architecture, kernel, glibc, systemd, cgroup v2 | `uname -m`, `ldd --version`, `systemctl --version`, `stat -fc %T /sys/fs/cgroup` (`cgroup2fs`) |
| R2 | Docker and buildx versions after the maintenance; does `docker buildx create --driver docker-container` work | `docker version`, `docker buildx version` |
| R3 | Free memory, swap, disk | `free -m`, `df -h`, `docker system df` |
| R4 | Ports in use: 8088, 2019, 5433, 9123, 9124, 18080, 8081 | `ss -ltnp` |
| R5 | How the reverse proxy takes extra routes: expected to be a watched file-provider directory that reloads on change (one file, no proxy restart); confirm its location, that it watches, which Docker network the proxy sits on and the address from which it can reach the host | read its configuration; do not edit |
| R6 | Does the wildcard DNS record already cover `demo-*.apps.deployvera.com`; **does the existing wildcard certificate cover those names**, or would the proxy request a new certificate per host (then use the existing wildcard certificate and add no ACME load) | `dig +short demo-x.apps.deployvera.com`; read the proxy's certificate resolver settings and stored certificate names |
| R8 | The platform's nightly database backup and off-site jobs: which they are, when they run, where they write, so the engine database joins them | list the timers and read the units; do not run them |
| R7 | Time sync, `docker info` storage driver, `vm.max_map_count`, user namespaces | `timedatectl`, `docker info` |

If R5 shows the proxy cannot be given a file route without a restart of the proxy, **stop and ask**:
a restart of the shared proxy is a customer-visible event.

## 4. Layout on the server

Everything of the engine lives under one name, so that it can be found and removed.

- User `engine` (no login shell), member of the `docker` group. **That group is root-equivalent**:
  the controller can start any container. This is the engine's trust model; it is why the sections
  on build isolation in [security-review.md](security-review.md) matter and why no customer workload
  runs here before they are closed.
- `/opt/engine/<version>/` holds the binaries and `SHA256SUMS`; `/opt/engine/current` is a symlink.
  `/etc/engine/engine.env` (mode 600, owner `engine`) holds the configuration, never in a repository.
- `engine.slice` and `engine.target`: the five daemons' units (from [examples/systemd](../examples/systemd))
  run in the slice with `MemoryMax=768M`, `CPUWeight=50`, `IOWeight=30`, and the target groups them.
- **Postgres image: `postgres:18-trixie`, pinned by digest.** The volume and data-directory
  facts below were read in the Debian (`trixie`) variant only; the Alpine variants (`18/alpine*`)
  were **not** read and are not allowed until someone reads their Dockerfile. At install time,
  pull the tag, record its digest (`docker image inspect --format '{{index .RepoDigests 0}}'`) in
  the install notes, and start the container from `postgres:18-trixie@sha256:<digest>`, so a later
  re-pull cannot change the minor version behind our back; a minor update is a deliberate change of
  that digest, after a dump.
- **Postgres 18 volume (verified 2026-12-20, read in `docker-library/postgres`, file
  `18/trixie/Dockerfile`, lines 197 to 200):** "in 18+, PGDATA has changed ... and the VOLUME has
  moved from /var/lib/postgresql/data to /var/lib/postgresql"; the file sets
  `ENV PGDATA /var/lib/postgresql/18/docker` and `VOLUME /var/lib/postgresql`. So the named volume
  is mounted at **`/var/lib/postgresql`**, never at `.../data` (a mount at the old path would leave
  the real data directory inside the container's own layer and lose it when the container is
  re-created). The first time, check with `docker exec engine-postgres psql -U postgres -c 'show
  data_directory'` and `docker inspect` that the data sits in the volume, and restart the container
  once before trusting it. A major upgrade later is a dump and restore, not an in-place change.
- Docker containers: `engine-postgres` (`--memory 256m`), `engine-caddy` (`--memory 128m`,
  `--network host`, admin API on `127.0.0.1:2019` only), the `engine-build` buildx builder
  (`memory=2g,cpu-shares=128,cpu-quota=100000,cpu-period=100000`), and the demo workloads
  (labelled `engine.managed=true`, limits from their specs, at most 256 MiB each).
- Engine configuration for the demo (values are examples): `ENGINE_DATABASE_URL` to the loopback
  Postgres (plaintext is allowed on loopback), `ENGINE_EDGE_LISTEN=<proxy-network gateway>:8088`,
  `ENGINE_EDGE_AUTO_HTTPS=false`, `ENGINE_EDGE_ON_DEMAND=false`, `ENGINE_BUILDER=engine-build`,
  `ENGINE_BUILD_CACHE_MB=2048`, `ENGINE_KEEP_IMAGES=2`, `ENGINE_ADMIN_LISTEN=<tailnet address>:8081`,
  `ENGINE_SHADOW_MAX_QUEUED=2`. `ENGINE_ALLOW_LOCAL_SOURCES` stays unset.
  **`ENGINE_BUILDER=engine-build` is required, not optional:** the claims that a customer build
  stops a shadow build and that BuildKit then really stops its running step were proven only on a
  `docker-container` builder (the step vanished 46 ms after its client was killed, local gate, arm64).
  Without `ENGINE_BUILDER` the engine builds on Docker's own BuildKit, which is **unproven** for that
  and cannot be limited apart from the Docker daemon; do not run the demo that way.
- Worst-case budget, to compare with R3: daemons 768 MiB ceiling (about 30 MiB idle), Postgres 256,
  Caddy 128, builder 2048, three demos 768: **about 4 GiB at the ceiling, under 1 GiB idle**, of the
  roughly 13 GiB available. Disk: images and cache are capped (cache 2 GiB, two images per
  workload); the abort threshold is in section 8.

## 5. Install (after the checks, with the operator present)

1. Download the CI artifact on the operator's machine, verify `SHA256SUMS`, copy it over the tailnet
   to `/opt/engine/<version>/`, verify again on the server, set `current`.
2. Create the user, directories and `engine.env` (a random API token of at least 32 bytes; the
   token is shown once and stored in the operator's password manager, not in a repository).
3. Start `engine-postgres`, create the role and database, run `engine-migrate`.
4. Start `engine-caddy`, the `engine-build` builder, then `engine.target`.
5. Add the engine database to the nightly local and off-site backup of the platform's database (R8), or a dedicated dump timer next to it using `scripts/backup.sh` (the copy that leaves the machine is encrypted, see [operations.md](operations.md) section 6).
6. `GET /v1/status` on the loopback API answers 200 with every check ok.
7. Add the **one** route file to the reverse proxy (from R5): host rules `demo-*` to
   `http://<gateway>:8088`. Nothing else of the proxy changes.
8. Create the demo workloads through the API (image sources first, see P3), deploy, check
   `https://demo-<name>.apps.deployvera.com` from outside and the admin UI from the tailnet.

## 6. Upgrade and rollback

- **Upgrade**: unpack the new version next to the old, verify checksums, `engine-migrate` (additive
  within a contract version; an older binary accepts a newer schema), flip `current`, restart the
  target. Take a dump first with `scripts/backup.sh`.
- **Rollback**: flip `current` back and restart the target. If a migration must be undone, restore
  the dump ([operations.md](operations.md) section 6). Demo data is disposable: the last resort is
  to drop and recreate the engine database.
- Releases of a demo workload roll back through the API as for any workload.
- **Restore drill** (before the demos are announced, then monthly): run `scripts/restore-rehearsal.sh` against the newest dump of the engine database, require the schema version and table counts to match, drop the throw-away database; and once, a full restore into a second container as in [operations.md](operations.md) section 6, with the daemons pointed at it, to prove they converge.

## 7. Stop everything with one command

`/usr/local/sbin/engine-stop` (installed in step 1) does, in this order: stop `engine.target`; stop
and remove every container labelled `engine.managed=true`; stop `engine-caddy`, the `engine-build`
builder and `engine-postgres` (the data volume stays). The demo hostnames then answer 502 from the
proxy and nothing else on the host changes. `engine-stop --remove-route` also deletes the proxy
route file. Complete removal (units, slice, user, `/opt/engine`, volume, builder) is a second,
separate script, so that stopping can never destroy data. Both are written and rehearsed on a
throw-away machine before the server.

## 8. What is measured, and when to stop

Collected for at least seven days, shown next to the numbers of [bench.md](bench.md):

- idle RSS and CPU of each daemon, Caddy and Postgres (`systemd-cgtop`, `docker stats`), with the
  admin UI open and closed;
- host memory available, load, disk free before and after each build;
- **neighbour impact**: a probe (one request every 10 s) against one of our own applications that the
  existing platform runs, before, during and after an engine build and a deploy swap; the demo
  does not pass if its p99 rises noticeably during an engine build;
- build time, image size and cache size of the demos (cold and warm), for the Coolify comparison;
- reload and wake times if scale to zero is on.

**Stop immediately (`engine-stop`) if**: any customer container is OOM-killed during the demo
window (`dmesg`/`docker events` watched by the probe), memory available on the host falls below
6 GiB, disk free below 25 GiB, host load stays above the platform's own normal peak for 5 minutes, any neighbour
probe fails or doubles its p99 during an engine build, or anything unexplained appears in the audit
log.

## 9. Shadow builds of our own projects

Only **our own** projects, only ones that build without secrets, and only public repositories
(the templates of P3 first) until private repository access is built. Create a workload with the git source, trigger
`POST /v1/workloads/{id}/shadow-builds` by hand with the other builder's result in `external`, read
`GET /v1/shadow/report`. The platform hook that does this for every build (3f) is not built; this
is a handful of manual data points to learn how the two builders differ, **not** the exit criteria
of [migration.md](migration.md) (14 days, 100 builds, 99% parity), which count only for the
customer phase.

## 10. What must be true before any customer workload

1. Security findings 4, 6, 7, 8 and 9 closed or accepted in writing ([security-review.md](security-review.md));
   a human review of the builder, the runtime and the edge, not only an agent's.
2. Admin hardening merged (per-source tarpit, aggregated audit rows, CSRF), and a clean run of the
   demo for at least 14 days without an unexplained incident.
3. The restart drill passed on this host (reboot and Docker restart: everything converges, demos
   serve again) and the backup and restore rehearsal passed with the real backup target.
4. The neighbour-impact criterion of section 8 passed over the whole period; idle memory of the three
   daemons within the budget of [bench.md](bench.md).
5. The free-app policy (sleep, grandfathering) decided and, if sleep is on, its must-fixes in
   production use on demos for two weeks.
6. The written go of the operator for the first customer workload, and that workload chosen by the
   operator (see [migration.md](migration.md) section 6 for the order).

## 11. Open questions

- R5 and R6: how the reverse proxy takes a route file, reaches the host, and which certificate serves the demo names.
- Is the builder's memory of 2 GiB enough for the demos' builds (a Node build peaked at what in the
  CI measurements; to be read from the harness runs), or does a demo build need more?
