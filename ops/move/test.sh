#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Rehearses the three move scripts on throwaway containers, volumes and one network named
# dv-tasima-*, and removes them at the end. Needs Docker and about 3 GB of disk; two heavy containers at a
# time. Takes a few minutes. `test.sh postgres` (or `redis`, `volume`) runs one part.
#
# The target containers run with the command and limits the engine uses (crates/contract/src/model.rs,
# DatabaseSpec::command, and docs/databases.md), but without its labels: see lib.sh.
# shellcheck disable=SC2015,SC2016
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/dv-tasima.XXXXXX")
export MOVE_REHEARSAL=1 MOVE_MIN_FREE_KB=1048576
net=dv-tasima-net old=dv-tasima-old new=dv-tasima-new
log=$scratch/log
passed=0

# Made up here, passed by environment, searched for in every output and process list at the end.
secret=rehearsal$(od -An -N12 -tx1 /dev/urandom | tr -d ' \n')
export POSTGRES_PASSWORD=$secret REDIS_PASSWORD=$secret PGPASSWORD=$secret REDISCLI_AUTH=$secret

remove_all() {
  docker ps -aq --filter 'name=^dv-tasima-' | while read -r id; do docker rm -fv "$id"; done
  docker volume ls -q --filter 'name=dv-tasima-' | grep '^dv-tasima-' | while read -r v; do docker volume rm "$v"; done
  docker network rm "$net"
} >/dev/null 2>&1
finish() {
  local rc=$?
  touch "$scratch/stop"
  wait 2>/dev/null || true
  remove_all || true
  [ "$rc" = 0 ] || { echo "FAILED, last output:"; tail -n 30 "$log" 2>/dev/null; }
  rm -rf -- "$scratch"
  exit "$rc"
}
trap finish EXIT
trap 'exit 130' INT TERM

pass() { passed=$((passed + 1)); echo "ok   $* (${SECONDS}s)"; }
fail() { echo "FAIL $*"; exit 1; }
# works <what> <command...> / refused <what> <expected text> <command...>
works() {
  local what=$1; shift
  "$@" >"$scratch/out" 2>&1 </dev/null || { cat "$scratch/out" >>"$log"; fail "$what"; }
  cat "$scratch/out" >>"$log"
  pass "$what"
}
refused() {
  local what=$1 text=$2; shift 2
  if "$@" >"$scratch/out" 2>&1 </dev/null; then cat "$scratch/out" >>"$log"; fail "$what: it was not refused"; fi
  cat "$scratch/out" >>"$log"
  grep -q -- "$text" "$scratch/out" || fail "$what: refused for another reason"
  pass "$what"
}
is() { [ "$2" = "$3" ] || fail "$1: $2, not $3"; pass "$1"; }
no_marker() { [ -z "$(find "$scratch/$1/state" -name '*.verified')" ] || fail "$2"; pass "$2"; }

pg() { "$here/move-postgres.sh" "$@" --dir "$scratch/pg"; }
rd() { "$here/move-redis.sh" "$@" --dir "$scratch/redis"; }
vol() { "$here/move-volume.sh" "$@" --dir "$scratch/volume"; }

# The command lines of every process of the scripts, here and in the containers, once per second.
watch_processes() {
  while [ ! -e "$scratch/stop" ]; do
    # shellcheck disable=SC2009 # the arguments are the point
    ps -axww -o args= 2>/dev/null | grep -E 'docker exec|move-(postgres|redis|volume)' || true
    for c in "$old" "$new"; do
      docker top "$c" -eo args 2>/dev/null | grep -E 'psql|pg_dump|pg_restore|redis-cli' || true
    done
    sleep 1
  done >"$scratch/processes"
}

wait_for() {
  local i
  for i in $(seq 1 120); do "$@" >/dev/null 2>&1 && return 0; sleep 1; done
  fail "not ready after ${i}s: $*"
}

