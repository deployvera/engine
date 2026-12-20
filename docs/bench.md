# Benchmark: engine against Coolify

Status, 2026-12-20: **nothing in the comparison with Coolify has been measured yet**; the edge
reload numbers and the engine's idle memory further down are the only measurements so far. This file fixes what will be measured
and how, so the numbers cannot be chosen after the fact. The harness is slice 3e (done for the engine side; the Coolify side waits for its go). Every result table
below is empty on purpose; a number appears only with the raw runs behind it.

The rule from the migration gate ([migration.md](migration.md)): the engine must not be slower
than Coolify in **any** line below, and the resource budget in [roadmap.md](roadmap.md) must hold.
"Not slower" means the engine's median is at most Coolify's median; when the difference is smaller
than the run-to-run spread of either, the lines count as equal.

## Setup

- Decision 2026-12-20 (founder, via the coordinating session): **no separate test machine**. The
  comparison runs on the production server, inside its own systemd slice (`MemoryMax`, `CPUWeight`,
  `IOWeight`, `Nice`), off-peak, **one build at a time**, against **copies of a few internal or
  sample projects, never customer applications**. Both platforms build the same four samples
  ([`bench/samples`](../bench/samples)). Consequences, stated up front:
  - the numbers are **noisy** (neighbours, shared disk and page cache) and every table says so; the
    run-to-run spread decides "equal", not a single run;
  - builds run in Docker's daemon, not in the slice, so the slice limits only the engine's own
    processes. The engine is therefore measured twice: with its production builder (`ENGINE_BUILDER`,
    low CPU weight, which favours the neighbours) and with an unlimited builder (like for like with
    Coolify, which builds unlimited);
  - the engine's cold build empties only the engine builder's own cache (`docker buildx prune
    --builder ...`); nothing global is ever pruned, so neighbours keep their caches. Coolify's cold
    build is forced by the operator through its own "force rebuild";
  - creating the four sample applications in Coolify is a change to the production Coolify and needs
    an explicit go; the runner itself only reads (API) and builds.
  The harness (`bench/run.sh`, `scripts/idle-memory.sh`) is exercised in CI on a shared runner as a
  smoke test; those CI timings are **not** results and are not recorded here.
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

The repositories live in [`bench/samples`](../bench/samples), so anyone can repeat the run:
`bench/run.sh engine` and `bench/run.sh coolify` write one CSV row per run (the Coolify mode is
written from its public API documentation and has not been run yet).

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
| Engine daemons alone | 100 idle workloads, release build, CI runner | 27.0 to 29.8 MiB total (five runs) | 29.8 MiB | n/a | n/a | budget 30 MiB: holds, barely |

## Edge reload (measured in CI, slice 3d)

Not a comparison with Coolify, a property of the engine's design: every routing change rebuilds and
loads the whole Caddy configuration. Measured by `crates/edge/tests/reload.rs` on a GitHub-hosted
Linux runner (shared, so treat the digits as an order of magnitude), Caddy 2 in Docker on the host
network, five loads per size, two runs on 2026-12-20 (the median of each run, so the spread between
runs is visible):

| Routes in the table | Median load time |
|---|---|
| 100 | 12 to 14 ms |
| 1000 | 94 to 123 ms |
| 5000 | 435 to 618 ms |

Load time grows linearly (about 0.1 ms per route), so a deploy that changes one route costs a
tenth of a second at 1000 routes.

**Reloads are not perfectly hitless.** Requests were sent one after another, each on a new
connection (about 70 to 100 per second), to a stable route while the 1000-route table was loaded 20
times back to back (one load every 150 ms). Four CI runs lost 0 of 291, 2 of 208, 2 of 191 and
2 of 208 requests, all `connection closed before the response` at the moment of a handoff. That is about
0.1 request per reload at this rate, and it only happens when a request is in flight exactly as the
old server instance retires. A client that retries an idle connection (every browser does) never
shows it, and a deploy causes one or two reloads, not twenty. It is still a difference from a
proxy that updates routes without any handoff, so 3e measures the same thing on Coolify's proxy
and records it as a line of the gate; candidates if it matters: Caddy's `grace_period`, reloads
only on real route changes (already so), or a proxy that updates routes in place. The CI test fails
above 2% lost requests.

