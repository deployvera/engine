#!/bin/sh
# SPDX-License-Identifier: FSL-1.1-ALv2
# Proves a backup can be restored: loads a dump into a throw-away database, checks that the engine
# schema came back, compares it with the live one and drops the database again. Nothing in the
# live database is touched. Run it after every backup (or at least weekly): a backup nobody has
# restored is a hope, not a backup.
#
#   restore-rehearsal.sh [DUMP]   default: the newest engine-*.dump in ENGINE_BACKUP_DIR
#   ENGINE_REHEARSAL_STRICT=1     also fail when a table's row count differs from the live one
#                                 (only meaningful when nothing writes between backup and rehearsal)
#
# Connection: standard libpq variables as in backup.sh; the role needs CREATEDB. The live database
# is the one named by PGDATABASE.
#
# To restore for real: create an empty database, `pg_restore --no-owner -d NAME < DUMP`, run
# engine-migrate against it (a dump from an older schema is brought up to date) and point
# ENGINE_DATABASE_URL at it. Encrypted values also need the key file (ENGINE_SECRET_KEY_FILE), which
# is not in the dump; this rehearsal does not check it. See docs/operations.md.
set -eu
umask 077

fail() { echo "rehearsal FAILED: $*" >&2; exit 1; }

dump=${1:-}
if [ -z "$dump" ]; then
    dir=${ENGINE_BACKUP_DIR:?give a dump file or set ENGINE_BACKUP_DIR}
    dump=$(ls -1 "$dir"/engine-*.dump 2>/dev/null | sort | tail -n 1) || true
fi
[ -n "$dump" ] && [ -f "$dump" ] || fail "no dump found"

scratch="engine_rehearsal_$$"
started=$(date +%s)
# One query in the live database (the one the PG* variables name) or in the scratch one.
live_query() { psql -X -At -v ON_ERROR_STOP=1 -c "$1"; }
scratch_query() { PGDATABASE=$scratch psql -X -At -v ON_ERROR_STOP=1 -c "$1"; }

psql -X -q -v ON_ERROR_STOP=1 -c "CREATE DATABASE $scratch"
cleanup() {
    psql -X -q -c "DROP DATABASE IF EXISTS $scratch" > /dev/null 2>&1 \
        || echo "could not drop $scratch; drop it by hand" >&2
}
trap cleanup EXIT

PGDATABASE=$scratch pg_restore --no-owner --no-privileges --exit-on-error -d "$scratch" < "$dump" \
    || fail "pg_restore rejected $dump"

version=$(scratch_query "SELECT COALESCE(max(version), 0) FROM engine.schema_version") \
    || fail "the restored database has no engine schema"
[ "$version" -ge 1 ] || fail "the restored schema_version table is empty"
live=$(live_query "SELECT COALESCE(max(version), 0) FROM engine.schema_version" 2>/dev/null) \
    || live=none
echo "schema version: restored $version, live $live"
if [ "$live" != none ] && [ "$version" -lt "$live" ]; then
    echo "note: the dump is from an older schema; run engine-migrate after restoring it"
fi

tables=$(scratch_query "SELECT table_name FROM information_schema.tables
                        WHERE table_schema = 'engine' ORDER BY 1")
[ -n "$tables" ] || fail "the restored database has no engine tables"
count=0
for table in $tables; do
    restored=$(scratch_query "SELECT count(*) FROM engine.\"$table\"")
    now=$(live_query "SELECT count(*) FROM engine.\"$table\"" 2>/dev/null) || now=n/a
    echo "  $table: restored $restored, live $now"
    if [ "${ENGINE_REHEARSAL_STRICT:-0}" = 1 ] && [ "$restored" != "$now" ]; then
        fail "$table differs from the live database"
    fi
    count=$((count + 1))
done
echo "rehearsal ok: $dump restored $count tables in $(($(date +%s) - started)) s"
