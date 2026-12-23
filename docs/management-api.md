# Management API and operator console (design)

Status: design only, no code. The engine's only interface today is the Postgres schema
([schema.md](schema.md)). Operators who like to open a panel and change settings by hand (the
Coolify experience), and organizations that self-host the engine, need a friendlier surface. This
document defines the HTTP API such a surface is built on and lists the screens. The UI itself is
out of scope here; any console is just a client of this API, exactly like a CLI or a script.

## What the Coolify UI does well (the bar to meet)

Read from Coolify's per-application screens (see [prior-art.md](prior-art.md)). The operator
console should cover at least these, each backed by an endpoint below:

| Coolify screen | Our endpoint or field |
|---|---|
| General: build strategy (Railpack, Dockerfile, static, image), install/build/start commands, base and publish directory, pre and post deploy commands, port, domains | `PATCH /v1/workloads/{id}` (`spec.build`, `spec.commands`, `port`), `PUT .../domains` |
| Environment variables, build-time variables, bulk edit | `PUT .../env` (secret values write-only) |
| Health check: type, path, expected status, interval, timeout, retries, start period | `spec.health` |
| Resource limits: CPU limit, CPU shares, memory limit, reservation, swap | `spec.limits` |
| Persistent storage and volume backups | `PUT .../volumes`, `.../backups`, `.../backup-schedule` |
| Server and destination selection | `node_id` in the workload (placement) and `POST .../move` |
| Deployments list with logs, redeploy, rollback, cancel | `GET .../releases`, `POST .../deploy`, `.../rollback`, `.../cancel` |
| Restart, stop, start | lifecycle endpoints |
| Live logs, terminal | `GET .../logs` (SSE), `GET .../exec` (WebSocket) |
| Rolling-update drain seconds, stop grace period, max restart count | `spec.rollout`, `spec.restart` |
| Webhooks, private repositories | `.../git...`, see [Private repositories and deploy on push](#private-repositories-and-deploy-on-push) |
| Preview deployments, tags | later (contract v3): not needed for the first console |
| Notifications, teams, cloud-provider tokens, GitHub/GitLab apps | out of scope for the engine; the control panel on top owns them |

Deliberately different from Coolify: the screen shows **observed** state next to the desired
state (`generation` against `observed_generation`), instead of one status column that is a cache
of Docker output.

## Principles

- **One thin service, no second source of truth.** A new `api` crate (HTTP, JSON) writes the
  *desired* tables, reads the *observed* ones and streams events. It holds no state of its own
  beyond what the schema holds, so the schema stays the contract and the API can be replaced.
- **Declarative.** `PUT/PATCH` change desired state and return at once; the controller does the
  work. Every workload exposes `generation` (desired) and `observed_generation` (what the agents
  last reconciled), so a client can show "applying..." and wait for convergence.
- **No polling for clients either.** Logs, events and workload status are Server-Sent Events;
  a UI subscribes instead of refreshing.
- **Boring HTTP.** `/v1` prefix, cursor pagination, `Idempotency-Key` on every `POST`,
  `If-Match: <generation>` for optimistic concurrency on `PUT/PATCH`, errors as
  `application/problem+json` (RFC 9457). An OpenAPI document is generated from the code.
- **Secrets are write-only.** Env values marked secret are never returned; reads show `"set": true`.
- **Least privilege.** Bearer tokens carry scopes (`read`, `deploy`, `admin`) and may be limited
  to a set of workloads. Every mutation lands in the audit log with the token's name.

## Implemented (single-server slice)

`engine-api` serves a subset of the endpoints below; everything else in this document is still a
design. Configuration is environment only: `ENGINE_DATABASE_URL`, `ENGINE_API_TOKEN` (at least 16
characters; the bootstrap administrator, see below), `ENGINE_API_LISTEN` (default `127.0.0.1:8080`; no TLS of its own, so keep it on a
private network or behind the edge).

| Call | Behaviour |
|---|---|
| `GET /healthz` | No auth. |
| `GET /v1/info` | API and schema version. |
| `GET /v1/status` | Read scope. "Is the engine healthy": 200 when every check passes, 503 otherwise, same body either way. Checks: `database`, `schema` (at least the version this build needs), `docker`, `controller` and `edge` (each writes a heartbeat in `engine.heartbeats` on every pass; `docker` is not asked by the API, which runs without Docker access: it is the controller's last report of its own ping, and unknown, so not ok, while the controller's heartbeat is missing or stale; silent for more than 120 s / 180 s counts as down, and a component that never reported is down). `summary` adds workload count and release queue facts under `releases`: `queued`, `running`, `oldest_queued_seconds` and `failed_last_day` count **normal releases only** (shadow builds never make the platform look busy or unhealthy), and `shadow_queued` is the number of queued shadow builds (additive field). It is meant for a monitor or a person; `/healthz` stays the plain liveness answer of the API process. |
| `GET/POST /v1/workloads`, `GET/PATCH/DELETE /v1/workloads/{id}` | Validation: id, port, hosts (lowercased, a host belongs to exactly one workload or route, otherwise 409), replicas 0 or 1, spec, git URL and ref, image reference. `PATCH` replaces `spec` as a whole. See "Spec fields for git apps" below. |
| `POST .../deploy` | Optional `{"no_cache": true}` (builds only, 400 on image sources): `docker buildx build --no-cache` for this one release, so every step runs again (cache mounts keep their content). Optional `{"ref": ...}` and `{"git_token": ...}` (git) or `{"image": ...}` (image sources), and `{"client_request_id": ...}`: a key of 1 to 128 printable ASCII characters (400 otherwise). A repeated deploy of the same workload with the same key answers 202 with the release the first one created and queues, admits and changes nothing (the key is unique per workload; another workload may use it again). Answers 202 with the queued release; when the Docker root has less free space than `ENGINE_MIN_FREE_GB` (default 15 GiB) the release ends `failed` with that reason instead of building; a newer queued release cancels older queued ones. `git_token` is a read token for a private repository (slice 1): https URL only (400 otherwise, and 400 on image sources), 1 to 512 printable characters, kept for an hour in `engine.release_credentials` (the shadow-build mechanism, no schema change), given to git through a credential helper that reads an environment variable (never on a command line or in a file), masked in git's output, **deleted as soon as the clone has finished** (success or failure) and when the release is cancelled, replaced or failed; never on the release row, never returned, logged or audited. The user name that goes with it follows the host of the URL: GitHub and unknown hosts `x-access-token`, GitLab (host contains `gitlab`) `oauth2`, Gitea, Forgejo and Codeberg `token`. It wins over access stored for the workload (see [below](#private-repositories-and-deploy-on-push)). |
| `POST .../releases/{release}/cancel` | Deploy scope. Stops a `queued` or `building` normal release: the status becomes `cancelled` (error `cancelled by request`), its token is deleted, and the controller (which polls once a second) kills the build's whole process group, so the build slot is free within seconds. A release waiting for a build slot never starts. Calling it again on a cancelled release answers 200 with the same release (idempotent); 404 for an unknown release or another workload's; 409 for a release that is already `built`, `deploying`, `live`, `superseded` or `failed`, and for shadow builds (they yield to customer builds by themselves). |
| `POST .../restart`, `.../rollback` | A new release of the live image, or of an earlier release (`{"release": id}`, default the last superseded one). They go through the same health-gated swap as a deploy. A release whose image the cleanup removed from the node to free disk (`image_purged_at` is set) is never the target: the default skips it, and asking for it, or having no other, answers 409 with a message that says to deploy that commit again. |
| `POST .../stop`, `.../start` | Set desired replicas to 0 or 1; the controller removes or recreates the container and the route. |
| `POST .../shadow-builds` | Deploy scope. Optional `{"ref": ..., "external": {"status": "finished" \| "failed" \| "cancelled", "seconds": number}, "git_token": "..."}`. `external` is what the platform saw the other builder do (Coolify's `coolify_status` and `coolify_duration_ms` / 1000; the admin Workloads page shows it next to the engine's result). `git_token` is a read token for a private repository: https URL only (400 otherwise), 1 to 512 printable characters, kept for an hour in `engine.release_credentials` (not on the release), given to git through a credential helper that reads an environment variable, masked in git's output, deleted when the release ends, never returned or audited. This endpoint is the "build only" release: a separate action, not a flag on `deploy`, so that no code path can turn a build-only release into a deployment (the database also refuses a shadow release in any deploy state). Queues a **shadow release** of a git workload: the controller builds it through the normal queue and limiter with the workload's build variables only, records `build_stats` (`seconds`, `image_bytes`, `strategy`), removes the image and ends it as `shadowed`. No container is started, no runtime variable is read, no route, replica count or generation changes. 202 with the release; 400 for an image source or invalid input; 409 for a workload without a source; 429 with `Retry-After` when more than `ENGINE_SHADOW_MAX_QUEUED` (default 3) shadow releases are queued or building engine-wide (the count and the insert run under one advisory lock, so the cap is exact even for concurrent callers). A shadow build is also **lower priority than every customer build**, and one at a time engine-wide: when it would start and a normal release is queued or building, or the host's one-minute load is above `ENGINE_SHADOW_MAX_LOAD` (default 70% of the CPUs, 0 turns it off), nothing is built and the release ends as `skipped_busy` (`build_stats.reason` is `customer_build`, `host_load` or `low_disk`, the last when the Docker root has less free space than `ENGINE_MIN_FREE_GB`; no waiting, no retry: the platform may queue it again). A running one is stopped and queued again when a normal release is queued (its log says so) and is then skipped if the customer build is still there. A failed shadow build records `build_stats` `{"seconds", "error_class"}` with the class `clone`, `build`, `timeout`, `output_limit` or `other`. Shadow releases are not in `GET .../releases` (the deploy history); `GET .../releases/{release}` shows one, with `kind`, `external` and `build_stats`. |
| `GET /v1/shadow/report?since=` | Read scope. `since` is an RFC 3339 timestamp (encode `+` as `%2B`), default 14 days ago. Returns `total` (finished, failed and cancelled shadow builds), `engine` (`finished`, `failed`), `pending`, `skipped_busy` (count), `compared` (engine finished or failed, and the platform reported `finished` or `failed`), `parity` (`count`, `rate`, null when nothing was compared), `median_seconds` (`engine`, `external`) and up to 100 `disagreements` (workload, release, engine and external status, seconds on both sides, the error cut to 300 characters, and `error_class`). Never variable values or logs. |
| `GET .../releases`, `GET .../releases/{release}` | History; the detail carries the build and deploy log (the deploy part is written when the old container is retired, just after the release turns `live`). A release also shows, read-only and when known: `image_digest` (today the local Docker image id, `sha256:...`; later the registry digest), `image_bytes`, `built_node_id`, `attempts` (how often a build claimed it) and `image_purged_at` (the image was removed from the node). Workloads read with `GET` carry `last_deploy_failed: true` (left out otherwise) when the newest normal release that was not cancelled failed. |
| `GET/PUT/PATCH .../env` | `GET` returns names and scopes (`{"keys": [...], "vars": [{"key", "scope"}]}`), never values. `PUT {"vars": {...}}` replaces all variables; `PATCH {"set": {...}, "unset": ["KEY"]}` changes only the named ones and answers like `GET`. A value is a string (a runtime variable) or `{"value": "...", "scope": "runtime" \| "build" \| "both"}`. Runtime variables reach the container at the next deploy or restart; **build variables** at the next build. Values are stored in clear text in Postgres (see [schema.md](schema.md)). |
| Build variables | A `build` or `both` variable is given to the build as a BuildKit **secret**, never as image environment, never on a command line, and masked as `***` in the build log (values shorter than four characters are not masked). Dockerfile builds see them as environment variables in every `RUN`, as on Coolify: the engine builds a copy of the Dockerfile that has `--mount=type=secret,id=NAME,env=NAME` on each `RUN` (the repository is not changed), and inside `RUN` the variable wins over an `ARG` or `ENV` of the same name. A `RUN` that already mounts that name is left as it is. If the Dockerfile itself declares `ARG NAME`, the value is also passed as a build argument and therefore **lands in image history**, as with Docker and Coolify (not for names that would steer the Docker client, such as `*_PROXY`). The copy needs the Dockerfile frontend 1.10 or newer: with an older or unknown `# syntax=` line, or a file the engine cannot follow, the original is built, the log says the variables were not added, and `RUN --mount=type=secret,id=NAME` (the value is at `/run/secrets/NAME`) still works. Compose builds get no build variables. Railpack builds see them as environment variables in every build step, and `RAILPACK_*` names configure Railpack itself. Names such as `PATH`, `HOME`, `DOCKER_*`, `BUILDKIT_*`, `BUILDX_*`, `ENGINE_*` and `GIT_*` are refused for build variables (they would change how the build tools run). A changed value busts the build cache (of a rewritten Dockerfile through an `ENGINE_SECRETS_HASH` argument, an HMAC with the engine's key). Restart and rollback reuse an image and do not build. |
| `GET .../tasks`, `PUT/DELETE .../tasks/{name}` | Scheduled tasks. Read scope to list, `write` to change. See [Scheduled tasks](#scheduled-tasks-and-the-post-deploy-command). |
| `GET .../backups`, `POST .../backups` | Backups of a managed database, or of the volumes of a single-container workload (`engine` is then `volumes`; 400 for Compose and for a workload with neither): `{schedule, backups, restores}`, newest first, at most 100 each (read; a deleted workload still answers; a backup with a copy in the bucket has `copy`), and back up now (`write`, 202; 409 while one is open or a database is stopped). |
| `PUT/DELETE .../backups/schedule` | `{"cron": "0 3 * * *", "keep": 7, "enabled": true}`, UTC (`write`). Deleting it removes no backup. |
| `POST .../backups/{backup}/restore` | `{"id": "new-id"}`: creates a new database and restores into it (`write`, 202 with `restore` and `workload`; 409 when the id is taken or the backup has no file). See [databases.md](databases.md#restoring). For a volume backup `id` is an existing stopped workload with volumes of the same names (404 unknown, 400 a volume is missing or it is a database, 409 running or a target before; a runtime token only `dv-*`); non-empty volumes fail the restore. See [volume backups](databases.md#volume-backups). |
| `POST .../databases/{database}/move` | `{"to": "new-id"}` on an application: its link now names a database restored from `{database}` (`write`; 409 when it is not one). |
| `POST .../tasks/{name}/run`, `GET .../tasks/{name}/runs?limit=` | Run now (`deploy` scope, 202 with the queued run) and the run history, newest first (read). |
| `GET .../parts`, `POST .../parts/{service}/{start\|stop\|restart}` | The parts of a Compose workload (read) and one part's button (`deploy`). See [Parts](#parts-of-a-compose-workload). |
| `GET .../volumes`, `.../volumes/{volume}/files?path=`, `.../volumes/{volume}/file?path=` | Size and place of each volume (read); one directory and one file (`admin`). See [Volumes](#volumes). |
| `GET /v1/registries`, `PUT/DELETE /v1/registries/{host}`, `POST /v1/registries/{host}/test` | Logins for private image registries, `admin` only. See [Private registries](#private-registries). |
| `GET .../logs?tail=&follow=` | Container output as text, or server-sent events with `follow=true`. 503 "not available" when the API process has no access to Docker (the demo install runs it without the docker group, which is root-equivalent; logs would then have to come through the controller, not built yet). |

| `GET/POST /v1/tokens`, `DELETE /v1/tokens/{id}` | Admin. `POST {"name", "scopes", "expires_in_days"?}` (1 to 3650; absent: no expiry; an expired token is answered 401) returns the token **once** (`enk_` plus 64 hex characters; only its SHA-256 is stored). `GET` lists names, scopes, creator, last use and revocation, never the token. `DELETE` revokes at once; the row stays so the audit log stays attributable. |
| `GET /v1/audit?workload=&limit=` | Admin. Newest first: time, actor, method, path, status, workload. |

**Spec fields for git apps (slice 1).** All optional and additive; `deny_unknown_fields` stays, and
they live in the existing `source` and `spec` JSON, so there is no schema migration.

- `source.base_directory`, `source.dockerfile` (git sources). Coolify's meaning: `base_directory`
  is the build context inside the repository (`/` or unset: the root); `dockerfile` is relative to
  the base directory, and a leading `/` means that directory (`/Dockerfile`). Setting `dockerfile`
  without `spec.strategy` selects the Dockerfile strategy; Railpack builds in the base directory
  too and ignores `dockerfile`. Checked when the workload is written and again on the checked-out
  tree: relative only (a leading `/` is "from the root", never the host's), at most 255 bytes,
  letters, digits and `._@+-/`, no `.`, `..`, empty or `.git` segments, no backslash; after the
  checkout every symbolic link must stay in the tree and the real (canonical) path of the base
  directory and of the Dockerfile must stay under the repository, else the build fails before
  Docker runs.
- `spec.publish_directory`, `spec.spa` (**static sites**, Coolify's static build pack and "is static"
  switch): the directory, relative to the base directory (`/` is all of it), that a web server
  (Caddy) in the container serves. The path follows the `base_directory` rules; `strategy` must be
  `railpack` or unset (a Dockerfile in the repository is then ignored) and `source.dockerfile` is
  refused. With a `package.json` Railpack installs, runs the `build` script and keeps only that
  directory; without one the directory is served as committed and the build fails if it is missing.
  `spa: true` answers unknown paths with `index.html`; otherwise they answer 404, with `404.html` if
  the site has one. Paths with a segment that starts with a dot (`.git`, `.env`) answer 404, except
  `/.well-known/`. `/a` also serves `a.html`, and a directory
  redirects to its trailing slash and serves its `index.html`. The engine overwrites
  `Caddyfile.template` in the build copy and sets `provider` in `railpack.json`, so a repository's
  own `Caddyfile` is not used. A generator that needs no `package.json` (Hugo, MkDocs) is not built
  this way: use a Dockerfile, or an npm package that ships the generator.
- `spec.install_command`, `spec.build_command`, `spec.start_command` (**custom commands**, as on
  Coolify): each is one line of 1 to 2048 bytes without leading or trailing spaces, NUL or newline.
  In the admin UI they are the three command fields of the settings form.
  - *Install and build* are for Railpack builds. They reach Railpack 0.46.1 as
    `RAILPACK_INSTALL_CMD` and `RAILPACK_BUILD_CMD`: each **replaces** that step's own commands
    (all files are copied in first) and runs with `sh -c` inside the build container; build
    variables are in its environment. Refused (400) for an image source, a database, Compose,
    `strategy: dockerfile` and a `source.dockerfile` without `strategy: railpack`. A Dockerfile
    that is only found in the repository, and a static site without `package.json`, fail the
    build with the reason. PHP: Railpack 0.46.1 names its step `install:composer`, so
    `install_command` does **not** replace `composer install`; it runs as an extra step on an
    image without PHP. A `railpack.json` in the repository wins over all three.
  - Node: Railpack copies `node_modules` into the image. An `install_command` that does not
    create it (not even empty) fails the build with `"/app/node_modules": not found`.
  - *Start* is for Railpack, Dockerfile and image workloads (not databases, Compose or static
    sites). The container is started as `/bin/sh -c "<command>"` **instead of the image's
    `ENTRYPOINT` and `CMD`**, so an entrypoint script of the image does not run. Put `exec` before
    the last program of a compound command so that it receives the stop signal. An image without
    `/bin/sh` cannot start: the release fails with Docker's error and the previous one keeps
    serving (with volumes, it is started again). It takes effect at the next deploy or restart.
    Like every spec field, the **current** value applies to a rollback too, not the value the old
    release ran with. Railpack also gets it at build time (`RAILPACK_START_CMD`), so after
    removing it a Railpack workload keeps running that command until its next deploy (a restart
    or rollback reuses an image).
- `spec.pre_deploy`, `spec.post_deploy` (**deploy commands**): `{"command": "...",
  "timeout_seconds": 300}`, command 1 to 2048 bytes, timeout 1 to 3600 s, run with `/bin/sh -c`.
  A non-zero exit or a timeout fails the release and the previous one keeps serving. The output
  goes to the release log, the command itself does not. Not for Compose.
  `post_deploy` runs in each new container after it is healthy, before traffic moves.
  `pre_deploy` (not for databases) runs before the new container starts (with volumes, before the
  old one is stopped), in a one-off container of the new image with the app's variables, database
  links, limits and user, **without its volumes** (two containers never share one; migrate a file
  database in `post_deploy`) and without a port. The image needs `/bin/sh` and `sleep`. Both run
  on every release, including restart and rollback.
- `spec.www_redirect` (`"www"` or `"non-www"`, unset: both names serve): the edge answers the other
  name with 308 to the same scheme, path and query. Setting it needs both `x` and `www.x` among the
  workload's hosts; if one is removed later the remaining name is simply served. The redirect
  wakes no sleeping app. Not for Compose or databases. Applied at the edge's next routing reload.
- `spec.dockerfile_target`: `docker buildx build --target`, a stage name (a letter, then letters,
  digits, `_.-`, at most 128 bytes). Git sources built with a Dockerfile only; otherwise refused,
  by the API or, when the repository turns out to have no Dockerfile, by the build.
- `spec.tags`: at most 10 different labels of 1 to 32 letters, digits, `-`, `_`, `.`. Shown and
  searched in the admin UI; the engine does nothing else with them.
- `spec.strategy`: `nixpacks` is accepted on input and **stored and shown as `railpack`** (Nixpacks
  apps are built with Railpack).
- `spec.strategy: "compose"` with `spec.compose` (**Docker Compose apps**, contract 13):
  `{"file": "docker-compose.yml", "routes": [{"service": "web", "port": 3000, "hosts": ["app.example.com"]}]}`.
  `file` follows the `source.git.dockerfile` path rules, from the repository root. The workload needs a
  git source, and its own `hosts` and `port` must stay empty (400): a Compose workload is routed only
  through `spec.compose.routes` (at most 20 routes and 20 hosts, one host per owner like any other;
  a service may have several hosts). Not available to the shadow token. Runtime variables of the
  workload are what `${NAME}` in the file reads (the repository's `.env` is not read); they reach a
  container only through the file's own `environment`. The pipeline is described in
  [security-review.md](security-review.md#compose-workloads): the file is resolved by Compose in a
  throwaway sandbox container, validated against an allowlist (anything unknown or dangerous
  fails the release with a message naming the service and the key), turned into an engine-owned
  `engine.compose.json` and only that is run as project `dv-<workload id>`. The engine builds
  `build:` services itself with the Dockerfile strategy (so `--build` is never run by Compose),
  pulls the other images and pins them to their digest; the pinned file, its hash and the image
  references are stored on the release (`releases.compose`). `deploy`, `restart` and `rollback` work
  as for other workloads (restart and rollback run the stored file again, nothing is built; a
  rollback needs the old checkout, which is kept for the newest `ENGINE_KEEP_IMAGES` releases and
  the live one). `stop` is `compose stop`, `start` is `compose start`. **Not blue/green:** a deploy
  runs `up -d --wait --remove-orphans` in place and moves the routes only after it succeeds; a
  failed `up` can leave a partly updated stack, and the remedy is a rollback. Services share one
  engine-owned bridge network per project (a /27 from `ENGINE_COMPOSE_POOL`, default
  `10.250.0.0/16`); only routed services also join the `engine` edge network. Volumes are named
  and prefixed by the project; bind mounts are allowed only inside the checkout. `DELETE
  /v1/workloads/{id}` takes the project down and **keeps its volumes**; `?purge=true` removes them
  too. `GET .../logs?service=<name>` reads one service (required for Compose workloads). `spec.client_ip_mode: "transparent"` is refused for Compose
  workloads (400) for now; `header` applies. `spec.edge.noindex_hosts` may name route hosts.
- `spec.compose.text` (**services without a repository**, contract 25): the Compose file itself, 1 to
  65536 bytes, instead of a git source: `{"strategy": "compose", "compose": {"text": "services: ...",
  "routes": [...]}}`. The workload has no `source` (400 with one) and `file` cannot be given with it.
  The text passes the same sandbox and allowlist as a repository's file, and two things more are
  refused: `build` (name a prebuilt image) and bind mounts (use a named volume or a file, below).
  Creating such a workload, changing its spec or source and turning another workload into one need
  the `admin` scope, so runtime tokens and the private listener cannot (403); `deploy`, `restart`,
  `stop`, `start`, `rollback` and the variables follow the ordinary scopes. `deploy` takes no `ref`,
  `git_token` or `image`. A changed text runs at the next deploy; the release keeps the text it was
  built from (`releases.compose`), and a rollback runs that one again. `GET` returns the text to every
  token that can read the workload: put passwords in variables and write `${NAME}`.
- `GET/PUT/DELETE /v1/workloads/{id}/files` (contract 25): small files mounted read-only into the
  services of a workload with `spec.compose.text` (400 for any other). `PUT {"service", "path",
  "content"}` adds one or replaces the one at that place and answers with the list; `DELETE
  ?service=<name>&path=<path>` removes one; both need `admin`. `GET` (`read`) lists `service`, `path`
  and `bytes`. `GET .../files/content?service=<name>&path=<path>` (`admin`, `Cache-Control: no-store`)
  returns one with its `content`; each such read is an audit row. The content is sealed like a
  variable and never logged. At most 10 files,
  64 KiB each and 256 KiB together, text only. `path` is absolute and follows the rules of
  `spec.volumes` (nothing in `/proc`, `/sys`, `/dev`, `/etc`, `/run`, `/var/run`; no `:`) and has no
  `$`. A file for a service the text does not have, or on top of one of its mounts, fails the release.
  Changes run at the next deploy. A restart, stop and start, a recovery and a rollback use the files
  of the release they run.
- `spec.health.retries` (0 to 100, default 0 = only the timeout ends the wait) and
  `spec.health.start_period_secs` (0 to 600, default 0). The start period is added to
  `timeout_seconds`; probes that fail during it are not counted; a probe that succeeds in it makes
  the container healthy. After it, `retries` failed probes in a row fail the deploy early (the old
  release keeps serving).
- `spec.build.memory_mb` (256 to 65536) and `spec.build.cpus` (0.1 to 64): limits of this
  workload's builds. BuildKit has no per-build limit, so the build runs on a `docker-container`
  buildx builder named `engine-build-<MiB>m-<millicpus>c`, created on first use with
  `--driver-opt memory=...,cpu-period=100000,cpu-quota=...` and reused afterwards (its cache
  survives, separate from the default builder's). Unset: `ENGINE_BUILD_MEMORY_MB` and
  `ENGINE_BUILD_CPUS` of the controller, and when those are unset too, the configured
  `ENGINE_BUILDER` (or Docker's own BuildKit) as before.
- `spec.edge.noindex`: the edge adds `X-Robots-Tag: noindex, nofollow` to every response of the
  workload's hosts (also the 401 of the basic authentication). `spec.edge.noindex_hosts` (list of
  hosts, default empty, left out of the answer when empty, at most 50): the same header on these
  hosts only, so a default `*.apps` name can be hidden while a customer's own domain stays
  indexable. Each entry must be a valid host that is one of the workload's `hosts` (400 otherwise;
  a `PATCH` of `hosts` or `spec` is checked against the result). `noindex: true` still covers
  every host. `spec.edge.basic_auth`
  `{"username", "password_hash"}`: Caddy `http_basic` in front of the workload's hosts. Only a
  bcrypt hash is accepted (`$2a$`, `$2b$` or `$2y$`, cost 4 to 14, 60 characters; a plain password
  is a 400 and is never stored); the user name is 1 to 64 printable characters without space,
  colon, quote or backslash. The hash is part of `spec` and so visible to `read` tokens: it is a
  hash, but treat it as a secret. Other hosts and workloads get none of it, and a route whose edge
  options cannot be read is not served at all (it never falls back to "no password").
- `spec.edge.maintenance` `{"message"?, "allow"?}` (left out when off): every host answers 503 with
  `Retry-After: 300` and `Cache-Control: no-store` while the container keeps running. A request
  whose `Accept` names `text/html` gets a small page with the message (plain text, at most 300
  characters, escaped), any other the line `Under maintenance.`. `allow`: at most 20 IP addresses
  or CIDR ranges (not `/0`) that still reach the application, matched against the visitor's address
  (`client_ip`, so also behind `ENGINE_TRUSTED_PROXIES`). Webhooks and API clients are refused too.
- `spec.edge.redirects` `[{"from", "to", "status"}]`, at most 50, first match wins: `from` is a path
  or a prefix ending in `/*` (letters, digits and `-_.~!$&'()+,;=:@/`; matched without regard to
  case), `to` a path or an `https://` URL used as it is. When `from` and `to` both end in `/*`, the
  rest of the requested path is carried over, as sent (`/eski/*` to `/yeni/*`: `/eski/a/b` goes to
  `/yeni/a/b`); leading slashes and backslashes of the rest, encoded or not, are dropped, so it
  cannot lead to another site. `to` may end in `/*` only then, and without `?` or `#`. The
  request's query is carried unless `to` has its own. `status` 301, 302, 307 or 308. A set of rules
  in which one leads back to itself (also through `https://<own host>/...`) is a 400.
- `spec.edge.headers` `[{"name", "value"}]`, at most 20: set on every response, over the
  application's own. Names are letters, digits and `-`; refused are `Set-Cookie`, `Server`,
  `Location`, `Content-Type`, `Content-Length`, `Content-Encoding`, `Date`, `Via`, `Alt-Svc`,
  `Retry-After`, `WWW-Authenticate`, `X-Robots-Tag`, the hop-by-hop headers and anything starting
  with `Proxy-`, `Sec-WebSocket-` or `X-Engine-`. Values are 1 to 1024 printable ASCII characters
  without braces (Caddy would expand `{...}`).
- These rules and `basic_auth` reach the edge within seconds (a database trigger announces a change
  of `spec.edge`); no container is restarted. `PATCH` replaces the whole `spec`: a client that
  writes a spec of its own must carry `spec.edge` over, or it removes them.
- When the application does not answer (no upstream, refused, timed out: 502, 503, 504 from the
  edge itself), a browser gets a small page without any detail and other clients one plain line,
  with `Retry-After: 30`. A 5xx the application sends itself passes through unchanged.
- `spec.client_ip_mode`: `"header"` (default) or `"transparent"`; anything else is a 400. In header
  mode the container's peer address is the host and the visitor is in `X-Forwarded-For`, which holds
  the visitor's address only: the edge deletes whatever the client sent (Caddy runs with no trusted
  proxies; Caddy sets no `X-Real-IP` of its own, so a client's passes through). Behind the
  platform's own proxy the operator sets `ENGINE_TRUSTED_PROXIES` (header mode only, see
  [prod-install.md](prod-install.md) step 16): the app then gets exactly `X-Forwarded-For` and
  `X-Real-IP` = the visitor, from any other peer the peer's own address. In `transparent` mode the edge hands the request to a local hop (HAProxy, host network,
  `ENGINE_HOP=true`) that connects to the container **from the visitor's address**, so
  `getpeername`, an nginx `$remote_addr` or a per-IP rate limit see the visitor without reading a
  header. `X-Forwarded-For` and `X-Real-IP` carry the visitor's address too. Limits: IPv4 visitors
  only (an IPv6 or private-network visitor is served through the host's address, with the header
  still right); web traffic only (raw TCP/UDP port slots are not covered); the host step in
  [prod-install.md](prod-install.md) step 19 must be done, and **it fails closed**: while the host
  rules are missing or the hop does not run the current configuration, the transparent workload's
  hosts answer `503` (`Retry-After: 30`) and the edge logs `transparent client IP cannot be
  served`; they are never served in header mode. A workload's routes then point at the container's
  address on the `engine` network instead of its loopback port (visible in `engine.routes`); health
  probes still go to the published loopback port. Changing the mode moves the routes within one
  controller pass, without a new release.
- `spec.cgroup_parent`: the shared resource pool of one customer service, a systemd slice that the
  platform makes on the host with the plan's memory and CPU limit. Only the form
  `deployvera-dv<32 lowercase hex digits>.slice` is accepted (400 otherwise), for every kind of
  workload; each container of a Compose project gets it, and a customer's file still cannot set it.
  `spec.limits` stays the limit of each container, so the containers of one service together get at
  most the pool. Builds do not run in it. A change takes effect at the next deploy or restart.
  Docker makes a slice that does not exist without any limit and says nothing, so before each start
  the controller reads `memory.max` and `cpu.max` in
  `/sys/fs/cgroup/deployvera.slice/<slice>/`. When the slice is missing, has no memory or no CPU
  limit, or Docker does not use the systemd cgroup driver, nothing is started: a release fails with
  the reason and the previous one keeps serving; a stopped or lost container is tried again at every
  pass until the pool is back. Containers that already run are never stopped for it: the controller
  looks once a minute, logs `runs without its shared limit`, and reports the number of such workloads
  as `missing_pools` in its heartbeat (`GET /v1/status`).
- `spec.volumes`: persistent directories, `[{"name": "data", "path": "/var/lib/postgresql"}]`. At
  most 8. `name` is 1 to 32 lowercase letters, digits and hyphens, unique in the workload. `path` is
  an absolute, normalized container directory without `:`: not `/`, not `/proc`, `/sys`, `/dev`, `/etc`,
  `/run`, `/var/run` or anything below them, and not equal to or nested in another volume's path.
  No host paths, drivers or options. Refused (400) together with `spec.compose`. See
  [Volumes](#volumes).
- `spec.vpn_port`: a database's port on the VPN address (20000 to 20999), set only in the admin UI
  ([databases.md](databases.md)). `POST` with it answers 400, `PATCH` with another value 409; leaving
  it out keeps it.
- `spec.database`: `{"engine": "...", "version": "..."}` makes the workload a managed database:
  `postgres` `16`, `18`; `mysql` `8.4`, `9.7`; `mariadb` `11.8`, `12.3`; `mongodb` `8.0`; `redis` `7`,
  `7.2`, `8`; `valkey` `9`. `POST` also takes a write-only `password`. The engine sets image, port,
  user, volumes and health check; `limits.memory_mb` is at least 512 for MySQL and MariaDB and 1024
  for MongoDB, which is also what they get without one. Rules and refusals are in
  [databases.md](databases.md).
- `spec.databases`: `[{"id": "<database workload>", "env": "POSTGRES_URL"}]` gives a workload a
  private path to managed databases; `env` (optional) receives the connection URL at deploy.

### Private repositories and deploy on push

A git source is an `https://` URL or an ssh one, `ssh://git@host[:port]/owner/repo.git`. The short form
`git@host:owner/repo.git` is accepted and stored as the `ssh://` address. An ssh URL has no password and
no character that a shell or ssh could read as an option. Files in Git LFS are not downloaded: the build
sees their pointer files.

All calls are under `/v1/workloads/{id}/git`: `read` scope for `GET`, `write` for the rest. They
answer 409 for a workload without a git source. Whatever stores a secret answers 409 while
`ENGINE_SECRET_KEY_FILE` is not set.

| Call | Behaviour |
|---|---|
| `GET .../git` | `access` (`key` for ssh, `token` for https), `host`, `ready`, `can_store`, `key` (`public_key`, `host_known`, `host_fingerprint`), `token` (`host` only) and `push` (`url`, `enabled`, `paused_at`, `watch_paths`, `last_refused_at`, the last 20 `deliveries`). Never a private key, token or hook secret. |
| `PUT .../git/key` | Makes a new ed25519 key and answers `{"public_key"}`. An earlier key is replaced. |
| `PUT .../git/token` | `{"token"}`, 204. https source only. Kept for the host and port of the current address: after a change to another host it is not used. |
| `DELETE .../git/key`, `.../git/token` | 204, or 404 when there is none. |
| `POST .../git/scan` | Asks the ssh server for its key: `{"host_key", "fingerprint"}`. Stores nothing. |
| `PUT .../git/host-key` | `{"host_key"}`: accept this key and no other from the current host. 409 for github.com, gitlab.com and bitbucket.org, whose keys are built in. Without a confirmed key a build over ssh is refused. |
| `POST .../git/test` | `git ls-remote` with the stored access: `{"default", "branches"}`, at most 500 names. 20 seconds at most; one question to a git server at a time engine-wide, `scan` included (503). git may use 16 MiB per process for it, because it runs inside the memory limit of `engine-api`: a repository with a very long list of branches, tags and pull requests (rust-lang/rust, for example) gets 409 here and still builds. 409 with the reason when the server refuses. |
| `PUT .../git/push` | `{"enabled"?, "watch_paths"?, "paused"?}`, answers `{"secret", "url"}`. `secret` is filled only by the first `enabled: true`. |
| `POST .../git/push/rotate` | A new hook secret, `{"secret", "url"}`. The old one stops working at once. |

The one-off `git_token` of a deploy still works and wins over stored access.

**The hook.** `POST /hooks/{workload}` is served only on `ENGINE_HOOK_LISTEN` (a private address, off when
unset; `ENGINE_HOOK_URL` must be set with it). It accepts `X-Hub-Signature-256` (GitHub, Gitea,
Forgejo), `X-Gitea-Signature`, `X-Forgejo-Signature`, or GitLab's `X-Gitlab-Token` ("Secret token"; the
"signing token" GitLab makes itself is not supported). An unknown workload, one that is switched off
and a wrong signature all get 401 `refused`, and so does a workload whose stored secret does not open
(the reason is in the log of `engine-api`). Limits:

- 1 MiB body (413) and 5 seconds to send it (408); 6 MiB of bodies in memory at once for unknown
  addresses and 6 MiB for known ones (429).
- Two calls of one address in progress; more of them wait up to 5 seconds, then get 429.
- 30 calls a minute per address without a right signature, 3000 for all addresses together (429). A right
  signature does not count. An address that signed rightly in the last 24 hours (a forge's) leaves these
  two limits: it has its own places and memory, and its wrong signatures count per workload, 30 a minute
  for one and at most 300 different workloads. So neither calls from other addresses nor somebody else's
  webhook at the same forge use up what a real push needs. The engine forgets these addresses at a
  restart. A whole IPv6 `/64` counts as one address.
- 30 accepted pushes a minute per workload (429).
- A call without any signature header gets its 401 before the body is read and counts nowhere.

"Address" is what the edge reports. Behind another proxy that is the proxy itself until
`ENGINE_TRUSTED_PROXIES` is set, and then everyone shares one limit
([prod-install.md](prod-install.md), step 23). A push with a payload above 1 MiB has to be deployed by hand.

The answer is `{"result"}`, 202 for `deployed` and `preview` and 200 otherwise (400 for `not_json`):

| `result` | Meaning |
|---|---|
| `deployed` | A build of the branch's newest commit is queued; an older queued release is replaced as with any deploy. |
| `duplicate` | A delivery with this id or the same body was deployed before. One that deployed nothing (`paused`, `stopped`, ...) is judged again when the forge sends it again. |
| `other_branch`, `tag`, `deleted`, `ping`, `other_event` | Not a push to the workload's branch (`source.ref`, or the default branch the payload names). |
| `skip_marker` | The newest commit's message has `[skip ci]` or `[ci skip]`. |
| `watch_paths` | No changed file matches `watch_paths`. |
| `preview...` | An event about a pull request, see [below](#previews-of-pull-requests). |
| `paused`, `stopped`, `no_git` | A rollback holds pushes back; the workload has 0 replicas; it no longer has a git source. |

`watch_paths` holds at most 20 patterns of 100 characters, relative to the repository root. `*` and `?` stay
inside a name, `**` crosses directories, and a directory covers what is in it. When the payload may not
name every changed file (new branch, force push, more commits than listed, more than 2000 files) the push
is deployed. GitLab and Gitea do not mark a force push, so there only the files of the listed commits
count.

A rollback sets `paused_at`; `{"paused": false}` ends it, and so does switching deploy on push off and on.
The last 200 deliveries per workload are kept. Deployed pushes are in the audit log as `push-hook`.

### Previews of pull requests

An open pull request (GitLab: merge request) can get a temporary copy of the workload at
`<number>-<workload>.<ENGINE_PREVIEW_DOMAIN>`. It is off until three things are set: `ENGINE_PREVIEW_DOMAIN`
([prod-install.md](prod-install.md), step 24), deploy on push for the workload, and the switch below. Only
git workloads of the engine itself have previews: not `dv-*`, `cf-*`, `shadow-*`, databases or Compose.

| Call | What it does |
|---|---|
| `GET .../previews` | `enabled`, `missing` (the first thing that is not set up, or null), `domain`, `limits` (`per_workload`, `total`), `previews` (`number`, `title`, `state`, `reason`, `commit`, `pushed_at`, `workload`, `host`, `release`) and `vars` (`key` and `scope`, never a value). `title` is text by whoever opened the pull request. |
| `PUT .../previews` | `{"enabled": true}` or `false`. Off deletes the previews that exist. 409 says what is missing. |
| `DELETE .../previews/{number}` | Deletes one preview. Later pushes do not bring it back, closing and reopening the pull request does. |
| `PUT .../previews/env/{key}` | `{"value", "scope"?}`, a variable for the previews (scope `runtime`, `build` or `both`), at most 50. 409 without `ENGINE_SECRET_KEY_FILE`. Used from a preview's next push on. |
| `DELETE .../previews/env/{key}` | Removes it. |

The events come to the same address with the same signature, limits and delivery check as pushes. GitHub
([`pull_request`](https://docs.github.com/en/webhooks/webhook-events-and-payloads#pull_request)) and Gitea
([payload](https://github.com/go-gitea/gitea/blob/main/modules/structs/hook.go)): `opened`, `reopened`,
`synchronize` (Gitea: `synchronized`), `closed`. GitLab
([merge request events](https://docs.gitlab.com/user/project/integrations/webhook_events/#merge-request-events)):
`open`, `reopen`, `update` with new commits, `close`, `merge`.

| `result` | Meaning |
|---|---|
| `preview` | A build of the event's exact commit is queued for the preview. |
| `preview_closed` | The pull request is closed or merged; its preview is deleted. |
| `preview_fork` | The code is in another repository or in one that no longer exists, or on no branch (a Gitea or Forgejo pull request made with `refs/for/`). Never built. |
| `preview_off` | The switch is off, or the workload cannot have previews. |
| `preview_refused` | No room or no address; `reason` of the preview: `limit_workload` (3 open), `limit_total` (10 open on the engine), `node_full`, `host_taken` (this also ends an open preview whose new name is taken). The next push asks again. |
| `preview_stale` | Older than what is known (the forge's `updated_at`), or about a closed or removed one. |

A preview is a workload named `pull-preview-<n>`. Nobody can create such a name, and every call that would
change one is refused with 403, whatever the token. `GET /v1/workloads` and the counters leave previews
out; `GET /v1/workloads/{id}` and its releases and logs work. It takes over the source, port, health check,
build and start settings, `read_only`, `user` and the password in front of the site. It does not get the workload's variables,
databases, volumes, tasks, deploy commands, custom headers or tags. Memory and CPU are the workload's
own, at most 512 MB and 0.5; `X-Robots-Tag: noindex` is always sent. Watch paths, `[skip ci]`, a paused
deploy on push and a stopped workload do not hold previews back.

With deploy on push off the engine hears of no event: previews that are open then stay until the 7 days
are over or somebody deletes them. A preview ends when its pull request closes, when the switch goes off, when the workload is deleted, and
after 7 days without a push. Its build waits while a deploy is queued, and a running one is stopped and
queued again when a deploy waits for a build slot.

### Scheduled tasks and the post-deploy command

**Post-deploy.** `spec.post_deploy` is `{"command": "...", "timeout_seconds": 300}` (command 1 to
2048 bytes, timeout 1 to 3600, default 300; refused with `spec.compose`). After a new container
passes its health check and before it gets traffic, the engine runs the command once inside it
with `/bin/sh -c`, as the container's user and within its limits. Its output goes into the release
log. A non-zero exit, a timeout or a container that stops fails the release, and the old container
keeps serving. It runs for every new release (deploy, restart, rollback), so it must be safe to
run twice. A workload with volumes has no second container: the old one is stopped first, as at
any deploy, and is started again when the command fails; what the command already changed in the
data stays changed.

**Tasks.** `PUT .../tasks/{name}` creates or replaces
`{"cron": "0 3 * * *", "command": "...", "timeout_seconds": 300, "enabled": true}`. The name
follows the rule of workload ids; at most 20 tasks per workload. A Compose workload's task also needs
`"service"`, a service of the live release's file (400 otherwise; before the first good deploy only
the form of the name is checked); other workloads must not send it. Without `cron` (or with an
empty one) the task is a **saved command**: it runs only through `POST .../run`, and its output and
history are kept like any run's. `cron`
has five fields in UTC (minute, hour, day of month, month, day of week with 0 or 7 as Sunday),
each `*`, a number, a range, a step (`*/15`, `10-40/10`) or a list; no names. When both day
fields are restricted, either one matching is enough. The smallest interval is one minute.

The controller runs the command with `docker exec` in the running container of the current
release. A tick is claimed by one statement, so two controllers or a restart do not run it twice.
Ticks missed while the controller was down are not replayed. A task has at most one queued or
running run: a tick that falls in a running one is dropped, and "run now" answers 409. A stopped
workload gets no runs (409 for "run now"), neither does a sleeping one on schedule; "run now" on a
sleeping workload ends `failed` with `no running container`. A node runs 4 tasks at once, the rest
wait as `queued`.

A run has `id`, `task`, `trigger` (`schedule` or `manual`), `status` (`queued`, `running`,
`succeeded`, `failed`), `requested_at`, `started_at`, `finished_at`, `exit_code`, `output` (the
last 16 KiB of stdout and stderr) and `error`. The 20 newest runs of a task are kept. On a timeout
the command's processes are killed. A deploy or stop during a run ends it with the container; a
controller restart ends it `failed` and kills what was left of it. Output is stored as printed:
a command that prints a secret shows it to every `read` token.

### Parts of a Compose workload

`GET .../parts` (contract 32) lists one entry per container of the newest release: `service`, `image`,
`release`, `state` (Docker's word, or `absent` for a service of the live release without a container),
`health`, `started_at`, `finished_at`, `exit_code` and `restarts` (by Docker's restart policy). 400 for
a workload that is not Compose.

`POST .../parts/{service}/{start|stop|restart}` answers 204 when Docker is done. Stop and restart give
the container 10 s to end by itself. The other parts keep running, and the routes follow within a pass.
409 while a release is `deploying`, for start and restart of a stopped workload, or with Docker's
reason; 404 for a part that has no container. A stopped part starts again at the next deploy, and
when every part is stopped the controller starts the stack again: use `POST .../stop` for that.

The API has no access to Docker. It writes a row into `engine.node_requests`, the controller answers,
and the API waits: 6 s for parts, 15 s for volumes, 30 s for an action. 503 says whether
nothing was done or the outcome is unknown. At most 20 requests wait at once. `GET .../logs?service=`
goes the same way when the API cannot reach Docker (the last lines only; `follow=true` stays 503).

### Private registries

`PUT /v1/registries/{host}` takes `{"username", "password", "for_customers": false}` and adds or
replaces the login of one host (`ghcr.io`, `registry.example.com:5000`, `docker.io` for Docker Hub).
At most 20. The password is stored only encrypted: 409 without `ENGINE_SECRET_KEY_FILE`. It is
never returned. `POST .../test` signs in with the stored login: 204, or 409 with the registry's answer.
The host may be `localhost` or a private address, for a registry of your own, so the test tells an
`admin` token whether something answers there. No other scope can store or test a login.

The controller uses the login for the images of workloads, for the images of a Compose file and for
`FROM` lines. A change counts from the next deploy. **`for_customers` is off by default**, because
whoever writes a customer's Dockerfile could use every private image the login opens. Workloads of
customers are those whose id starts with `dv-` (the platform), `cf-` (copied from Coolify) or
`shadow-` (trial builds). For them the registry is asked again without a login, even when the image
is already on the node, unless it is the image their live release runs. That goes on after the login
is deleted: its host is remembered, the user name and password are not. A login that cannot be
decrypted is logged and left out.

### Volumes

Each entry of `spec.volumes` is a Docker named volume, `engine_<workload>_<name>`, labelled
`engine.workload=<id>` and `engine.uid=<uid>`. `uid` is given to each workload by the database,
never changes, is never reused and is not part of any API body. The controller mounts no volume
whose two labels do not match.

- **Looking at them** (contract 32). `GET .../volumes` returns `name`, `places` (`service: path` in a
  Compose workload), `bytes` (`null` when `du` needs more than 8 s) and `last_backup`. Volumes of a
  Compose workload are listed too, as `dv-<id>_<name>` in Docker; they have no backups. With `admin`,
  `.../volumes/{volume}/files?path=` lists at most 500 entries of one directory (`more` says there
  were more) and `.../file?path=` returns one file of at most 5 MiB as an attachment, with an audit
  row; two downloads run at once, a third gets 503. `path` is relative, without `.` or `..`; links are never followed (409), and nothing can be
  written. One volume is read at a time.
- **The name is the data.** Changing `path` keeps it. Renaming a volume mounts a new, empty one;
  the old one stays on the node. Because `PATCH` replaces `spec`, a `spec` without `volumes`
  detaches them at the next deploy (nothing is deleted; sending the same name brings it back).
- **Nothing deletes a volume**: not a deploy, stop, sleep, cleanup or restart, and not deleting the
  workload (the controller logs the kept names). There is no endpoint for it; an operator uses
  `docker volume rm`.
- **`DELETE` is final.** The 7-day trash is only for deletes made in the admin UI
  ([admin-ui.md](admin-ui.md)). The platform deletes for its customers, and their variables must not
  stay behind; it also does not expect a workload to come back.
- **A reused id gets none of it.** A new workload with a deleted workload's id and the same volume
  name has another `uid`: its deploy fails before any container is touched ("belongs to an earlier
  workload"). An operator decides: remove the volume, rename it in `spec.volumes`, or copy the
  data. The engine never relabels or removes a volume.
- **Deploys have downtime.** Deploy, restart and rollback stop the running container (SIGTERM, then
  `drain_seconds`, at least 10 s, before SIGKILL) and then start the new one; two containers never
  have the volume at once. The app is unreachable until the new one passes its health check. If it
  does not, it is removed, the old container is started again and the release is `failed`. What
  the failed release wrote to the volume (a migration, say) stays written.
- **Ownership.** On first use of an empty volume Docker copies the image's content and owner of
  that directory; the engine never changes owners. An image that runs as a non-root user must
  create the directory in the image and `chown` it to that user. A directory the image does not
  have starts owned by root. Containers keep only the capabilities listed in
  [security-review.md](security-review.md). `read_only` does not affect volumes.
- **Cover every data directory.** When the image declares a `VOLUME` that no `spec.volumes` path
  contains, the release log warns: Docker gives it a new anonymous volume on every deploy. For
  `postgres:18` mount `/var/lib/postgresql` (not `.../data`), for `redis:8` `/data`.
- **Official database images** (run directly with the engine's container settings, 2026-12-22):
  `postgres:18` keeps its data with the default user or `spec.user: "999:999"`. `redis:8` needs
  `spec.user: "999:1000"`: started as root, its entrypoint fails at `setpriv` for lack of
  `CAP_SETPCAP`, which the engine does not grant. With `read_only`, `postgres:18` does not start (it cannot write
  `/var/run/postgresql`). Redis keeps what it had saved to disk; after a kill,
  writes since the last snapshot are lost unless the app turns on `appendonly`.
- The health check is an HTTP request, so a server that does not speak HTTP (a database) cannot go
  live through this API yet.
- Volumes live on one node. The API cannot set or change `node_id`, so a workload cannot be moved
  away from its data.

**Scopes.** `read` (every `GET` except tokens and audit), `deploy` (deploy, restart, rollback,
stop, start, cancel a build, queue a shadow build), `write` (create, change, delete workloads; replace environment variables), `admin`
(tokens, audit, and everything else). They are independent except that `admin` includes all; a
token for the panel's API would carry `read`, `deploy` and `write`, not `admin`.

**The `shadow` scope** is for the platform's shadow-build token and must be the token's only scope
(creating a token that combines it with another scope answers 400). It replaces the table above
with an allow-list; anything else answers 403 (`application/problem+json`, audited like every
refusal): `POST /v1/workloads` (body must have an `id` starting `shadow-`, `replicas` exactly 0,
no `hosts`, and a git `source` with an https URL; 403 otherwise), `GET`, `PATCH` (only `source`, git with
an https URL, and `spec`) and `DELETE` of `/v1/workloads/{id}`, `GET .../releases` and
`.../releases/{release}`, `POST .../shadow-builds`, `GET /v1/shadow/report` and `GET /v1/info`. The
workload in the path must be a *shadow workload*: id starting `shadow-`, `replicas` 0, no hosts and
an https git source (no schema marker: the condition is checked on every request, so a workload an
administrator gives a host or a replica leaves the token's reach at once; treat the `shadow-`
prefix as reserved). No environment, logs, deploy, start, restart, rollback, token, audit or
non-shadow workload access, not even reading. The report is the one exception to "own workloads
only": it covers every shadow build engine-wide (see `security-review.md`).

**Private listener.** `ENGINE_API_PRIVATE_LISTEN` (optional, a loopback or private address such as
the Docker bridge gateway `10.0.1.1:18080`) serves the same API on a second socket for callers in
containers. Requests arriving there are accepted for two kinds of token. A `shadow`-only token
works as described above. A **runtime token** (at least one of `read`, `deploy`, `write`, and no
`admin` or `shadow`) works under the usual scope table but only on workloads whose id starts with
`dv-` (the DeployVera API's naming, `dv-` plus 12 hex): every route that names another workload
(`demo-*`, `shadow-*`, `cf-*`, platform ones; existing or not) answers 403, `GET /v1/workloads`
lists `dv-*` workloads only, `POST /v1/workloads` with another id is 403, and
`GET /v1/shadow/report` is 403. Tokens and audit stay admin-only (403). Every other token,
`ENGINE_API_TOKEN` included, gets 403 on this listener. `ENGINE_API_LISTEN` is unchanged and keeps
serving every token exactly as before (a runtime token there is an ordinary scoped token). Refused
calls are audited like any other. A host firewall must limit who reaches the private address ([operations.md](operations.md),
section 12). The token in
`ENGINE_API_TOKEN` is the bootstrap administrator (actor `bootstrap`): use it to create the first
scoped tokens, then keep it as a break-glass key.

**Audit.** Every state-changing call and every refused one (403) is recorded with who, what path
and the status. Request bodies are never stored, so environment values cannot end up there; failed
authentication is not stored (it would let anyone fill the table), only printed. If the audit row
cannot be written the call still completes and the failure is printed. There is no retention job
yet; the table grows by one small row per write.

Errors are `application/problem+json`. Status is read as `generation` against
`observed_generation` plus the latest release; the API never talks to the controller.

Not implemented yet: token expiry, `Idempotency-Key`, `If-Match`, pagination cursors, events,
metrics, domains and volumes as separate resources, move, backups, exec, OpenAPI document.

## Endpoints

| Area | Method and path | Purpose |
|---|---|---|
| Nodes | `GET /v1/nodes`, `GET /v1/nodes/{id}` | Fleet list; capacity, free RAM, load, instance count, agent heartbeat |
| | `POST /v1/nodes`, `PATCH /v1/nodes/{id}` | Register, label, change address |
| | `POST /v1/nodes/{id}/drain`, `POST /v1/nodes/{id}/undrain` | Maintenance: stop placing, move workloads away; progress via SSE |
| Workloads | `GET/POST /v1/workloads`, `GET/PATCH/DELETE /v1/workloads/{id}` | Apps and databases: image or source, replicas, port, hosts, placement, limits, health check, restart policy |
| | `POST /v1/workloads/{id}/deploy` | New release from an image digest or a source ref (build first) |
| | `POST /v1/workloads/{id}/restart`, `/stop`, `/start` | Lifecycle |
| | `POST /v1/workloads/{id}/rollback` | Back to a previous release (`release_id`); image is already on the node when still retained |
| | `POST /v1/workloads/{id}/move` | Live move to another node (`node_id`); health-gated switch, old copy stopped afterwards |
| | `GET /v1/workloads/{id}/instances` | Containers per node with state, exit code, health |
| Observability | `GET /v1/workloads/{id}/logs?follow=1&since=&tail=` | Log stream (SSE), merged across instances |
| | `GET /v1/workloads/{id}/events` | Deploys, restarts, OOM kills, health changes (SSE or paged) |
| | `GET /v1/workloads/{id}/metrics` | CPU, memory, restarts over a window |
| | `GET /v1/events` | Fleet-wide event stream for a dashboard |
| Configuration | `GET/PUT/PATCH /v1/workloads/{id}/env` | Environment variables; secret values write-only |
| | `GET/PUT /v1/workloads/{id}/domains` | Hostnames and TLS mode; the controller derives `engine.routes` |
| | `GET/PUT /v1/workloads/{id}/volumes` | Persistent volumes and size limits |
| Releases | `GET /v1/workloads/{id}/releases`, `GET /v1/releases/{id}` | History: image digest, commit, who, when, result |
| | `GET /v1/releases/{id}/build-log`, `POST /v1/releases/{id}/cancel` | Build output (SSE), cancel a running build |
| Data | `GET/POST /v1/workloads/{id}/backups`, `POST .../backups/{id}/restore` | Volume and database backups, restore |
| | `GET/PUT /v1/workloads/{id}/backup-schedule` | Cron-style schedule and retention |
| | `GET/POST /v1/backup-targets` | S3-compatible destinations |
| | `POST /v1/workloads/{id}/promote` | Database replica promotion (used by moves) |
| Access | `GET/POST/DELETE /v1/tokens` | API tokens with scopes |
| | `GET /v1/audit` | Who changed what and when |
| Terminal | `GET /v1/workloads/{id}/exec` (WebSocket) | Shell in an instance; admin scope only, always audited (not built, see [security-review.md](security-review.md)) |
| Meta | `GET /v1/info`, `GET /v1/openapi.json` | Versions, capabilities, schema version |

Webhooks for Git pushes are a separate, minimal endpoint on a listener of its own
([Private repositories and deploy on push](#private-repositories-and-deploy-on-push)); it only creates
a release and has no read access.

## Screens (operator console)

| Screen | Content | Backed by |
|---|---|---|
| Fleet | Nodes with capacity bars, heartbeat, draining badge; drain/undrain | `nodes`, node events |
| Workloads | Searchable list: status, node, image, last release | `workloads`, `instances` |
| Workload / Overview | Status, instances, quick actions (deploy, restart, stop, rollback) | workload, instances |
| Workload / Releases | History with build logs, rollback button | releases |
| Workload / Settings | Source, build options, port, replicas, placement (node pick), restart policy | `PATCH workload` |
| Workload / Environment | Variables, secret toggles, bulk edit | `env` |
| Workload / Domains | Hostnames, certificate status | `domains` |
| Workload / Resources | CPU and memory limits, disk quota, health check | workload spec |
| Workload / Storage and backups | Volumes, schedules, backup list, restore | volumes, backups |
| Workload / Logs | Live and historical logs, filter by instance | SSE |
| Workload / Events | Restarts, OOM kills, health flaps | SSE |
| Workload / Terminal | Shell (admin) | exec |
| Databases | Workloads of kind `database`: engine, size, replicas, promote, backups | same API |
| Backups | Targets, schedules across all workloads, last result | backup endpoints |
| Access | Tokens, audit log | tokens, audit |
| System | Registry, build host, edge status, provider plugins, schema version | `info` |

## Schema additions this needs (contract v2, additive)

`releases`, `events`, `audit_log`, `secrets` (encrypted values; the schema stores references only
today), `volumes`, `domains`, `backup_targets`, `backups`, `tokens`. Each is a new numbered SQL
file, written by the API or the controller as documented in [schema.md](schema.md); none changes an
existing table.
