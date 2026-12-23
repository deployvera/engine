# Managed databases

The engine runs Postgres, MySQL, MariaDB, MongoDB, Redis and Valkey as workloads of its own, so that databases can move off
Coolify. The databases, links from applications, backup and restore, and the admin UI tools (contract 29) are built. The slices under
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

| | MySQL 8.4, 9.7 | MariaDB 11.8, 12.3 | MongoDB 8.0 |
|---|---|---|---|
| Image | `mysql:<version>` | `mariadb:<version>` | `mongo:8.0` |
| User (`uid:gid`) | `999:999` | `999:999` | `999:999` |
| Volume `data` mounted at | `/var/lib/mysql` | `/var/lib/mysql` | `/data/db` |
| Port | 3306 | 3306 | 27017 |
| Health command in the container | `mysqladmin ping` over TCP | `mariadb-admin ping` over TCP | an HTTP request to the port, which the server answers itself |
| Least `limits.memory_mb` | 512 | 512 | 1024 |

Production runs Postgres, Redis and Valkey. Valkey takes the same `REDIS_PASSWORD` and `redis://`
URL. The other three are there for new databases; the versions are the long-term ones (MongoDB 9.0
is a few months old and left out). KeyDB, Dragonfly and ClickHouse are not offered: nobody uses them.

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
- **MySQL, MariaDB, MongoDB memory:** a smaller limit than in the table is refused (400), and a
  database without a limit gets that one. The InnoDB buffer pool is 40% of the limit, in steps of
  32 MB. With 192 MB of pool an idle server used 237 MB (MySQL 8.4), 285 MB (9.7) and 149 MB
  (MariaDB 11.8). MongoDB sizes its cache itself, 256 MB at a 1 GB limit; at 512 MB it spent its
  time reading pages back in (one count took 19 s, at 1 GB 0.4 s).
- **MySQL** runs without the binary log, the performance schema and the X protocol port. MySQL
  accounts use `caching_sha2_password`; a client without TLS may have to allow fetching the server's
  public key.
- **MongoDB is one standalone server**, not a replica set: no transactions and no change streams. Its
  second volume, `configdb`, stays empty; the image declares it. On Linux 6.19 to 7.0.13 the server
  refuses to start by itself, so there the engine sets `GLIBC_TUNABLES=glibc.pthread.rseq=1`, which
  makes its allocator slower. MongoDB 5.0 and later need a CPU with AVX.
- **MongoDB licence:** `mongo:8.0` is under the Server Side Public License v1; its section 13 says
  that whoever makes the program's functionality available to third parties as a service must offer
  the "Service Source Code" (including management, user interface, API, automation, monitoring,
  backup, storage and hosting software) to everyone at no charge under that licence.
