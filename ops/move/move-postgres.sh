#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Copies one Postgres database from a Coolify container into an empty engine database, compares
# the two, and copies it back into a NEW database of the old container (docs/data-move.md).
#
#   move-postgres.sh plan   --from <coolify uuid> [--to <engine container>] [--db NAME]
#   move-postgres.sh copy   --from <coolify uuid> --to <engine container> [--db NAME] [--write]
#                           [--allow-clients] [--accept-extras] [--wipe-partial] [--dir DIR]
#   move-postgres.sh verify --from <coolify uuid> --to <engine container> [--db NAME] [--dir DIR]
#   move-postgres.sh back   --from <engine container> --to <coolify uuid> --new-db NAME [--write]
#                           [--allow-clients] [--accept-extras] [--dir DIR]
#
# Without --write nothing is written to a database. No password is needed or read: psql, pg_dump
# and pg_restore run inside the containers, over the local socket.
# `a && b || die`: b is a test here, never a command. Scripts for the containers are single-quoted.
# shellcheck disable=SC2015,SC2016
set -euo pipefail
# shellcheck source=ops/move/lib.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

engine_db=postgres # what the engine's connection URL names

# in_pg <container> <program> <args...>: as the container's own superuser. PGPASSWORD only serves an
# old container whose pg_hba.conf asks for one on the socket; it stays in the container's environment.
in_pg() {
  local container=$1
  shift
  docker exec -i "$container" sh -c 'export PGUSER="${POSTGRES_USER:-postgres}" PGPASSWORD="${POSTGRES_PASSWORD:-}"
    export PGOPTIONS="-c statement_timeout=0 -c lock_timeout=60s -c idle_in_transaction_session_timeout=0"
    exec "$@"' sh "$@"
}
# SQL on stdin.
sql() { in_pg "$1" psql -X -w -qAt -v ON_ERROR_STOP=1 -d "$2"; }
sql_ro() { { say 'set default_transaction_read_only = on;'; cat; } | sql "$1" "$2"; }

major() { local v; v=$(sql_ro "$1" "$2" <<<'show server_version_num;'); say $((v / 10000)); }

# Whoever is connected from outside the container. Health checks and this script use the socket
# or loopback. A background worker has no address either.
clients() {
  sql_ro "$1" "$2" <<'SQL'
select count(*) from pg_stat_activity
 where datname = current_database() and backend_type = 'client backend'
   and client_addr is not null and not (client_addr <<= '127.0.0.0/8' or client_addr = '::1');
SQL
}

no_clients() {
  local n
  n=$(clients "$1" "$2")
  say "clients: $n connected to $1"
  [ "$n" = 0 ] || [ "$allow_clients" = 1 ] || die "$n clients are connected to $1: stop them, or rehearse with --allow-clients"
}

# Objects somebody made in a database. 0 means empty.
objects() {
  sql_ro "$1" "$2" <<'SQL'
with ns as (select oid from pg_namespace where nspname !~ '^pg_' and nspname <> 'information_schema')
select (select count(*) from pg_class where relnamespace in (select oid from ns))
     + (select count(*) from pg_proc where pronamespace in (select oid from ns))
     + (select count(*) from pg_type where typnamespace in (select oid from ns))
     + (select count(*) from ns) - (select count(*) from pg_namespace where nspname = 'public')
     + (select count(*) from pg_extension where extname <> 'plpgsql')
     + (select count(*) from pg_largeobject_metadata);
SQL
}

encoding() { sql_ro "$1" "$2" <<<"select pg_encoding_to_char(encoding) from pg_database where datname = current_database();"; }
collation() { sql_ro "$1" "$2" <<<"select concat_ws(' ', datlocprovider, datcollate, datctype) from pg_database where datname = current_database();"; }

