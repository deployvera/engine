# Moving data from Coolify to the engine

Three scripts in [ops/move](../ops/move) copy one database or one volume and compare the two sides.
They have run on throwaway containers only (2026-12-22, section 6), never on the production server.
Each real move needs an explicit go ([migration.md](migration.md), section 5).

| Script | Moves | Verbs |
|---|---|---|
| `move-postgres.sh` | One Postgres database into an engine Postgres of the same major | `plan`, `copy`, `verify`, `back` |
| `move-redis.sh` | A Redis 7 or Valkey 9 into an engine Redis 8 | `plan`, `copy`, `verify`, `back` |
| `move-volume.sh` | One Docker volume into another | `plan`, `copy`, `verify` (the way back is a `copy`) |

## 1. Rules

- They run as root on the server and need bash, Docker and `flock`. Copy the four files `lib.sh` and
  `move-*.sh` into one directory.
- `copy` and `back` do nothing without `--write`: they run every check and say so.
- The source is not changed and not deleted. `back` adds a new database next to the old one.
- `copy` ends with a full comparison. Only if both sides are identical does it write the marker
  `<dir>/state/<kind>-<source>-<target>.verified`. A copy that was cut off has no such file.
- A second `copy` after a verified one does nothing. After a run that did not end with `done:`
  add `--wipe-partial`; it empties the target only if this script's own unfinished run filled it. A
  Postgres restore is one transaction, so when it is cut off the target is still empty.
- The scripts refuse connected clients, running containers on a volume, a target that is not empty,
  a target without the engine's labels, and a disk that would end up with less than 5 GB free
  (`MOVE_MIN_FREE_KB`).
- Passwords stay in the containers. An old Redis without a `REDIS_PASSWORD` variable needs
  `--password-file` with a 0600 file.
- `--dir` (default `/var/backups/engine-move`, mode 0700) keeps the Postgres dumps, which are customer
  data. Delete them by hand when the old container goes, and `*.partial` files after a kill. Check
  whether a backup job copies that directory off the server.

Do not deploy, restart or link the target while a copy runs.

## 2. One application with Postgres

`OLD` is the 24-character name of the Coolify database container. The engine database is called
`dv-$OLD`, because that is the hostname the application knows.

```bash
cd /opt/engine-move
OLD=<coolify database uuid>
```

1. Look. This reads only, but counts every row.

   ```bash
   ./move-postgres.sh plan --from "$OLD"
   ```

