# Managed databases

The engine runs Postgres, Redis and Valkey as workloads of its own, so that databases can move off
Coolify. The databases, links from applications, and backup and restore are built. The slices under
"Next slices" are the design and are not built; "not verified" marks what nobody has run.

## The database

A database is a workload with `spec.database`:

```json
{"id": "shop-db", "password": "…", "spec": {"database": {"engine": "postgres", "version": "18"},
 "limits": {"memory_mb": 1024}}}
```

| | Postgres 16 | Postgres 18 | Redis 7, 7.2, 8 | Valkey 9 |
|---|---|---|---|---|
| Image | `postgres:16-alpine` | `postgres:18-alpine` | `redis:<version>-alpine` | `valkey/valkey:9-alpine` |
| User (`uid:gid`) | `70:70` | `70:70` | `999:1000` | `999:1000` |
| Volume `data` mounted at | `/var/lib/postgresql/data` | `/var/lib/postgresql` | `/data` | `/data` |
| Port | 5432 | 5432 | 6379 | 6379 |
| Health command in the container | `pg_isready -h 127.0.0.1` | the same | `redis-cli ping` answers `PONG` | `valkey-cli ping` |

These are the families production runs. No MySQL, MariaDB or MongoDB. Valkey takes the same
`REDIS_PASSWORD` and `redis://` URL.

The two Postgres paths differ because the images do (`PGDATA` and `VOLUME`): mounted at
`/var/lib/postgresql`, 16 would keep its data in an anonymous volume and lose it at the next deploy.

The engine also sets `/dev/shm` to 256 MB, a start timeout of at least 300 s and a stop grace of at
least 60 s. Redis runs with `appendonly yes` and `maxmemory` at 70% of the memory limit. It reads
its configuration from stdin, through the image's entrypoint so that the bundled modules load, and
the password is in no process argument. The health check is TCP for Postgres because the server the
image starts for `initdb` listens on the socket only.

- **Set by the client:** id, limits, `cgroup_parent`, `password` (optional, write-only, 16 to 128 letters, digits,
  `-_.~`; generated when left out).
- **Refused (400):** hosts, another port or source, `strategy`, `compose`, `edge`,
  `client_ip_mode: transparent`, `read_only`, other `user` or `volumes`.
- **Refused (409):** adding, removing or changing `spec.database` (a new major is a new database and
  a restore), `PUT .../env`, and `image` on deploy.
- A database never sleeps.
- **Versions:** a deploy of the major's tag pulls it again and records the digest it resolved to,
  in the release and as the live image. Restart, rollback, start and crash recovery use that digest.
- **Deploys have downtime:** the same stop-then-start as any workload with a volume. If the new
  container does not become healthy, the old one is started again.
- No port is published on the host. The planner takes a database's running container as its sign
  of life (an application's is its upstream).
- Postgres starts through a small wrapper: a volume whose first `initdb` was killed is emptied and
  initialized again. Without it the image sees `PG_VERSION`, skips initialization and serves a
  half-made cluster that looks healthy. A marker next to the data directory lasts from before the
  first run until it succeeded, so nothing that ever listened is removed. The engine sets `PGDATA`
  (16: `data/pgdata`; 18: `18/docker` under its mount). A database created by an earlier build of
  slice 1 keeps its 16 files elsewhere; none was ever deployed.
- The `engine` network must have `enable_icc=false`. An existing network without it stops every
  start on it until an operator recreates it.

## Linking an application

```json
{"spec": {"databases": [{"id": "shop-db", "env": "POSTGRES_URL"}]}}
```

- At each deploy the engine sets `env` to `postgresql://postgres:…@shop-db:5432/postgres` (Redis:
  `redis://default:…@shop-cache:6379/0`) in the container's environment. It is not stored with the
  application, builds do not get it, it replaces a stored variable of the same name, and the
  password is blanked in container output copied to the release log. Without `env` only the
  network is opened.
- Each link is its own internal network (`engine-link_<app>_<database>_default`, a /27 from
  `ENGINE_COMPOSE_POOL`) with the two workloads on it. Two applications of one database cannot
  reach each other through it, and nothing else reaches the database. Outgoing traffic still uses
  `engine`.
- **A new link** opens the network at once, on the running containers; the variable arrives with
  the next deploy or restart. **A removed link** is closed at once; the running application still
  has the variable until its next deploy. Deleting either side removes the network.
- **Refused:** linking anything but a managed database, links on a database or a Compose workload,
  more than 8, the same database or variable twice, `PORT` (400); deleting a linked database
  (409, names the applications); a runtime token linking a database not named `dv-*` and a shadow
  token linking anything (403).
- A /16 pool holds 2048 /27 networks, shared with Compose projects.

## Credentials

`POSTGRES_PASSWORD`, `POSTGRES_USER=postgres` and `POSTGRES_DB=postgres`, or `REDIS_PASSWORD`, are
rows of `workload_env`, in clear text (the exception in [schema.md](schema.md), accepted only until
the first customer database, see [security-review.md](security-review.md)). The platform's offsite
script reads these names. The API and the admin UI return names, never values. Container output
copied into a release log has the password blanked.

## Backups

Off until the controller has `ENGINE_DATABASE_BACKUP_DIR` (an absolute path); without it every
backup fails with a text that names the setting.

- **When:** `PUT .../backups/schedule` with a five-field cron in UTC and `keep` (1 to 365, default
  7), or `POST .../backups` for one now. One backup at a time per database, two backups or restores
  at a time on the node, the rest wait. A tick that passed while the controller was down is not
  made up for, and a stopped database is not backed up.
- **What:** Postgres: `pg_dump -Fc` of the database `postgres`, over the local socket. Redis and
  Valkey: `redis-cli --rdb -` with the password in `REDISCLI_AUTH`. Both run in the database's own
  container, so client and server have the same version, and are streamed to the file.
- **When it counts as good:** the command ended with 0, the mark the engine prints after it is at
  the end of the file, and the server's own tool read the whole file (`pg_restore -f /dev/null`,
  `redis-check-rdb`). `pg_restore --list` alone accepts half a file, and a full read still accepts a
  file that lost its last few hundred bytes; hence the mark, which is taken off again. Then the file
  is synced and renamed, and size, sha256 and the number of tables or keys are recorded. Anything
  else is `failed` with a reason, and its file is removed.