# What a dump of one database leaves behind, or what the engine's single link cannot serve.
extras() {
  sql_ro "$1" "$2" <<'SQL' || return 1
select 'database that stays behind: ' || to_json(datname::text) || ' (' || pg_size_pretty(pg_database_size(oid)) || ')'
  from pg_database where datname <> current_database() and datname <> 'postgres' and not datistemplate;
select 'role that stays behind: ' || to_json(rolname::text)
  from pg_roles where rolname !~ '^pg_' and rolname <> current_user;
select 'setting that stays behind (alter database/role ... set): ' || to_json(split_part(c, '=', 1))
  from pg_db_role_setting s, unnest(setconfig) c
 where s.setdatabase = 0 or s.setdatabase = (select oid from pg_database where datname = current_database());
select 'subscription, arrives disabled: ' || to_json(subname::text)
  from pg_subscription where subdbid = (select oid from pg_database where datname = current_database());
select 'foreign server, may be unreachable from the other side: ' || to_json(srvname::text) from pg_foreign_server;
SQL
  if [ "$2" != postgres ] && [ "$(objects "$1" postgres)" != 0 ]; then
    say 'database that stays behind: "postgres" (it is not empty)'
  fi
}

extensions() { sql_ro "$1" "$2" <<<"select extname from pg_extension order by 1;" | sort; }

# One line per fact, the same on two databases with the same content, read in one snapshot. Rows
# count as (number, sum of a 64-bit hash of each row's text). Names go through to_json, so a control
# character in one cannot reach the operator's terminal; code and defaults appear as md5 only.
# Not compared: owners, grants, comments, statistics.
facts() {
  local version="extversion"
  [ "$accept_extras" = 0 ] || version="'(version not compared)'"
  { say "\\set extversion $version"; cat <<'SQL'; } | sql_ro "$1" "$2" | sort
begin isolation level repeatable read;
set local search_path = pg_catalog;
set local timezone = 'UTC';
set local datestyle = 'ISO, YMD';
set local intervalstyle = 'postgres';
set local extra_float_digits = 1;
set local bytea_output = 'hex';
\set user 'n.nspname !~ \'^pg_\' and n.nspname <> \'information_schema\''
select 'schema|' || to_json(n.nspname::text) from pg_namespace n where :user;
select 'extension|' || to_json(extname::text) || '|' || :extversion from pg_extension;
select 'relation|' || to_json(c.oid::regclass::text) || '|' || concat_ws('|', c.relkind, c.relpersistence, c.relrowsecurity, c.relforcerowsecurity, c.reloptions)
  from pg_class c join pg_namespace n on n.oid = c.relnamespace where :user and c.relkind <> 'c';
select 'column|' || to_json(a.attrelid::regclass::text) || '|' || to_json(a.attname::text) || '|' || concat_ws('|', format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attidentity, a.attgenerated, a.attcollation::regcollation, md5(pg_get_expr(d.adbin, d.adrelid)))
  from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace
  left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
 where :user and a.attnum > 0 and not a.attisdropped and c.relkind in ('r', 'p', 'v', 'm', 'f', 'c');
select 'constraint|' || to_json(coalesce(nullif(conrelid, 0)::regclass::text, contypid::regtype::text)) || '|' || to_json(conname::text) || '|' || convalidated || '|' || to_json(pg_get_constraintdef(o.oid))
  from pg_constraint o join pg_namespace n on n.oid = o.connamespace where :user;
select 'index|' || to_json(pg_get_indexdef(i.indexrelid)) || '|' || i.indisvalid
  from pg_index i join pg_class c on c.oid = i.indexrelid join pg_namespace n on n.oid = c.relnamespace where :user;
select 'trigger|' || to_json(t.tgrelid::regclass::text) || '|' || to_json(t.tgname::text) || '|' || t.tgenabled::text || '|' || md5(pg_get_triggerdef(t.oid))
  from pg_trigger t join pg_class c on c.oid = t.tgrelid join pg_namespace n on n.oid = c.relnamespace where :user and not t.tgisinternal;
select 'policy|' || to_json(format('%I.%I %I', schemaname, tablename, policyname)) || '|' || md5(concat_ws('|', permissive, roles, cmd, qual, with_check)) from pg_policies;
select 'view|' || to_json(c.oid::regclass::text) || '|' || md5(pg_get_viewdef(c.oid))
  from pg_class c join pg_namespace n on n.oid = c.relnamespace where :user and c.relkind in ('v', 'm');
select 'function|' || to_json(p.oid::regprocedure::text) || '|' || md5(case when p.prokind = 'a' then 'aggregate' else pg_get_functiondef(p.oid) end)
  from pg_proc p join pg_namespace n on n.oid = p.pronamespace where :user;
select 'enum|' || to_json(enumtypid::regtype::text) || '|' || md5(string_agg(enumlabel, ',' order by enumsortorder)) from pg_enum group by enumtypid;
select 'domain|' || to_json(t.oid::regtype::text) || '|' || format_type(t.typbasetype, t.typtypmod) || '|' || t.typnotnull
  from pg_type t join pg_namespace n on n.oid = t.typnamespace where :user and t.typtype = 'd';
select 'sequence|' || to_json(seqrelid::regclass::text) || '|' || concat_ws('|', seqtypid::regtype, seqstart, seqincrement, seqmax, seqmin, seqcache, seqcycle) from pg_sequence;
select 'publication|' || to_json(pubname::text) from pg_publication;
select 'event trigger|' || to_json(evtname::text) || '|' || evtenabled::text from pg_event_trigger;
select 'large objects|' || count(*) || '|' || coalesce(sum(length(lo_get(oid))), 0) || '|' || coalesce(sum(hashtextextended(oid || md5(lo_get(oid)), 0)::numeric), 0) from pg_largeobject_metadata;
select format('select %L || last_value || %L || is_called from %s', 'sequence value|' || to_json(seqrelid::regclass::text) || '|', '|', seqrelid::regclass) from pg_sequence \gexec
select format('select %L || count(*) || %L || coalesce(sum(hashtextextended((t.*)::text, 0)::numeric), 0) from only %s t', 'rows|' || to_json(c.oid::regclass::text) || '|', '|', c.oid::regclass)
  from pg_class c join pg_namespace n on n.oid = c.relnamespace where :user and c.relkind = 'r' \gexec
select format('select %L || count(*) from %s', 'rows of materialized view|' || to_json(c.oid::regclass::text) || '|', c.oid::regclass)
  from pg_class c join pg_namespace n on n.oid = c.relnamespace where :user and c.relkind = 'm' and c.relispopulated \gexec
commit;
SQL
}