- No port is published on the host, unless the operator turns on VPN access (below). The planner takes a database's running container as its sign
  of life (an application's is its upstream).
- Postgres starts through a small wrapper: a volume whose first `initdb` was killed is emptied and
  initialized again. Without it the image sees `PG_VERSION`, skips initialization and serves a
  half-made cluster that looks healthy. A marker next to the data directory lasts from before the
  first run until it succeeded, so nothing that ever listened is removed. The engine sets `PGDATA`
  (16: `data/pgdata`; 18: `18/docker` under its mount). A database created by an earlier build of
  slice 1 keeps its 16 files elsewhere; none was ever deployed. MySQL, MariaDB and MongoDB have the
  same wrapper; their data is in `data` below the mount.
- An engine from before MySQL, MariaDB and MongoDB cannot read their specs: delete such databases
  before going back to one.
- The `engine` network must have `enable_icc=false`. An existing network without it stops every
  start on it until an operator recreates it.

## Linking an application

```json
{"spec": {"databases": [{"id": "shop-db", "env": "POSTGRES_URL"}]}}
```

- At each deploy the engine sets `env` to `postgresql://postgres:…@shop-db:5432/postgres` (Redis:
  `redis://default:…@shop-cache:6379/0`, MySQL and MariaDB: `mysql://root:…@shop-db:3306/app`,
  MongoDB: `mongodb://root:…@shop-db:27017/app?authSource=admin`) in the container's environment. It is not stored with the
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

`POSTGRES_PASSWORD`, `POSTGRES_USER=postgres` and `POSTGRES_DB=postgres`, or `REDIS_PASSWORD`, or
`MYSQL_ROOT_PASSWORD` and `MYSQL_DATABASE=app`, or `MARIADB_ROOT_PASSWORD` and
`MARIADB_DATABASE=app`, or `MONGO_INITDB_ROOT_PASSWORD` and `MONGO_INITDB_ROOT_USERNAME=root`, are
rows of `workload_env`, in clear text (the exception in [schema.md](schema.md), accepted only until
the first customer database, see [security-review.md](security-review.md)). The platform's offsite
script reads the Postgres and Redis names; whether it covers the others was not checked. The API and the admin UI return names, never values. Container output
copied into a release log has the password blanked.

## The database page in the admin UI

Everything below needs the `admin` scope except looking at the connection fields and the figures,
and every action is audited.

- **Connection:** host (the id), port, database, user and URL, with the password written as
  `••••••`. "Parolayı ve adresi göster" (`POST /workloads/{id}/database/reveal`) returns them once;
  the listener sends every page with `Cache-Control: no-store`. The password comes from the stored
  variable (`POSTGRES_PASSWORD` and its kin). `/v1` still returns no values.
- **New password** (`POST .../database/rotate`, id typed): needs a running database, no queued or
  running backup or restore, and `ENGINE_SECRET_KEY_FILE` (without it the new value would be stored
  in clear, so it is refused). The API queues a job in `engine.database_jobs`; the controller sets
  the password in the running server, writes the variable, and restarts the database except for
  Postgres. The new value reaches the container on stdin and is in no process argument. Postgres runs
  `ALTER ROLE` with `log_statement = 'none'`; MySQL and MariaDB change `root@localhost` and
  `root@%`; MongoDB calls `changeUserPassword`; Redis and Valkey only need the restart. A job cut by
  a controller restart runs again. A failed job keeps the new password
  encrypted, because the server may already have it (an earlier run of the job may have set it), and
  the next rotation also tries it to log in (MySQL, MariaDB, MongoDB). It is emptied when a rotation
  succeeds. Linked applications keep the old password until they are
  restarted, and the page lists them with a "Yeniden başlat" button. A database the platform manages
  (`dv-*`) gets a warning: the panel keeps its own copy of the password.
- **Figures** are asked for when the page is loaded and waited for at most 6 s: size, open and
  allowed connections, version, and for Postgres the ten biggest tables (of the database
  `postgres`). Nothing polls.
- **VPN access** (`POST .../database/vpn`, id typed): only when `ENGINE_DATABASE_VPN_ADDRESS` is
  set for both daemons. It must be a private or `100.64.0.0/10` address; `0.0.0.0`, `::`, loopback,
  link-local and public addresses stop the controller and the API at start. The database gets the
  lowest free port from 20000 to 20999 (`spec.vpn_port`, kept while it is on), published on that
  address only, and its container is recreated, which takes a few seconds. `/v1` clients cannot set
  `vpn_port`. The page shows what the running container publishes (`engine.vpn_releases`), so after
  switching off it says "still open" until the new container is live, and the port is not given to
  another database before that. The controller publishes nothing, and says why in its log, when the
  node does not have the address at that moment or the address is inside a Docker network. See
  [prod-install.md](prod-install.md#vpn-access-to-databases) for the firewall rule and reboots.

## Backups

Off until the controller has `ENGINE_DATABASE_BACKUP_DIR` (an absolute path); without it every
backup fails with a text that names the setting.

- **When:** `PUT .../backups/schedule` with a five-field cron in UTC and `keep` (1 to 365, default
  7), or `POST .../backups` for one now. One backup at a time per database, two backups or restores
  at a time on the node, the rest wait. A tick that passed while the controller was down is not
  made up for, and a stopped database is not backed up.
- **What:** Postgres: `pg_dump -Fc` of the database `postgres`, over the local socket. Redis and
  Valkey: `redis-cli --rdb -` with the password in `REDISCLI_AUTH`. MySQL and MariaDB: `mysqldump` or
  `mariadb-dump` of the database `app` with routines, triggers and events, the password in
  `MYSQL_PWD`. MongoDB: `mongodump --archive` of all databases, the password through a pipe that bash
  writes. These three are packed with gzip. All run in the database's own container, so client and server have the same version, and are streamed to the file.
- **Consistency:** a MySQL or MariaDB dump is one transaction (`--single-transaction`) and locks
  nothing. That covers InnoDB tables only, and `ALTER`, `DROP`, `RENAME` or `TRUNCATE TABLE` during
  the dump can spoil it. **A MongoDB dump is not one moment in time:** collections are read one after
  the other while writes go on, and the option that repairs this (`--oplog`) needs a replica set.
  Stop the application first when collections must agree with each other.
- **When it counts as good:** the command ended with 0, the mark the engine prints after it is at
  the end of the file, and the server's own tool read the whole file (`pg_restore -f /dev/null`,
  `redis-check-rdb`). `pg_restore --list` alone accepts half a file, and a full read still accepts a
  file that lost its last few hundred bytes; hence the mark, which is taken off again. Then the file
  is synced and renamed, and size, sha256 and the number of tables, collections (with views) or keys
  are recorded. Anything
  else is `failed` with a reason, and its file is removed.
- **The same for the other three:** MySQL and MariaDB have no tool that reads a dump without running
  it, so the engine unpacks all of it (gzip has a checksum), wants the line `-- Dump completed` last
  and counts the tables. That does not prove the SQL runs; only a restore does. For MongoDB
  `mongorestore` reads the whole archive with every collection excluded, which writes nothing
  (`--dryRun` alone accepts half a file). A cut file and a changed byte were refused for all three.
- **Where:** `<dir>/<workload id>-<workload uid>/<backup id>.dump` (`.rdb`, `.sql.gz`,
  `.archive.gz`), directories `0700`,
  files `0600`. While it is written it is called `.partial`.
- **Disk:** a backup does not start, and one that is running is stopped, when the disk of that
  directory has less free space than `ENGINE_MIN_FREE_GB`.
- **Retention** runs after a good backup, only while there is a schedule. It keeps the newest `keep`
  good files that are on disk with the recorded size, and removes older ones recorded for the same
  database. Nothing else in the directory is touched, and a backup being restored stays.
- **Deleting a database keeps its files and their rows**, and `GET .../backups` still lists them. Only
  an operator removes them, by hand. A later database with the same id has its own directory; the
  older backups are marked `earlier_workload`.
- **Off-site:** the engine copies each good backup to a bucket once a target is set
  ([Copies in a bucket](#copies-in-a-bucket)). Another job may also copy the directory: a finished
  file never changes, and `.partial`, `.fetch` and `.restore-<n>` files can be skipped.
- **Not in a Postgres backup:** other databases of the same server (named in the backup's `note`),
  roles, and on restore the owners and grants. **Not in a Redis backup:** ACL users.
  **Not in a MySQL or MariaDB backup:** databases other than `app` (named in the `note`), users and
  grants; a view or routine whose definer is not `root` needs that user created again. A MariaDB table
  with transaction-precise history makes the backup fail. **MongoDB users** are in the file but not
  restored.
- The dump and the check run inside the container and count against its memory limit; Redis also forks.
  How much a large database needs is not measured.
- A deploy, restart or stop of the database during a backup makes that backup fail.

A scheduled database whose last backup failed, or whose last good one is older than two intervals,
is listed in `summary.backup_problems` of `/v1/status` and on the status and verification pages. It
does not make `healthy` false. A schedule rarer than about once a month is not checked for age.

## Copies in a bucket

Set under Ayarlar, Yedek hedefi (`/settings/backup-target`, `admin`): address, region, bucket,
folder, access key and how many days a copy stays. One target for the server. It cannot be saved
without `ENGINE_SECRET_KEY_FILE`. "Bağlantıyı dene" writes, reads and deletes a small object
(`<folder>/engine-test-…`) with the **saved** settings and says what is wrong. The requests follow the
S3 API with Signature Version 4 and the bucket in the path (`https://address/bucket/object`).
Tested against a server written for the tests only; **AWS, R2, B2 and MinIO were not tried yet.**

- **What is copied:** every backup that succeeds after the target was saved, of databases and of
  volumes, safety backups included. Older ones and uploaded files go with "Uzağa kopyala"
  (`POST /workloads/{id}/backups/{backup}/copy`).
- **States** (`copy.status` in `GET .../backups`): `waiting`, `uploading`, `copied`, `failed`,
  `deleting`, `deleted`. One transfer at a time on a database connection of its own, so neither a
  deploy nor the next backup waits. The local backup stays good whatever happens to its copy.
- **Failing:** tried 10 times, after 2, 4, 8 … and at most 360 minutes. A missing or changed file is
  given up at once. After the third try (or giving up) it is on "Şu an" and sent once through the
  notification channels (event `backup_copy`), with one "Düzeldi" when it works again.
- **A restart in the middle** aborts the open multipart upload and starts again. An upload is also
  aborted when a part fails. If the bucket does not answer then, parts can stay behind: add a
  lifecycle rule to the bucket that aborts incomplete multipart uploads after a few days.
- **Too slow:** a transfer is stopped, and tried again, after half an hour plus a second for each MiB.
- **Size:** parts of 8 MiB, 16 MiB for files above 78 GiB; the limit is about 156 GiB. One part is in
  memory at a time.
- **Before it leaves:** the file is compared with the recorded size and sha256 and
  [encrypted](#the-encrypted-file).
- **Retention:** the local `keep` does not touch the bucket. With "Uzakta kaç gün kalsın" at 0 (the
  default) nothing is ever deleted there; with a number, older copies go, but never the newest copy
  of a workload. Local retention holds a file whose copy is still to be made for one day after the
  backup, not longer. It also runs when a backup finds the disk too full, so held files cannot keep it full.
- **Deleting a backup** leaves the copy, unless the box for the copy is ticked.
- **When only the copy is left,** a restore fetches it first (needs the same free space as a backup),
  and compares size and sha256 after decrypting. "İndir" starts the fetch; press it again when the
  file is here. The next retention run may remove the fetched file again.
- **Another bucket:** copies made to an earlier target are listed but cannot be used until that
  target is saved again. Copying one again to the new bucket keeps the old copy known until the new
  one is complete. Removing the target deletes nothing in the bucket.
- **A clone of the engine's database** (a second server, a rehearsal) knows the same bucket and the
  same objects, and would copy to it and delete from it. **Remove the target in the clone before its
  controller starts:** `DELETE FROM engine.backup_target;`
- **Address rules:** `https` only, no redirects, and every connection goes to an address that was
  just checked: loopback, private, link-local and shared addresses are refused.
  `ENGINE_OFFSITE_ALLOW_PRIVATE=true` (controller and API) turns this off and exists for tests.

### Names in the bucket

```
<folder>/<workload id>-<workload uid>/<backup id>.dump.<random>.enc        the encrypted backup
<folder>/<workload id>-<workload uid>/<backup id>.dump.<random>.enc.json   what it is
```

The part before the 32 random characters is the local name (`.rdb`, `.sql.gz`, `.archive.gz`, or
`.tar.gz` for volumes). They keep a new backup from replacing an older copy: when the engine's
database comes back from a dump, the backup ids start again at a lower number. Copies made after that
dump then stay in the bucket without being listed; the manifests name them. The manifest is written after the backup, so a pair is complete. It is not encrypted
and has no secret and no customer address: `format` (`engine-backup-1`), `object`, `object_bytes`,
`backup`, `workload`, `workload_uid`, `engine`, `version`, `created_at`, `file`, `bytes`, `sha256` (of the
decrypted file), `items` and `key_id`, the id of the key that opens it.

### The encrypted file

**Without the 32 bytes of `ENGINE_SECRET_KEY_FILE` a copy cannot be opened by anyone.** Keep that
file in a password manager, not in the bucket. After changing the key keep the old one too: copies
made with it still need it, and the engine reads only the configured one.

- Header, 48 bytes: `EVBACK01`, the key id (8 characters), 32 random bytes.
- File key: `HMAC-SHA256(key = "engine-backup-file:" + the 32 key bytes, message = header)`.
- Then chunks: AES-256-GCM of 1 MiB of the original, each followed by its 16-byte tag. The last chunk
  holds what is left, possibly nothing. No associated data.
- Nonce, 12 bytes: the chunk's number from 0 as 11 bytes big endian, then 1 for the last chunk and 0
  for the others. A cut, reordered or extended file does not open.

`engine-migrate` opens one with nothing but the key file; no database, no running engine:

```sh
ENGINE_SECRET_KEY_FILE=/path/to/secret.key engine-migrate decrypt-backup 12.dump.<random>.enc 12.dump
sha256sum 12.dump        # must be "sha256" of 12.dump.<random>.enc.json
```

The new file must not exist and is `0600`. It is written as `12.dump.partial` and gets its name only
when the whole copy opened. A run that was killed leaves the `.partial` file, readable: delete it.

### After losing the server

1. Get the key file from the password manager and any S3 client for the bucket.
2. The folders name the workloads. In each, the `.json` with the newest `created_at` says which engine
   and version it is.
3. Download that `.enc` and run `decrypt-backup` as above.
4. On the new server create a database of the same engine and version and load the file with
   "Elindeki yedek dosyasını yükle" ([uploading](#uploading-a-dump), at most
   `ENGINE_DATABASE_UPLOAD_MAX_MB`), or with the engine's own tool.
5. A volume copy is a `tar.gz`; unpack it by hand. The new engine does not list copies it did not make.

If the engine's own database was restored from its dump and the key and target are the same, the
copies are listed and restorable from the page as before.

## Restoring

`POST /v1/workloads/shop-db/backups/12/restore` with `{"id": "shop-db-2"}`:

1. The engine creates the database `shop-db-2` with the engine, version and limits of the backed up
   one and a new password, and deploys it, in the resource pool that `shop-db` has now (when it is
   deleted: the one it had at the backup). An id that is taken is refused, so nothing is overwritten.
2. When it is live, the controller compares the file with the recorded size and sha256, checks that
   the new database is empty, has its tools read the file, and loads it. Redis and Valkey get the
   dump as the base of their append-only file and are restarted once. A MySQL, MariaDB or MongoDB
   load stops at its first error.
3. It counts tables, collections or keys. Fewer than in the backup is a failure (keys with an expiry may be
   missing). Row counts are not compared.

In the admin UI a backup can also be downloaded, deleted, or loaded **into the same database**
(`POST /workloads/{id}/backups/{backup}/inplace`, id typed). Only a backup of this very database,
same engine and version, can go in.

1. The database is taken off every Docker network. Applications cannot connect, and its ports
   (the VPN one too) are closed, until the job is over. The engine's commands still run inside it.
2. A backup of what is there now is made, with trigger `safety`. If that fails nothing is touched.
3. **Postgres** loads into a second database, `engine_restore`, in the same server, with owners and
   grants (an uploaded file without them). The database's owner, its `ALTER DATABASE ... SET`
   values and the grants on the database itself are carried over to it. Only when the load ended and the tables are counted are the
   two renamed, in one transaction, and the old one is dropped. The live database is not touched
   before that, so there is nothing to put back. The server needs room for both.
4. **The others** are emptied (MySQL and MariaDB: `app`; MongoDB: every database but `admin`,
   `config` and `local`; Redis: replaced by the load) and loaded. If that fails, the safety backup is
   loaded, and the message names it.
5. The database is stopped, joined to its networks and started again. Redis and Valkey restart once
   more in between, on the engine's own network only; their VPN port is open from that moment. A
   restart of the controller in the middle also reconnects it, drops the second database, and the
   message names the safety backup. When it cannot be reconnected yet (the VPN address is missing,
   no free subnet), the controller keeps running and tries again every minute; until it works the
   restore stays `running` with the reason, and the database is listed with the backup problems
   (kind `detached`).

A load is stopped when the Docker root falls under `ENGINE_MIN_FREE_GB`. A plain SQL dump with a
`\connect` line is refused.

Retention never removes a safety backup; delete them by hand. Deleting a backup removes its file and
keeps the row. A safety backup, and the only good backup the database made itself, need a ticked
box; a backup a restore is using cannot be deleted.

## Uploading a dump

`POST /workloads/{id}/backups/upload` (admin UI, multipart form): into a new database, or over this
one (id typed, safety backup as above). One upload at a time, at most
`ENGINE_DATABASE_UPLOAD_MAX_MB` (default 2048), refused when the backup disk would fall under
`ENGINE_MIN_FREE_GB`. The file is streamed to `upload-<random>.partial` in the backup directory,
which is removed however the request ends, and is then kept as a backup with trigger `upload`:
retention never removes it and it does not count as a backup of the database.

| Database | Accepted |
|---|---|
| Postgres | `pg_dump -Fc`; plain SQL, also gzipped, ending with pg_dump's own last line |
| MySQL, MariaDB | `mysqldump` / `mariadb-dump` SQL, also gzipped |
| MongoDB | `mongodump --archive`, also with `--gzip` |
| Redis, Valkey | an `.rdb` file |

The API looks at the first bytes only; the controller reads the whole file with the same checks as a
backup before anything is loaded. A Postgres dump loads as far as its first error, so a plain dump
should be made with `--no-owner --no-acl`.

A failed restore says why and leaves the half-filled new database for the operator to delete. The
source is only ever read. It may be deleted already.

`POST /v1/workloads/shop/databases/shop-db/move` with `{"to": "shop-db-2"}` then points the
application's link at the new database. It is refused unless `shop-db-2` holds a finished restore of
`shop-db`. The network follows at once and the variable with the application's next deploy or
restart, so restart it right away. What was written to the old database after the backup is not in
the new one: stop the application before the backup when nothing may be lost. The old database keeps
running until somebody deletes it.

## Volume backups

A single-container workload with `spec.volumes` is backed up with the same schedule, endpoints,
tables, limits, retention, notification and "Yedekler" tab as a database. Databases are still
dumped, never copied as files. Compose volumes are not backed up (refused with 400).

- **Archive:** one `<dir>/<workload id>-<workload uid>/<backup id>.tar.gz` with a directory per
  volume, written by GNU tar 1.35 with numeric owners, modes, times, symlinks, hard links, extended
  attributes and ACLs. Sockets are skipped. In the records `engine` is `volumes` and `items` counts
  files and hard links; `bytes` is the compressed size.
- **Helper:** a container of `postgres:18-trixie` (pulled when missing) holds the volumes at
  `/v/<name>`: no network, read-only root, 512 MB of memory, 128 processes, low processor share.
  For a backup the volumes are read-only and the only capability is `DAC_READ_SEARCH`. It blocks no
  deploy or restart, and the application keeps running.
- **Not one moment in time:** a running application writes while its files are read, and volumes are
  read one after the other. A database that keeps its files on such a volume (SQLite included) may
  be unusable in the copy. The engine does not stop the application. For a consistent copy stop it,
  "back up now" (allowed while stopped; scheduled backups skip a stopped workload) and start it. A
  backup during which tar saw a file change says so in `note`.
- **Good** means: tar and gzip ended well (tar's exit 1, "a file changed", counts), the whole archive
  was read back, every member lies inside one of the volumes, and size, sha256 and file count are
  recorded. A volume that does not exist (never deployed) or belongs to another workload fails the
  backup.
- **Restore** never writes over data. `POST .../backups/{backup}/restore` with `{"id": "shop-2"}`
  names an existing workload that is stopped (`replicas` 0) and has a volume of every name in the
  backup; paths may differ. The controller refuses when one of those volumes holds anything, creates
  the ones that do not exist, checks the file against the record and the member names, extracts and
  compares the file count. Then start the workload. To restore into the source itself, stop it and
  empty its volumes by hand first.
- A workload can be the target of a restore **once** (the rule databases have). After a failed
  restore use a new workload; its half-filled volumes stay for the operator to remove. Do not start
  it in between.
- **Hostile paths:** a member outside the volume directories, or with `..`, is refused before
  anything is written. Extraction runs in the helper, whose root is read-only and which has no
  network; it has `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `FSETID` and `SETFCAP`.
- **Disk:** a backup follows `ENGINE_MIN_FREE_GB` on the backup disk as database backups do. A
  restore needs the unpacked size plus that floor free on the Docker root.
- **Rolling back** to a build without volume backups: delete their schedules and rows first, it
  cannot read them. `DELETE FROM engine.database_restores r USING engine.database_backups b WHERE
  b.id = r.backup_id AND b.spec->'database' IS NULL; DELETE FROM engine.database_backups WHERE
  spec->'database' IS NULL; DELETE FROM engine.backup_schedules s USING engine.workloads w WHERE
  w.id = s.workload_id AND w.spec->'database' IS NULL;`

## Next slices

| # | Slice | Proving tests | Needs from the server |
|---|---|---|---|
| 4 | Volume size (XFS project quota; the production Docker disk is XFS with `prjquota`) and an alert at 80% | A full volume does not affect a neighbour | One manual test volume (the `size` driver option is not verified) |
| 5 | Coolify import, host script, panel changes (Adminer, Redis browser, instant dump) | Rehearsal both ways on a copy | Root script; an explicit go per database |

Slice 4 comes before any customer data. The platform's own offsite script (`offsite-backup.sh`, platform) and
the weekly restore drill pick containers by image name, so they should cover engine databases
unchanged (not verified). That script runs with `set -e`: one database that is not ready fails the
whole night.

The engine has no concept of an owner: **the platform must check that app and database belong to
the same service** before linking them. Compose apps cannot link to a managed database at first.

## Decisions

- An app moves together with its databases: it has no private path to a database left on Coolify.
- Postgres 16 and 18 (both are in production), official alpine images only.
- MySQL 8.4 and 9.7, MariaDB 11.8 and 12.3, MongoDB 8.0: supported long-term versions, official
  images (they have no alpine ones). Applications log in as `root`, like `postgres` in Postgres: a
  database belongs to one customer and has no other tenants.
- Redis 7, 7.2 and 8, Valkey 9 (production has `valkey:9-alpine`, `redis:7-alpine`, `redis:7.2`
  and `redis:7.2-alpine`; the Debian `redis:7.2` one moves to the alpine image, not rehearsed).
- No public databases. None in production is public. The VPN port above is for the operator.
- The panel shows the connection URL from its own encrypted copy; `/v1` never returns it. Only the
  admin UI shows it, to the `admin` scope.
- Redis data moves unless the owner says it is only a cache.
- The plan's disk size is the hard limit of a database (slice 4).

## Moving one database from Coolify (slice 5)

1. Inventory: major, extensions, extra roles and databases, size, which apps use it.
2. Rehearse on a copy and time it, the way back too.
3. Import the app. Name the database `dv-<coolify uuid>`, the hostname the panel hands out today.
4. Announce the window, stop the app and every other client.
5. A root-run host script takes the final dump, registers it and passes the password on stdin.
6. Restore it into the new database (slice 5 has to bring a Coolify dump in; a dump can be uploaded in the admin UI); compare row counts, sequences, extensions, key counts.
7. Start the app linked, test one write, switch the domain.
8. Keep the stopped Coolify copy for 30 days.

Way back: before new writes, start the Coolify pair again. After them, dump from the engine into a
new database inside the Coolify container first.