# engine_volume <workload>: with the labels the controller sets.
engine_volume() {
  docker volume create --label dv-tasima.managed=true --label "dv-tasima.workload=$1" "dv-tasima-engine_$1_data" >/dev/null
}
# engine_run <workload> <mount path> <docker run options and image and command...>
engine_run() {
  local workload=$1 path=$2; shift 2
  docker rm -fv $new >/dev/null 2>&1 || true
  docker volume rm "dv-tasima-engine_${workload}_data" >/dev/null 2>&1 || true
  engine_volume "$workload"
  docker run -d --name $new --network $net --label dv-tasima.managed=true --label "dv-tasima.workload=$workload" \
    --mount "type=volume,src=dv-tasima-engine_${workload}_data,dst=$path" --memory 1g --memory-swap 1g --shm-size 256m \
    --cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER --cap-add SETUID --cap-add SETGID \
    --cap-add KILL --cap-add NET_BIND_SERVICE --security-opt no-new-privileges "$@" >/dev/null
}

### Postgres

old_sql() { docker exec -i $old psql -X -qAt -v ON_ERROR_STOP=1 -U musteri -d "${1:-magaza}"; }
new_sql() { docker exec -i $new psql -X -qAt -v ON_ERROR_STOP=1 -U postgres -d postgres; }