# compare <container> <db> <container> <db>: 0 when identical. Both sides are read at the same time.
compare() {
  local reader
  facts "$1" "$2" >"$work/a" &
  reader=$!
  facts "$3" "$4" >"$work/b" || die "could not read $3"
  wait "$reader" || die "could not read $1"
  # Empty output would compare as equal.
  [ "$(cat "$work/a" "$work/b" | grep -c '^large objects|')" = 2 ] || die "an incomplete reading"
  show_diff "$work/a" "$work/b" || return 1
  say "identical: $(grep -c '^rows|' "$work/a") tables with $(awk -F'|' '/^rows\|/ { n += $(NF - 1) } END { printf "%.0f", n }' "$work/a") rows," \
    "$(grep -c '^sequence value|' "$work/a" || true) sequences, $(grep -c '^constraint|' "$work/a" || true) constraints," \
    "$(grep -c '^index|' "$work/a" || true) indexes, $(awk -F'|' '/^large objects\|/ { print $2 }' "$work/a") large objects"
}

size_kb() { sql_ro "$1" "$2" <<<'select pg_database_size(current_database()) / 1024;'; }

# The database's files plus its WAL on the target, and the dump in --dir. Counted together because
# both usually sit on one disk.
check_space() {
  local kb
  kb=$(size_kb "$1" "$2")
  need_space "the target's data directory" "$(container_free_kb "$3" /var/lib/postgresql)" $((kb * 3))
  need_space "$dir" "$(df -Pk "$dir" | awk 'NR == 2 { print $4 }')" "$kb"
}

