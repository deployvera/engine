# Managed databases

The engine runs Postgres, Redis and Valkey as workloads of its own, so that databases can move off
Coolify. Slices 1 (the databases) and 2 (links from applications) are built. Slices 3 to 7 are the
design and are not built; "not verified" marks what nobody has run.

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

## Next slices

| # | Slice | Proving tests | Needs from the server |
|---|---|---|---|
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
- Redis 7, 7.2 and 8, Valkey 9 (production has `valkey:9-alpine`, `redis:7-alpine`, `redis:7.2`
  and `redis:7.2-alpine`; the Debian `redis:7.2` one moves to the alpine image, not rehearsed).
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
