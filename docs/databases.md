# Managed databases

The engine runs Postgres and Redis as workloads of its own, so that databases can move off
Coolify. Slice 1 is built. Slices 2 to 7 are the design and are not built; "not verified" marks
what nobody has run.

## What slice 1 does

A database is a workload with `spec.database`:

```json
{"id": "shop-db", "password": "…", "spec": {"database": {"engine": "postgres", "version": "18"},
 "limits": {"memory_mb": 1024}}}
```

| | Postgres 16 | Postgres 18 | Redis 8 |
|---|---|---|---|
| Image | `postgres:16-alpine` | `postgres:18-alpine` | `redis:8-alpine` |
| User (`uid:gid`) | `70:70` | `70:70` | `999:1000` |
| Volume `data` mounted at | `/var/lib/postgresql/data` | `/var/lib/postgresql` | `/data` |
| Port | 5432 | 5432 | 6379 |
| Health command in the container | `pg_isready -h 127.0.0.1` | the same | `redis-cli ping` answers `PONG` |

The two Postgres paths differ because the images do (`PGDATA` and `VOLUME`): mounted at
`/var/lib/postgresql`, 16 would keep its data in an anonymous volume and lose it at the next deploy.

The engine also sets `/dev/shm` to 256 MB, a start timeout of at least 300 s and a stop grace of at
least 60 s. Redis runs with `appendonly yes` and `maxmemory` at 70% of the memory limit. It reads
its configuration from stdin, through the image's entrypoint so that the bundled modules load, and
the password is in no process argument. The health check is TCP for Postgres because the server the
image starts for `initdb` listens on the socket only.

- **Set by the client:** id, limits, `password` (optional, write-only, 16 to 128 letters, digits,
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
- The port is published on the host's loopback only, as for every workload. Without it the planner
  would treat the workload as down and redeploy it over and over.
- The `engine` network must have `enable_icc=false`. An existing network without it stops every
  start on it until an operator recreates it.

Nothing can connect to a database yet: apps get a path to it in slice 2.

## Credentials

`POSTGRES_PASSWORD`, `POSTGRES_USER=postgres` and `POSTGRES_DB=postgres`, or `REDIS_PASSWORD`, are
rows of `workload_env`, in clear text (the exception in [schema.md](schema.md), accepted only until
the first customer database, see [security-review.md](security-review.md)). The platform's offsite
script reads these names. The API and the admin UI return names, never values. Container output
copied into a release log has the password blanked.

## Next slices

| # | Slice | Proving tests | Needs from the server |
|---|---|---|---|
| 2 | One internal bridge per database (`db-<id>_default`, a /27 from `ENGINE_COMPOSE_POOL`); apps declare `spec.databases: [{id, env?}]`; the engine builds the URL at deploy and never stores it with the app | Own app connects by name after restarting both; unlinked app fails by name and IP; a transparent app keeps its route | Free range in the pool |
| 3 | Rotation: store the value, restart the database, `ALTER ROLE` over the local socket through stdin with statement logging off, redeploy linked apps | Old password refused; a crash between steps recovers | Nothing |
| 4 | Local dumps (`pg_dump -Fc`, `redis-cli --rdb -`, not verified) daily and on demand to `/var/backups/engine/databases`, newest 7, never the last good one; `/v1/status` fails after 36 h without success | Large dump with flat memory; the free-space floor stops it; a killed dump leaves no "done" row | Backup directory; one healthcheck line; one offsite and one drill run with an engine database |
| 5 | Restore into a new database (`restore_from`), then switch the link | Row counts match; a damaged file fails and leaves the source untouched | Nothing |
| 6 | Volume size (XFS project quota; the production Docker disk is XFS with `prjquota`) and an alert at 80% | A full volume does not affect a neighbour | One manual test volume (the `size` driver option is not verified) |
| 7 | Coolify import, host script, panel changes (Adminer, Redis browser, instant dump) | Rehearsal both ways on a copy | Root script; an explicit go per database |

Slices 1 to 6 come before any customer data. The offsite script (`offsite-backup.sh`, platform) and
the weekly restore drill pick containers by image name, so they should cover engine databases
unchanged (not verified). That script runs with `set -e`: one database that is not ready fails the
whole night.

The engine has no concept of an owner: **the platform must check that app and database belong to
the same service** before linking them. Compose apps cannot link to a managed database at first.

## Decisions

- An app moves together with its databases: it has no private path to a database left on Coolify.
- Postgres 16 and 18 (both are in production), official alpine images only.
- Redis 8 only. Production has one Valkey 9 and three Redis 7 instances: **Valkey needs a decision
  before it can move**, and the Redis 7 ones need a move to 8 (not rehearsed).
- No public databases. None in production is public.
- The panel shows the connection URL from its own encrypted copy; the engine never returns it.
- Redis data moves unless the owner says it is only a cache.
- The plan's disk size is the hard limit of a database (slice 6).

## Moving one database from Coolify (slice 7)

1. Inventory: major, extensions, extra roles and databases, size, which apps use it.
2. Rehearse on a copy and time it, the way back too.
3. Import the app. Name the database `dv-<coolify uuid>`, the hostname the panel hands out today.
4. Announce the window, stop the app and every other client.
5. A root-run host script takes the final dump, registers it and passes the password on stdin.
6. Create the database with `restore_from`; compare row counts, sequences, extensions, key counts.
7. Start the app linked, test one write, switch the domain.
8. Keep the stopped Coolify copy for 30 days.

Way back: before new writes, start the Coolify pair again. After them, dump from the engine into a
new database inside the Coolify container first.