check_extras() {
  local found
  found=$(extras "$1" "$2") || die "could not read the roles and databases of $1"
  [ "$(collation "$1" "$2")" = "$(collation "$3" "$4")" ] \
    || found="$found"$'\n'"sort order differs: $(collation "$1" "$2") against $(collation "$3" "$4")"
  [ -n "$found" ] || return 0
  say "$found"
  [ "$accept_extras" = 1 ] || die "the items above do not arrive as they are: read them, then repeat with --accept-extras"
}

check_versions() {
  local a b missing
  a=$(major "$1" "$2") b=$(major "$3" postgres)
  say "version: Postgres $a on $1, $b on $3"
  [ "$a" = "$b" ] || die "the majors must be the same: a dump of a newer major does not go back"
  [ "$(encoding "$1" "$2")" = UTF8 ] || die "the database is not UTF8"
  sql_ro "$3" postgres <<<'select name from pg_available_extensions;' | sort >"$work/available"
  missing=$(extensions "$1" "$2" | comm -23 - "$work/available")
  [ -z "$missing" ] || die "extensions the target image does not have: $missing"
  # The restore holds a lock on everything it creates until it commits.
  a=$(sql_ro "$1" "$2" <<<"select count(*) from pg_class where oid >= 16384 and relkind <> 't';")
  b=$(sql_ro "$3" postgres <<<"select current_setting('max_locks_per_transaction')::int * (current_setting('max_connections')::int + current_setting('max_prepared_transactions')::int);")
  [ "$a" -lt "$b" ] || die "$a tables, indexes and sequences are too many for one restore transaction on the target ($b locks: raise max_locks_per_transaction)"
}

# dump_and_restore <container> <db> <container> <db>. One transaction: a restore that fails or is
# killed leaves the target as empty as it was.
dump_and_restore() {
  local dump
  dump="$dir/$from-$(date -u +%Y%m%dT%H%M%SZ).dump"
  partial="$dump.partial"
  say "dump: $dump"
  in_pg "$1" pg_dump -w --format=custom --compress=1 --no-owner --no-privileges -d "$2" >"$partial" || die "pg_dump failed"
  mv "$partial" "$dump"
  say "restore: $(($(wc -c <"$dump") / 1048576)) MB"
  in_pg "$3" pg_restore -w --single-transaction --exit-on-error --no-owner --no-privileges -d "$4" <"$dump" \
    || die "pg_restore failed; it runs in one transaction, so nothing of it was kept"
  no_clients "$1" "$2"
  sql "$3" "$4" <<<'analyze;' 2>/dev/null || die "analyze failed"
}

source_db() {
  [ -n "$db" ] || db=$(docker exec "$from" sh -c 'printf %s "${POSTGRES_DB:-${POSTGRES_USER:-postgres}}"')
  # A name with "=" would be read as a connection string.
  matches "$db" '^[A-Za-z0-9_][A-Za-z0-9_.-]{0,62}$' || die "unsupported database name"
}

plan() {
  check_old "$from"
  source_db
  say "source: $from, database $db, $(sql_ro "$from" "$db" <<<'select pg_size_pretty(pg_database_size(current_database()));')," \
    "Postgres $(sql_ro "$from" "$db" <<<'show server_version;'), $(encoding "$from" "$db"), $(collation "$from" "$db")"
  say "clients: $(clients "$from" "$db") connected"
  say "extensions: $(sql_ro "$from" "$db" <<<"select string_agg(extname || ' ' || extversion, ', ' order by extname) from pg_extension;")"
  extras "$from" "$db"
  say "rows per table:"
  sql_ro "$from" "$db" <<'SQL'
set search_path = pg_catalog;
select format('select %L || count(*) from only %s', '  ' || to_json(c.oid::regclass::text) || ' ', c.oid::regclass)
  from pg_class c join pg_namespace n on n.oid = c.relnamespace
 where n.nspname !~ '^pg_' and n.nspname <> 'information_schema' and c.relkind = 'r' order by pg_total_relation_size(c.oid) desc \gexec
select '  large objects ' || count(*) from pg_largeobject_metadata;
SQL
  say "disk: $(($(container_free_kb "$from" /var/lib/postgresql) / 1024)) MB free"
  [ -n "$to" ] || return 0
  check_engine "$to"
  check_versions "$from" "$db" "$to"
  say "target: $to, $(objects "$to" "$engine_db") objects (0 is empty)"
  say "settings with another value on the target:"
  sql_ro "$from" "$db" <<<"select name || '=' || setting from pg_settings where context <> 'internal';" | sort >"$work/a"
  sql_ro "$to" "$engine_db" <<<"select name || '=' || setting from pg_settings where context <> 'internal';" | sort >"$work/b"
  comm -23 "$work/a" "$work/b" | sed 's/=.*//; s/^/  /'
}