2. Create the engine database `dv-$OLD` through the API (`spec.database`, engine `postgres`, the same
   major, a memory limit not below today's) and wait until it is healthy. Do not link it yet.

   ```bash
   NEW=$(docker ps --filter "label=engine.workload=dv-$OLD" --format '{{.Names}}'); echo "$NEW"
   ./move-postgres.sh plan --from "$OLD" --to "$NEW"
   ./move-postgres.sh copy --from "$OLD" --to "$NEW"
   ```

   The last command is the dry run. If it lists roles, databases or settings that stay behind, decide
   about each and add `--accept-extras` to every `copy` and `verify` below. An extension that has another version
   on the target counts as a difference; `--accept-extras` leaves the version out.

3. In the announced window stop the application and every other client in Coolify. Leave the old
   database running.

   ```bash
   ./move-postgres.sh copy --from "$OLD" --to "$NEW" --write
   ```

   It must end with `done:`. Any other end means: start the old application again, nothing has
   changed for it.

4. Link the application to `dv-$OLD` in the engine (`spec.databases`, with the variable it reads its
   URL from), deploy it, test one write, switch the domain. The user and the database are both called
   `postgres` now, and the password is the engine's. An application that builds its URL from separate
   variables needs new values.
5. Stop the old database in Coolify, do not delete it. Keep it for 30 days.

**Way back.** Before the first new write: stop the engine application and start the old pair again.
After new writes: stop the engine application, start the old database, then

```bash
./move-postgres.sh back --from "$NEW" --to "$OLD" --new-db back_1
./move-postgres.sh back --from "$NEW" --to "$OLD" --new-db back_1 --write
```

Point the old application at the database `back_1` (same user, same password, another name in the
URL) and start it. A deploy gives the engine container a new name, so read `NEW` again first.

To time a move without stopping anything, use `--allow-clients` and a second engine database that is
deleted afterwards. If somebody wrote meanwhile, that run ends with "not identical".

## 3. One application with a volume

```bash
docker inspect -f '{{range .Mounts}}{{.Type}} {{.Name}} {{.Destination}}{{println}}{{end}}' <old application container>
```

Only mounts of type `volume` can move this way. A `bind` mount (a Coolify file storage) needs a plan
of its own.

1. Import the application and give it `spec.volumes` with the same path, for example
   `[{"name": "data", "path": "/app/uploads"}]`. Keep `replicas` at 0: a container that starts first
   would fill the volume.
2. Read the workload's `uid`. The engine mounts a volume only if it carries it.

   ```bash
   APP=<engine workload id>; FROM=<coolify volume>; TO="engine_${APP}_data"
   APP_UID=$(docker exec engine-postgres psql -U engine -d engine -Atc \
     "select uid from engine.workloads where id = '$APP'")
   ./move-volume.sh plan --from "$FROM" --to "$TO"
   ./move-volume.sh copy --from "$FROM" --to "$TO" --workload "$APP" --uid "$APP_UID"
   ```

   The copy runs in a container of a local Debian image, `postgres:18-trixie` unless
   `MOVE_HELPER_IMAGE` names another. The script never pulls one. If the server has it by digest only, give
   that reference.

3. Stop the application in Coolify, then

   ```bash
   ./move-volume.sh copy --from "$FROM" --to "$TO" --workload "$APP" --uid "$APP_UID" --write
   ```

4. After `done:` set `replicas` to 1, deploy, test an upload, switch the domain. `verify` is only
   meaningful before the application starts.

**Way back.** Before new files: start the old application. After new files: stop the engine
application, copy into a new volume and mount that in Coolify in place of the old one.

```bash
./move-volume.sh copy --from "$TO" --to "${FROM}-back1" --write
```

Compared for every entry: path, type, mode, owner, size, modification time, link target, hard links,
extended attributes (ACLs among them) and the sha256 of the content. Owners are copied as numbers.
An application that runs under another uid in the engine will not be able to write; compare
the owners in `plan` with the user of the image.

## 4. Redis and Valkey

Same order as Postgres: `plan`, engine Redis, stop the clients, `copy --write`, link.

```bash
./move-redis.sh copy --from "$OLD" --to "$NEW" --write
./move-redis.sh back --from "$NEW" --to "$OLD" --to-db 5 --write
```

What loads in `redis:8-alpine` (8.12.2), tried on 2026-12-22:

| Source | RDB file | `redis-cli --rdb` | `DUMP` and `RESTORE` |
|---|---|---|---|
| Redis 7.2.17 (RDB 11) | loads | loads | works |
| Redis 7.4.12 (RDB 12) | loads | loads, with field expiry | works |
| Valkey 9.2.2 (RDB 81) | **refused**, "Wrong signature" | loads (format 11), **the expiry of hash fields is lost without a message** | **refused**, "payload version or checksum" |

An RDB file is not used at all: with `appendonly yes`, which the engine sets, Redis 8 started next to
a `dump.rdb` came up **empty**. The script sends keys to the running target:

- `dump`, from an older Redis to a newer one: `DUMP` and `RESTORE` for each key.
- `rebuild`, for Valkey and for every way back: it reads each key and sends the commands that make it
  again, including stream groups, pending entries and field expiry.

It picks the method itself. Both copy expiry as a point in time, all database numbers, and names
and values with any bytes. The comparison covers type, expiry and content of every key.

What does not work or needs a decision:

- Functions and ACL users stay behind. The script stops at them until `--accept-extras`.
- An eviction policy other than the target's `noeviction` stops it too. A cache that relies on
  eviction gets write errors from a full engine Redis.
- `rebuild` cannot make a pending stream entry whose message was deleted. The comparison then fails.
- Redis 7.2 has no field expiry, so a key that uses it cannot go back there.
- The way back needs one used database number on the engine, and the application must then use the new
  number (`/5` in the URL).
- A key is read as a whole. One of hundreds of MB blocks the source while it is read and needs that
  much memory again.
- A module type (JSON, a time series) that was created on the engine cannot go back.

## 5. Postgres: what is compared, what is not

Compared: for each table the number of rows and a sum of 64-bit hashes of the rows as text; sequences
with their value; columns, constraints, indexes, triggers, policies, views, functions, types,
extensions with their version; the number, bytes and hashes of large objects; the number of rows of
materialized views.

Not compared and not copied: owners and grants (everything belongs to the engine's `postgres`), other
databases, roles, `alter database ... set`, planner statistics (the script runs `analyze`). Comments
are copied and not compared.

Refused: another major, an encoding other than UTF8, an extension the image does not have, and a
schema with more objects than one transaction can lock (6400 with default settings, tables, indexes and
sequences together; 40,000 large objects were no problem).

## 6. The rehearsal

`ops/move/test.sh` seeds containers named `dv-tasima-*`, runs everything above and removes them. It
sets `MOVE_REHEARSAL=1`, which swaps the name patterns and the label prefix, so that an engine on the
same machine does not adopt the test containers.

Measured on a busy laptop (arm64, Docker Desktop), copy and full comparison together:

| Data | `copy --write` | `back --write` |
|---|---|---|
| Postgres 16, 193 MB, 810,000 rows, 2001 large objects | 9 s | 8 s |
| Postgres 18, the same | 9 s | 9 s |
| Redis 7.2, 7.4 and Valkey 9, 60,000 keys, 50 MB | 5 to 6 s | 5 to 6 s |
| Volume, 3009 files, 92 MB | 4 s | 3 s |

The whole test took under five minutes. The checks passed on macOS (bash 3.2) and, in a Debian container,
with bash 5.2, GNU tools and `flock`.

Not covered: a container the engine itself created (the test copies its command, user, limits and
capabilities), the server's XFS disk, amd64, real customer data, databases over 200 MB, and the steps
in Coolify and in the engine's API.
