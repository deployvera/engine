#!/bin/sh
# SPDX-License-Identifier: FSL-1.1-ALv2
# Backs up the engine schema (desired state, releases, tokens, audit log, environment variables)
# with pg_dump, keeps the newest ENGINE_BACKUP_KEEP dumps and prints the path of the new one.
#
#   ENGINE_BACKUP_DIR   where dumps go (required)
#   ENGINE_BACKUP_KEEP  how many dumps to keep (default 30: a month of daily backups)
#
# Connection: the standard libpq variables (PGHOST, PGPORT, PGUSER, PGDATABASE, PGSSLMODE,
# PGSSLROOTCERT, and PGPASSWORD or a ~/.pgpass file), so no password appears on a command line.
#
# The dump holds environment variables, in clear text unless ENGINE_SECRET_KEY_FILE is set: it is
# created readable by its owner only, and whatever copies it off the machine must encrypt it in
# transit and at rest. The key file is not part of it: back that up separately.
set -eu
umask 077

dir=${ENGINE_BACKUP_DIR:?set ENGINE_BACKUP_DIR}
keep=${ENGINE_BACKUP_KEEP:-30}
case $keep in
    '' | *[!0-9]* | 0) echo "ENGINE_BACKUP_KEEP must be a positive number" >&2; exit 2 ;;
esac

mkdir -p "$dir"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
partial="$dir/.engine-$stamp.partial"
final="$dir/engine-$stamp.dump"
trap 'rm -f "$partial"' EXIT

pg_dump --format=custom --schema=engine --no-owner --no-privileges > "$partial"
# A dump that cannot even be listed is not a backup.
pg_restore --list < "$partial" > /dev/null
mv "$partial" "$final"

# Names sort by time, so the oldest are the first after the newest $keep.
ls -1 "$dir"/engine-*.dump | sort -r | tail -n +"$((keep + 1))" | while read -r old; do
    rm -f -- "$old"
done
echo "$final"