copy() {
  local identity wipe=0
  check_old "$from"
  check_engine "$to"
  source_db
  open_dir postgres
  identity="$(volume_identity "$(data_volume "$to")") $db"
  if already_verified "$identity"; then return 0; fi
  check_versions "$from" "$db" "$to"
  if [ "$(objects "$to" "$engine_db")" != 0 ]; then
    [ "$wipe_partial" = 1 ] || die "the target is not empty. If an earlier run did not end with 'done', repeat with --wipe-partial"
    was_started "$identity" || die "the target is not empty, and not by an unfinished run of this script: nothing is wiped"
    wipe=1
  fi
  no_clients "$from" "$db"
  no_clients "$to" "$engine_db"
  check_extras "$from" "$db" "$to" "$engine_db"
  check_space "$from" "$db" "$to"
  if dry_run; then return 0; fi
  mark_started "$identity"
  [ "$wipe" = 0 ] || sql "$to" template1 <<<"drop database $engine_db with (force); create database $engine_db;"
  dump_and_restore "$from" "$db" "$to" "$engine_db"
  compare "$from" "$db" "$to" "$engine_db" || die "the copy is not identical to the source: do not use it"
  mark_verified "$identity"
  say "done: $from is copied to $to and verified"
}

verify() {
  local identity
  check_old "$from"
  check_engine "$to"
  source_db
  open_dir postgres
  identity="$(volume_identity "$(data_volume "$to")") $db"
  if compare "$from" "$db" "$to" "$engine_db"; then mark_verified "$identity"; return 0; fi
  rm -f "$marker.verified"
  exit 1
}

created=0
back() {
  check_engine "$from"
  check_old "$to"
  matches "$new_db" '^[a-z][a-z0-9_]{0,62}$' || die "--new-db needs a name of a-z, 0-9 and _"
  open_dir postgres-back
  db=$engine_db
  [ -z "$(sql_ro "$to" template1 <<<"select 1 from pg_database where datname = '$new_db';")" ] \
    || die "database $new_db exists already in $to: choose a new name"
  check_versions "$from" "$db" "$to"
  no_clients "$from" "$db"
  check_extras "$from" "$db" "$from" "$db"
  check_space "$from" "$db" "$to"
  [ "$(collation "$from" "$db" | cut -c1)" = c ] || die "the engine database does not use the libc locale provider"
  if dry_run; then return 0; fi
  # The names in this statement come from the catalog, quoted by the server that has them.
  sql_ro "$from" "$db" <<<"select format('create database %I template template0 encoding %L locale_provider libc lc_collate %L lc_ctype %L;', '$new_db', pg_encoding_to_char(encoding), datcollate, datctype) from pg_database where datname = current_database();" \
    >"$work/create"
  sql "$to" template1 <"$work/create"
  created=1
  dump_and_restore "$from" "$db" "$to" "$new_db"
  compare "$from" "$db" "$to" "$new_db" || die "the copy is not identical to the engine database"
  created=0
  say "done: the engine database is now database $new_db in $to; the original was not touched"
}

partial=''
cleanup() {
  [ -z "$partial" ] || rm -f -- "$partial"
  # Only a database this very run created.
  if [ "$created" = 1 ]; then sql "$to" template1 <<<"drop database if exists \"$new_db\" with (force);" || true; fi
  rm -rf -- "$work"
}

parse "$@"
workspace
case $verb in
  plan | copy | verify | back) "$verb" ;;
  *) die "usage: move-postgres.sh plan|copy|verify|back --from NAME [--to NAME] (see the head of this file)" ;;
esac