**Open finding for 3e:** Caddy's resident memory read right after these loads was 188 to 204 MiB with 5000
routes loaded (shared runner, after repeated reloads, so it includes garbage the Go runtime has not
returned yet). That is not an idle baseline and it is far above the daemon budget (which excludes
Caddy, but not the comparison with Coolify's proxy). 3e measures Caddy at idle and at 100 and 1000
routes after the memory settles, and tries `GOMEMLIMIT` before anything else.

## Engine daemons at idle (measured in CI, slice 3e)

`scripts/idle-memory.sh` starts the three release binaries against a CI Postgres and Caddy, creates
100 image workloads (`traefik/whoami`, a Go web server of a few MB) through the API, waits until all
are live, lets the daemons settle for a minute and reads each process's resident set and one minute
of CPU time from `/proc`. GitHub-hosted Linux runner, so the digits are an order of magnitude.
Five identical runs on 2026-12-20, same code (the comparison run with one malloc arena is mentioned below):

| Daemon | Resident set, four runs | Idle CPU over 60 s |
|---|---|---|
| controller | 12.4, 12.8, 13.2, 14.4, 15.1 MiB | 0.000% to 0.017% of one core |
| API | 7.6 to 8.0 MiB | 0.000% |
| edge | 6.9 to 7.1 MiB | 0.000% |
| **total** | **27.0, 27.7, 28.1, 29.2, 29.8 MiB** | |

(One more run with `MALLOC_ARENA_MAX=1` gave 12.2 MiB for the controller and 26.7 MiB in total.
Every daemon has one thread, so arenas should not matter; read it as part of the same spread, not as
a fix.)

- **The budget of 30 MiB holds, barely.** The worst run is 0.2 MiB under it. The controller is the
  one that moves: after a burst of deploys its resident set depends on timing and heap
  fragmentation, by up to 22% between identical runs. First thing to try to shrink it and make the
  spread small: returning freed memory to the system after a burst (`malloc_trim`), a decaying
  allocator, keeping less per workload. Each is a measured change, not a guess.
- The proposed split "no daemon above 12 MB" did not survive the measurement (controller 12.4 to
  15.1 MiB) and is dropped.
- CI therefore **fails when the total is more than 10% above `bench/baseline.json`** (the worst of the
  runs, 29.8 MiB) and only **warns** above the 30 MiB budget or when one daemon is 10% above its
  own baseline. Failing at 30 MiB would turn the build red on noise. Once the controller is smaller
  the baseline is lowered in a commit that says so.
- Anything that adds resident memory to a daemon (scale-to-zero's waker in the edge, the admin UI in
  the API) must be measured against these lines in the same change.
- **API with the admin UI on.** After the numbers above the script starts the API a second time
  with `ENGINE_ADMIN_LISTEN` set, signs in with `curl`, loads the status page and the list of the 100
  workloads, waits five seconds and prints `api+admin: <kB>`; the value is recorded as
  `rss_kb.api_admin` in `idle-memory.json` (not part of the total) and the job only **warns** above
  the API baseline plus 15%. One CI run on 2026-12-20, with the failed-login throttle and the CSRF
  tokens in: **8444 to 8616 kB (8.2 to 8.4 MiB)** over two runs, against 8628 kB for the API of the same run without the
  listener, so the listener, one session and the throttle's empty map are within the run-to-run
  spread. A single run, not a spread; the digits of the next runs go here.

Caddy, outside the budget but in the comparison: 10.0 MiB with no routes, 14.0 MiB with 100 routes
loaded and idle (the 188 to 204 MiB above was after 5000 routes and repeated reloads, so it is not
comparable). 3e still owes the 1000-route idle figure and the `GOMEMLIMIT` trial.

Observed while measuring: after a burst of deploys the controller logs `image cleanup failed:
Docker responded with status code 409: a prune operation is already running` many times. Each deploy
triggers an image prune and Docker allows one at a time, so back-to-back deploys race. Harmless (the
next prune does the work) but noisy, and it means the cleanup cost is paid per deploy; to be
rate-limited in the controller. One CI run also saw only 22 of 100 workloads go live in ten minutes
while the edge could not reach Caddy's admin API once; the next run took 35 seconds for all 100.
Treated as a stalled shared runner, to be watched, not explained.

## Regression check in CI

The memory is checked on every change (job `idle-memory`, [`scripts/idle-memory.sh`](../scripts/idle-memory.sh)): a CI job starts the three
daemons against the CI Postgres, creates 100 idle workloads through the API, waits for the idle
state, reads each process's resident set from `/proc`, fails when the total is more than 10% above the
recorded baseline (`bench/baseline.json`, changed only by a commit that explains why) and warns above
the budget (see the previous section for why not fail). Build-time lines are not part of CI (they depend on the network and the machine); they
are rerun by hand before the gate opens and after large changes to the builder.