- **Where:** `<dir>/<workload id>-<workload uid>/<backup id>.dump` (or `.rdb`), directories `0700`,
  files `0600`. While it is written it is called `.partial`.
- **Disk:** a backup does not start, and one that is running is stopped, when the disk of that
  directory has less free space than `ENGINE_MIN_FREE_GB`.
- **Retention** runs after a good backup, only while there is a schedule. It keeps the newest `keep`
  good files that are on disk with the recorded size, and removes older ones recorded for the same
  database. Nothing else in the directory is touched, and a backup being restored stays.
- **Deleting a database keeps its files and their rows**, and `GET .../backups` still lists them. Only
  an operator removes them, by hand. A later database with the same id has its own directory; the
  older backups are marked `earlier_workload`.
- **Off-site copies are not the engine's.** The server's own backup job has to copy the directory. A
  finished file never changes, and `.partial` files can be skipped.
- **Not in a Postgres backup:** other databases of the same server (named in the backup's `note`),
  roles, and on restore the owners and grants. **Not in a Redis backup:** ACL users.
- The dump and the check run inside the container and count against its memory limit; Redis also forks.
  How much a large database needs is not measured.
- A deploy, restart or stop of the database during a backup makes that backup fail.

A scheduled database whose last backup failed, or whose last good one is older than two intervals,
is listed in `summary.backup_problems` of `/v1/status` and on the status and verification pages. It
does not make `healthy` false. A schedule rarer than about once a month is not checked for age.

## Restoring

`POST /v1/workloads/shop-db/backups/12/restore` with `{"id": "shop-db-2"}`:

1. The engine creates the database `shop-db-2` with the engine, version and limits of the backed up
   one and a new password, and deploys it, in the resource pool that `shop-db` has now (when it is
   deleted: the one it had at the backup). An id that is taken is refused, so nothing is overwritten.
2. When it is live, the controller compares the file with the recorded size and sha256, checks that
   the new database is empty, has its tools read the file, and loads it. Redis and Valkey get the
   dump as the base of their append-only file and are restarted once.
3. It counts tables or keys. Fewer than in the backup is a failure (keys with an expiry may be
   missing). Row counts are not compared.

A failed restore says why and leaves the half-filled new database for the operator to delete. The
source is only ever read. It may be deleted already.

`POST /v1/workloads/shop/databases/shop-db/move` with `{"to": "shop-db-2"}` then points the
application's link at the new database. It is refused unless `shop-db-2` holds a finished restore of
`shop-db`. The network follows at once and the variable with the application's next deploy or
restart, so restart it right away. What was written to the old database after the backup is not in
the new one: stop the application before the backup when nothing may be lost. The old database keeps
running until somebody deletes it.

## Next slices

| # | Slice | Proving tests | Needs from the server |
|---|---|---|---|
| 3 | Password rotation: store the value, restart the database, `ALTER ROLE` over the local socket through stdin with statement logging off, redeploy linked apps | Old password refused; a crash between steps recovers | Nothing |
| 4 | Volume size (XFS project quota; the production Docker disk is XFS with `prjquota`) and an alert at 80% | A full volume does not affect a neighbour | One manual test volume (the `size` driver option is not verified) |
| 5 | Coolify import, host script, panel changes (Adminer, Redis browser, instant dump) | Rehearsal both ways on a copy | Root script; an explicit go per database |

Slices 3 and 4 come before any customer data. The offsite script (`offsite-backup.sh`, platform) and
the weekly restore drill pick containers by image name, so they should cover engine databases
unchanged (not verified). That script runs with `set -e`: one database that is not ready fails the
whole night.

The engine has no concept of an owner: **the platform must check that app and database belong to
the same service** before linking them. Compose apps cannot link to a managed database at first.

## Decisions

- An app moves together with its databases: it has no private path to a database left on Coolify.
- Postgres 16 and 18 (both are in production), official alpine images only.
- Redis 7, 7.2 and 8, Valkey 9 (production has `valkey:9-alpine`, `redis:7-alpine`, `redis:7.2`
  and `redis:7.2-alpine`; the Debian `redis:7.2` one moves to the alpine image, not rehearsed).
- No public databases. None in production is public.
- The panel shows the connection URL from its own encrypted copy; the engine never returns it.
- Redis data moves unless the owner says it is only a cache.
- The plan's disk size is the hard limit of a database (slice 4).

## Moving one database from Coolify (slice 5)

1. Inventory: major, extensions, extra roles and databases, size, which apps use it.
2. Rehearse on a copy and time it, the way back too.
3. Import the app. Name the database `dv-<coolify uuid>`, the hostname the panel hands out today.
4. Announce the window, stop the app and every other client.
5. A root-run host script takes the final dump, registers it and passes the password on stdin.
6. Restore it into the new database (slice 5 has to bring a Coolify dump in; today only the engine's
   own backups can be restored); compare row counts, sequences, extensions, key counts.
7. Start the app linked, test one write, switch the domain.
8. Keep the stopped Coolify copy for 30 days.

Way back: before new writes, start the Coolify pair again. After them, dump from the engine into a
new database inside the Coolify container first.