engine_postgres() {
  local path=/var/lib/postgresql/data pgdata=/var/lib/postgresql/data/pgdata
  [ "$1" = 16 ] || { path=/var/lib/postgresql pgdata=/var/lib/postgresql/$1/docker; }
  engine_run "pg$1" "$path" --user 70:70 -e POSTGRES_PASSWORD -e POSTGRES_USER=postgres -e POSTGRES_DB=postgres \
    "postgres:$1-alpine" sh -c "set -e
export PGDATA=$pgdata
mark=\$PGDATA.initialising
if [ ! -s \"\$PGDATA/PG_VERSION\" ]; then mkdir -p \"\${PGDATA%/*}\"; : > \"\$mark\"; sync; docker-ensure-initdb.sh postgres; rm \"\$mark\"; sync; fi
exec docker-entrypoint.sh postgres"
  wait_for docker exec $new pg_isready -q -h 127.0.0.1
}

seed_postgres() {
  old_sql <<'SQL'
create extension pgcrypto; create extension pg_trgm; create extension citext; create extension hstore; create extension "uuid-ossp";
create schema "Ölçüm";
create type durum as enum ('bekliyor', 'gönderildi', 'iade');
create domain eposta as citext check (value ~ '@');
create table musteri (id bigint generated always as identity primary key, ad text not null, email eposta unique, etiket hstore, kayit timestamptz not null);
insert into musteri (ad, email, etiket, kayit)
  select 'Çağrı Şükrü İğdır ' || i || ' 東京 🚚', 'k' || i || '@example.com', hstore('şehir', 'Muş'), timestamptz '2024-01-01' + i * interval '1 minute' from generate_series(1, 50000) i;
create table siparis (id bigserial primary key, musteri_id bigint not null references musteri, durum durum not null default 'bekliyor',
  tutar numeric(12,2) not null check (tutar >= 0), oran double precision, ayrinti jsonb, dosya bytea, tarih date not null, kdvli numeric generated always as (tutar * 1.2) stored);
insert into siparis (musteri_id, tutar, oran, ayrinti, dosya, tarih)
  select 1 + i % 50000, i % 977 + 0.37, case i % 5 when 0 then 'NaN' when 1 then '-Infinity' else i / 7.0 end,
    jsonb_build_object('not', 'ığüşöç ' || i, 'x', md5(i::text)), decode(md5(i::text), 'hex'), date '2020-01-01' + i % 2000 from generate_series(1, 700000) i;
create index on siparis (musteri_id, tarih desc); create index siparis_not on siparis using gin (ayrinti jsonb_path_ops) where id < 50000;
create index on musteri using gin (ad gin_trgm_ops);
create table "Ölçüm"."tuhaf ""ad""
satır" ("sütun 1" text, t int); insert into "Ölçüm"."tuhaf ""ad""
satır" values (E'sekme\tsatır\nters\\', 1), (null, 2), ('', null);
create table olay (id bigint not null, gun date not null, veri text) partition by range (gun);
create table olay_1 partition of olay for values from ('2025-01-01') to ('2025-07-01');
create table olay_2 partition of olay for values from ('2025-07-01') to ('2026-01-01');
insert into olay select i, date '2025-01-01' + i % 360, repeat('ş', i % 300) from generate_series(1, 60000) i;
create sequence fatura start 1000 increment 5; select setval('fatura', 4242, false);
create view son_siparis as select * from siparis where id > 1000;
create materialized view gunluk as select tarih, count(*) n, sum(tutar) t from siparis group by 1;
create function dokun() returns trigger language plpgsql as $$ begin new.durum := 'iade'; return new; end $$;
create trigger dokun before update on siparis for each row execute function dokun();
alter table musteri enable row level security; create policy kendi on musteri using (ad <> current_user);
select count(lo_from_bytea(0, decode(repeat(md5(i::text), 200 + i), 'hex'))) from generate_series(1, 2000) i;
select lo_from_bytea(0, convert_to(repeat('büyük nesne ', 400000), 'UTF8')) > 0;
SQL
}

writer() { # one connection that inserts until the container is removed
  docker run -d --name dv-tasima-client --network $net -e PGPASSWORD "postgres:$1-alpine" \
    sh -c "yes \"insert into musteri (ad, kayit) values ('yazan', now()); select pg_sleep(0.2);\" | psql -X -q -h $old -U musteri -d magaza >/dev/null" >/dev/null
  wait_for writing
}
writing() { [ "$(old_sql <<<"select count(*) from musteri where ad = 'yazan'")" -gt 0 ]; }

test_postgres() {
  local v=$1 mount=/var/lib/postgresql/data before pid i
  [ "$v" = 16 ] || mount=/var/lib/postgresql
  echo "== Postgres $v"
  rm -rf "$scratch/pg"
  docker volume create dv-tasima-oldpg >/dev/null
  docker run -d --name $old --network $net --memory 1g --shm-size 128m -e POSTGRES_PASSWORD -e POSTGRES_USER=musteri -e POSTGRES_DB=magaza \
    --mount type=volume,src=dv-tasima-oldpg,dst=$mount "postgres:$v-alpine" >/dev/null
  wait_for docker exec $old pg_isready -q -h 127.0.0.1
  seed_postgres >/dev/null
  engine_postgres "$v"
  pass "seeded $(old_sql <<<'select pg_size_pretty(pg_database_size(current_database()))')"

  works "plan" pg plan --from $old --to $new
  grep -q '"public.musteri" 50000' "$scratch/out" || fail "plan does not show the rows"
  works "dry run" pg copy --from $old --to $new
  is "a dry run writes nothing" "$(new_sql <<<'select count(*) from pg_class where relnamespace = 2200')" 0
  refused "source and target swapped" 'managed by the engine' pg copy --from $new --to $old --write
  refused "target is not an engine container" 'not managed by the engine' pg copy --from $old --to $old --write
  refused "a name with shell characters" 'not a name' pg copy --from "$old;id" --to $new --write
  refused "too little disk" 'not enough free space' env MOVE_MIN_FREE_KB=99999999999 "$here/move-postgres.sh" copy --from $old --to $new --write --dir "$scratch/pg"

  old_sql <<<'create role rapor login; create database ikinci;'
  refused "an extra role and database" 'accept-extras' pg copy --from $old --to $new --write
  old_sql <<<'drop database ikinci;'; old_sql <<<'drop role rapor;'

  writer "$v"
  refused "a connected client" 'clients are connected' pg copy --from $old --to $new --write
  refused "a client that writes during the copy" 'not identical' pg copy --from $old --to $new --write --allow-clients
  no_marker pg "no done marker after a copy that differs"
  docker rm -f dv-tasima-client >/dev/null
  refused "a target that is not empty" 'not empty' pg copy --from $old --to $new --write
  works "the unfinished copy is replaced" pg copy --from $old --to $new --write --wipe-partial

  engine_postgres "$v"
  : >"$scratch/killed"
  "$here/move-postgres.sh" copy --from $old --to $new --write --dir "$scratch/pg" >"$scratch/killed" 2>&1 & pid=$!
  for i in $(seq 1 600); do grep -q '^restore' "$scratch/killed" && break; sleep 0.1; done
  sleep 1
  kill -9 $pid; docker exec $new pkill -9 pg_restore || fail "the restore was over before the kill (${i})"
  wait $pid 2>/dev/null || true
  sleep 2
  is "a killed copy leaves the target empty" "$(new_sql <<<'select count(*) from pg_class where relnamespace = 2200')" 0
  no_marker pg "no done marker after a killed copy"

  before=$SECONDS
  works "copy after the killed one" pg copy --from $old --to $new --write
  echo "     copy with verification took $((SECONDS - before))s: $(grep identical: "$scratch/out")"
  works "a second run does nothing" pg copy --from $old --to $new --write
  grep -q 'nothing to do' "$scratch/out" || fail "the second run did something"
  works "verify" pg verify --from $old --to $new
  new_sql <<<"alter table siparis disable trigger dokun; update siparis set tutar = tutar + 0.01 where id = 77; alter table siparis enable trigger dokun;"
  refused "verify sees one changed cell" 'rows|"public.siparis"' pg verify --from $old --to $new
  no_marker pg "the marker is gone after that"
  refused "a target in use is never wiped" 'nothing is wiped' pg copy --from $old --to $new --write --wipe-partial

  # Work goes on at the engine; then it goes back.
  new_sql <<<"insert into musteri (ad, kayit) values ('motorda yazıldı', now());"
  works "way back, dry run" pg back --from $new --to $old --new-db donus
  before=$SECONDS
  works "way back" pg back --from $new --to $old --new-db donus --write
  echo "     the way back took $((SECONDS - before))s"
  is "the new row is in the new database" "$(old_sql donus <<<"select count(*) from musteri where ad = 'motorda yazıldı'")" 1
  is "the original is untouched" "$(old_sql <<<"select count(*) from musteri where ad = 'motorda yazıldı'")" 0
  refused "way back into an existing database" 'exists already' pg back --from $new --to $old --new-db donus --write
  docker rm -fv $old $new >/dev/null
  docker volume rm dv-tasima-oldpg "dv-tasima-engine_pg${v}_data" >/dev/null
}

### Redis

old_cli() { docker exec -i -e REDISCLI_AUTH $old redis-cli "$@"; }
new_cli() { docker exec -i -e REDISCLI_AUTH $new redis-cli "$@"; }

engine_redis() {
  engine_run cache /data --user 999:1000 -e REDIS_PASSWORD redis:8-alpine sh -c 'exec docker-entrypoint.sh redis-server - <<EOF
requirepass $REDIS_PASSWORD
appendonly yes
dir /data
maxmemory 751619276
EOF'
  wait_for docker exec $new redis-cli ping
}

seed_redis() {
  old_cli EVAL "
    for i = 1, 60000 do redis.call('SET', 'oturum:' .. i, string.rep('ş' .. i, 40), 'EX', 5000 + i) end
    for i = 1, 20000 do redis.call('RPUSH', 'liste', 'öğe ' .. i); redis.call('SADD', 'küme', 'üye' .. i); redis.call('ZADD', 'sıra', i / 7, 'üye' .. i); redis.call('HSET', 'özet', 'alan' .. i, i) end
    redis.call('SADD', 'sayılar', 3, 1, 2); redis.call('ZADD', 'uç', '-inf', 'a', '+inf', 'b', '0.1', 'c', '1e300', 'd')
    redis.call('SET', 'iki\\0li\\r\\n\\255', '\\0\\1\\2\\r\\n\\255'); redis.call('SET', 'boş', ''); redis.call('SET', 'büyük', string.rep('x', 20000000))
    redis.call('SETBIT', 'bit', 100001, 1); redis.call('PFADD', 'hll', 'a', 'b', 'c'); redis.call('GEOADD', 'yer', 28.97, 41.01, 'İstanbul')
    for i = 1, 3000 do redis.call('XADD', 'akış', i .. '-1', 'olay', 'değer ' .. i, 'n', i) end
    redis.call('XDEL', 'akış', '2-1', '2999-1')
    redis.call('XGROUP', 'CREATE', 'akış', 'işçiler', '0'); redis.call('XGROUP', 'CREATE', 'akış', 'boşta', '\$'); redis.call('XGROUP', 'CREATECONSUMER', 'akış', 'işçiler', 'tembel')
    redis.call('XADD', 'boş akış', '5-5', 'a', 'b'); redis.call('XDEL', 'boş akış', '5-5')
    redis.call('SET', 'az kaldı', '1', 'PX', 9000)
    return 'OK'" 0
  old_cli XREADGROUP GROUP işçiler ayşe COUNT 1500 STREAMS akış '>'
  old_cli XREADGROUP GROUP işçiler mehmet COUNT 50 STREAMS akış '>'
  old_cli XACK akış işçiler 1-1 3-1
  old_cli -n 3 SET başka-veritabanı 3
  old_cli HSET alanlı a 1 b 2 c 3
  old_cli HEXPIRE alanlı 5000 FIELDS 1 b # refused by 7.2, which has no field expiry
}

counting() { [ "$(old_cli GET sayaç)" -gt 0 ]; }

test_redis() { # <image> <method>
  local image=$1 before keys pid extra=()
  echo "== $image to redis:8-alpine"
  rm -rf "$scratch/redis"
  docker rm -fv $old >/dev/null 2>&1 || true
  if [ "$2" = rebuild ]; then # this one has no REDIS_PASSWORD variable
    (umask 077; printf '%s\n' "$secret" >"$scratch/password")
    extra=(--password-file "$scratch/password")
    docker run -d --name $old --network $net --memory 1g "$image" redis-server --requirepass "$secret" --appendonly yes >/dev/null
  else
    docker run -d --name $old --network $net --memory 1g -e REDIS_PASSWORD "$image" redis-server --requirepass "$secret" --appendonly yes >/dev/null
  fi
  wait_for old_cli ping
  seed_redis >/dev/null
  engine_redis
  pass "seeded $(old_cli INFO memory | tr -d '\r' | sed -n 's/^used_memory_human://p')"

  works "plan" rd plan --from $old --to $new ${extra[@]+"${extra[@]}"}
  grep -q "method: $2" "$scratch/out" || fail "another method than $2"
  works "dry run" rd copy --from $old --to $new ${extra[@]+"${extra[@]}"}
  is "a dry run writes nothing" "$(new_cli DBSIZE)" 0
  refused "source and target swapped" 'managed by the engine' rd copy --from $new --to $old --write
  [ "$2" = dump ] || refused "no password for the old container" 'refuses the password' rd copy --from $old --to $new --write

  docker run -d --name dv-tasima-client --network $net -e REDISCLI_AUTH redis:7-alpine redis-cli -h $old -r -1 -i 0.1 INCR sayaç >/dev/null
  wait_for counting
  refused "a connected client" 'clients are connected' rd copy --from $old --to $new --write ${extra[@]+"${extra[@]}"}
  refused "a client that writes during the copy" 'not identical' rd copy --from $old --to $new --write --allow-clients ${extra[@]+"${extra[@]}"}
  no_marker redis "no done marker after a copy that differs"
  docker rm -f dv-tasima-client >/dev/null
  refused "a target that is not empty" 'not empty' rd copy --from $old --to $new --write ${extra[@]+"${extra[@]}"}

  engine_redis
  new_cli SET yabancı 1 >/dev/null
  refused "a target filled by somebody else is never wiped" 'nothing is wiped' rd copy --from $old --to $new --write --wipe-partial ${extra[@]+"${extra[@]}"}
  new_cli FLUSHALL >/dev/null
  "$here/move-redis.sh" copy --from $old --to $new --write --dir "$scratch/redis" ${extra[@]+"${extra[@]}"} >/dev/null 2>&1 & pid=$!
  for _ in $(seq 1 600); do keys=$(new_cli DBSIZE); [ "$keys" -gt 500 ] && break; sleep 0.02; done
  kill -9 $pid; docker exec $new pkill -9 redis-cli || true; wait $pid 2>/dev/null || true
  sleep 1
  keys=$(new_cli DBSIZE)
  [ "$keys" -gt 0 ] && [ "$keys" -lt 60000 ] || fail "the copy was not cut off in the middle ($keys keys)"
  no_marker redis "no done marker after a killed copy ($keys keys had arrived)"
  refused "the rest of a killed copy is not taken for data" 'wipe-partial' rd copy --from $old --to $new --write ${extra[@]+"${extra[@]}"}
  before=$SECONDS
  works "copy after the killed one" rd copy --from $old --to $new --write --wipe-partial ${extra[@]+"${extra[@]}"}
  echo "     copy with verification took $((SECONDS - before))s: $(grep identical: "$scratch/out")"
  works "a second run does nothing" rd copy --from $old --to $new --write ${extra[@]+"${extra[@]}"}
  docker restart $new >/dev/null; wait_for docker exec $new redis-cli ping
  works "verify after a restart of the target" rd verify --from $old --to $new ${extra[@]+"${extra[@]}"}
  new_cli HSET özet alan5 6 >/dev/null
  refused "verify sees one changed field" ' hash ' rd verify --from $old --to $new ${extra[@]+"${extra[@]}"}

  refused "two databases do not go back into one" 'exactly one database' rd back --from $new --to $old --to-db 5 --write ${extra[@]+"${extra[@]}"}
  new_cli -n 3 FLUSHDB >/dev/null
  [ "$image" != redis:7.2 ] || new_cli DEL alanlı >/dev/null
  before=$SECONDS
  works "way back" rd back --from $new --to $old --to-db 5 --write ${extra[@]+"${extra[@]}"}
  echo "     the way back took $((SECONDS - before))s"
  is "the change is in the new database" "$(old_cli -n 5 HGET özet alan5)" 6
  is "the original is untouched" "$(old_cli HGET özet alan5)" 5
  refused "way back into a filled database" 'not empty' rd back --from $new --to $old --to-db 0 --write ${extra[@]+"${extra[@]}"}
  docker rm -fv $old $new >/dev/null
}

### Volume

in_volume() { docker run --rm -i --name dv-tasima-seed --network none --user 0:0 --entrypoint bash -v "$1:/v" postgres:18-trixie -euc "cd /v; $2"; }

test_volume() {
  local from=dv-tasima-oldvol to=dv-tasima-engine_app_data before uid=0b0f8a52-4a7e-4d0f-9f1e-3f0d3c1b2a10
  echo "== volume"
  docker volume create $from >/dev/null
  in_volume $from '
    mkdir -p uploads/şehir "boşluklu ad" .gizli/derin; for i in $(seq 1 3000); do echo "dosya $i" >"uploads/$i.txt"; done
    head -c 40000000 /dev/urandom >uploads/büyük.bin
    printf x >"satır
sonu"; printf x >"-rf"; printf x >"\$(id);\`id\`*?"; printf x >$'"'"'bozuk\xff\xfeutf8'"'"'; : >boş; printf x >"sonda boşluk "
    ln -s ../yok kırık; ln -s uploads/1.txt bağ; ln uploads/1.txt sert; ln -s /etc/passwd dışarı
    truncate -s 50M seyrek; mkfifo boru; mkdir boş-dizin
    chown -R 1000:1000 uploads; chown 33:70 "boşluklu ad"; chown 12345:54321 boş; chown -h 999:1000 kırık
    chmod 0600 boş; chmod 4755 ./-rf; chmod 1777 boş-dizin; chmod 2750 .gizli; chmod 000 "sonda boşluk "
    touch -d "2001-02-03 04:05:06" uploads/7.txt .gizli/derin; chown 1001:1001 .; chmod 0750 .
    perl -e "require qq(syscall.ph); my (\$p, \$n, \$v) = (qq(uploads/7.txt), qq(user.not), qq(değer\0x)); syscall(&SYS_setxattr, \$p, \$n, \$v, length \$v, 0) == 0 or die \$!"'
  docker run -d --name $old --network none -v $from:/data busybox:1 sleep 3600 >/dev/null
  works "plan" vol plan --from $from --to $to
  refused "a running source container" 'in use by a running container' vol copy --from $from --to $to --workload app --uid $uid --write
  docker stop -t 0 $old >/dev/null
  refused "an engine volume without its labels" 'give --workload and --uid' vol copy --from $from --to $to --write
  refused "an engine volume of another workload" 'not a volume of workload' vol copy --from $from --to $to --workload other --uid $uid --write
  refused "source and target are one" 'same volume' vol copy --from $from --to $from --write
  refused "a source that does not exist" 'does not exist' vol copy --from dv-tasima-none --to $to --write
  works "dry run" vol copy --from $from --to $to --workload app --uid $uid
  if docker volume inspect $to >/dev/null 2>&1; then fail "the dry run created the volume"; fi

  "$here/move-volume.sh" copy --from $from --to $to --workload app --uid $uid --write --dir "$scratch/volume" >/dev/null 2>&1 & pid=$!
  for _ in $(seq 1 600); do docker exec "dv-tasima-move-$pid" test -e /to/uploads >/dev/null 2>&1 && break; sleep 0.02; done
  docker kill "dv-tasima-move-$pid" >/dev/null || fail "the copy was over before the kill"
  kill -9 $pid 2>/dev/null || true; wait $pid 2>/dev/null || true
  sleep 1
  no_marker volume "no done marker after a killed copy"
  refused "the rest of a killed copy is not taken for data" 'wipe-partial' vol copy --from $from --to $to --write
  before=$SECONDS
  works "copy after the killed one" vol copy --from $from --to $to --write --wipe-partial
  echo "     copy with verification took $((SECONDS - before))s: $(grep files, "$scratch/out")"
  is "the engine's labels are on the volume" "$(docker volume inspect -f '{{index .Labels "dv-tasima.workload"}} {{index .Labels "dv-tasima.uid"}}' $to)" "app $uid"
  works "a second run does nothing" vol copy --from $from --to $to --write
  works "verify" vol verify --from $from --to $to
  for change in 'chown 0:0 uploads/3.txt' 'chmod 0644 boş' 'printf DOSYA | dd of=uploads/9.txt conv=notrunc status=none; touch -r uploads/8.txt uploads/9.txt' \
    'perl -e "require qq(syscall.ph); my (\$p, \$n) = (qq(uploads/7.txt), qq(user.not)); syscall(&SYS_removexattr, \$p, \$n) == 0 or die \$!"' 'ln -sfn uploads/2.txt bağ' 'rm boş; mkdir boş'; do
    in_volume $to "$change" 2>/dev/null
    refused "verify sees: ${change%% *}" '^different' vol verify --from $from --to $to
  done
  refused "a target that is not empty" 'nothing is wiped' vol copy --from $from --to $to --write --wipe-partial
  works "way back into a new volume" vol copy --from $to --to dv-tasima-back --write
  docker rm -fv $old >/dev/null
  docker volume rm $from $to dv-tasima-back >/dev/null
}

case ${1:-all} in all | postgres | redis | volume) ;; *) echo "usage: test.sh [postgres|redis|volume]"; exit 2 ;; esac
remove_all || true
docker network create --internal $net >/dev/null
watch_processes &
[ "${1:-all}" != all ] && [ "$1" != volume ] || test_volume
if [ "${1:-all}" = all ] || [ "$1" = redis ]; then
  test_redis redis:7.2 dump
  test_redis redis:7-alpine dump
  test_redis valkey/valkey:9-alpine rebuild
fi
if [ "${1:-all}" = all ] || [ "$1" = postgres ]; then
  test_postgres 16
  test_postgres 18
fi
[ -s "$scratch/processes" ] || fail "the process list was never read"
if grep -q "$secret" "$log" "$scratch/processes"; then fail "a password was printed or was in a process list"; fi
pass "no password in any output or process list ($(sort -u "$scratch/processes" | wc -l | tr -d ' ') command lines seen)"
echo "all $passed checks passed in ${SECONDS}s"
