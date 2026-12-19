# Benchmark: engine against Coolify

Status, 2026-12-20: **nothing here has been measured yet.** This file fixes what will be measured
and how, so the numbers cannot be chosen after the fact. The harness is slice 3e. Every result table
below is empty on purpose; a number appears only with the raw runs behind it.

The rule from the migration gate ([migration.md](migration.md)): the engine must not be slower
than Coolify in **any** line below, and the resource budget in [roadmap.md](roadmap.md) must hold.
"Not slower" means the engine's median is at most Coolify's median; when the difference is smaller
than the run-to-run spread of either, the lines count as equal.

## Setup

- Two identical scratch machines (same CPU, memory, disk, kernel, Docker version), one with the
  engine, one with Coolify at a pinned, current version. **Never the production server**, never a
  machine with customer data. Both run only their platform and the sample app during a run.
- Caches are named, not assumed: *cold* = freshly started Docker daemon with no images or build
  cache of the sample; *warm* = the same build repeated after one earlier build, with a one-line
  source change.
- Each line is run at least five times; the table gives median and worst run, the raw runs are kept
  next to this file (`bench-runs/`, plain CSV).
- The same git repositories, the same commit, the same resource limits (none unless stated).

## Sample projects

| Sample | What it is | Build path on both sides |
|---|---|---|
| Static | a small site (HTML, CSS, one script) | Railpack static, or Dockerfile with a web server image |
| Node | a small HTTP server with a lockfile and a build step | Railpack |
| Python | a small HTTP server with a requirements file | Railpack |
| Dockerfile | a multi-stage Dockerfile for a small compiled service | Dockerfile |

The repositories live in this repository's `bench/` directory once the harness exists, so anyone can
repeat the run.

## Lines measured

| Line | Definition | Per sample |
|---|---|---|
| First build | trigger to image ready, cold | yes |
| Cached build | trigger to image ready, warm | yes |
| Release time | image ready to the new version answering through the proxy (start, health, route switch), and the whole time from trigger to serving | yes |
| Platform idle memory | resident memory of everything the platform runs for itself with 0 apps, and with 100 idle apps | once per platform |
| Platform idle CPU | average over ten minutes, same two load points | once per platform |
| Added per app, memory | memory of the app's container plus every extra process or container the platform starts for it, minus the app's own | per sample |
| Added per app, disk | image, build cache, logs and database rows attributable to the app after ten builds and a day of requests | per sample |
| Engine daemons alone | resident set of controller, API and edge, each and in total | engine only (budget line) |
| Neighbour impact | p50 and p99 latency and error rate of applications run by the existing platform on the same server, during an engine build, during a deploy swap, and with the engine idle ([operations.md](operations.md)) | once per sample |

Platform idle memory is reported twice: with Postgres, Caddy and the Docker daemon counted and
without, because the engine's budget excludes them but the comparison with Coolify must not.

## Results

| Line | Sample | Engine median | Engine worst | Coolify median | Coolify worst | Verdict |
|---|---|---|---|---|---|---|
| First build | static | not measured | | | | |
| First build | Node | not measured | | | | |
| First build | Python | not measured | | | | |
| First build | Dockerfile | not measured | | | | |
| Cached build | (four samples) | not measured | | | | |
| Release time | (four samples) | not measured | | | | |
| Platform idle memory | 0 apps / 100 idle apps | not measured | | | | |
| Platform idle CPU | 0 apps / 100 idle apps | not measured | | | | |
| Added per app, memory | (four samples) | not measured | | | | |
| Added per app, disk | (four samples) | not measured | | | | |
| Engine daemons alone | idle | not measured | | n/a | n/a | budget 30 MB |

## Regression check in CI

The memory budget is checked on every change once the harness exists: a CI job starts the three
daemons against the CI Postgres, creates 100 idle workloads through the API, waits for the idle
state, reads each process's resident set from `/proc` and fails when the total is above the budget
or more than 10% above the recorded baseline (`bench/baseline.json`, changed only by a commit that
explains why). Build-time lines are not part of CI (they depend on the network and the machine); they
are rerun by hand before the gate opens and after large changes to the builder.
