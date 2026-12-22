# SPDX-License-Identifier: FSL-1.1-ALv2
# shellcheck shell=bash disable=SC2015,SC2016,SC2034
# Shared by move-postgres.sh, move-redis.sh and move-volume.sh (docs/data-move.md). Sourced only.

umask 077
export LC_ALL=C

dir=/var/backups/engine-move
write=0 allow_clients=0 accept_extras=0 wipe_partial=0
from='' to='' db='' new_db='' to_db='' password_file='' workload='' uid=''
# Free space that must be left after a copy: the disk is shared with live applications.
min_free_kb=${MOVE_MIN_FREE_KB:-5242880}

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
need_value() { [ $# -ge 2 ] && [ -n "$2" ] || die "$1 needs a value"; }

parse() {
  verb=${1:-}
  [ $# -gt 0 ] && shift
  while [ $# -gt 0 ]; do
    case $1 in
      --write) write=1; shift; continue ;;
      --allow-clients) allow_clients=1; shift; continue ;;
      --accept-extras) accept_extras=1; shift; continue ;;
      --wipe-partial) wipe_partial=1; shift; continue ;;
    esac
    need_value "$@"
    case $1 in
      --from) from=$2 ;;
      --to) to=$2 ;;
      --db) db=$2 ;;
      --new-db) new_db=$2 ;;
      --to-db) to_db=$2 ;;
      --password-file) password_file=$2 ;;
      --workload) workload=$2 ;;
      --uid) uid=$2 ;;
      --dir) dir=$2 ;;
      *) die "unknown option $1" ;;
    esac
    shift 2
  done
}

matches() { [[ $1 =~ $2 ]]; }

# MOVE_REHEARSAL=1 is for test.sh: it accepts throwaway names only, needs no root, and reads the
# engine's labels under another prefix, so that a running engine never adopts the test containers.
if [ "${MOVE_REHEARSAL:-0}" = 1 ]; then
  label=dv-tasima
  old_name='^dv-tasima-[a-z0-9-]{1,40}$'
  engine_name=$old_name
  volume_name='^dv-tasima-[A-Za-z0-9_.-]{1,100}$'
  engine_volume='^dv-tasima-engine_[a-z0-9-]+_[a-z0-9-]+$'
else
  label=engine
  old_name='^[a-z0-9]{24}$'
  engine_name='^engine-[a-z0-9][a-z0-9-]{0,62}-r[0-9]{1,18}$'
  volume_name='^[A-Za-z0-9][A-Za-z0-9_.-]{1,200}$'
  engine_volume='^engine_[a-z0-9-]+_[a-z0-9-]+$'
  [ "$(id -u)" = 0 ] || die "run as root"
fi

inspect() { docker inspect --type container -f "$2" "$1" 2>/dev/null; }

is_running() {
  [ "$(inspect "$1" '{{.State.Running}}')" = true ] || die "container $1 is not running (or does not exist)"
}

# A container of the old platform: right name, running, not managed by the engine.
check_old() {
  matches "$1" "$old_name" || die "not a name of an old database container: $1"
  is_running "$1"
  [ -z "$(inspect "$1" "{{index .Config.Labels \"$label.managed\"}}")" ] || die "$1 is managed by the engine"
}

# A container of the engine: right name, labels, and its data on a volume that carries its label.
check_engine() {
  local id volume
  matches "$1" "$engine_name" || die "not a name of an engine container: $1"
  is_running "$1"
  [ "$(inspect "$1" "{{index .Config.Labels \"$label.managed\"}}")" = true ] || die "$1 is not managed by the engine"
  id=$(inspect "$1" "{{index .Config.Labels \"$label.workload\"}}")
  volume=$(data_volume "$1")
  matches "$volume" "$engine_volume" || die "$1 does not keep its data on an engine volume"
  [ "$(docker volume inspect -f "{{index .Labels \"$label.workload\"}}" "$volume")" = "$id" ] \
    || die "volume $volume does not belong to workload $id"
}

data_volume() { inspect "$1" '{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}}{{end}}{{end}}'; }

# Survives a deploy, unlike the container's id: the volume and the moment it was created.
volume_identity() { docker volume inspect -f '{{.Name}} {{.CreatedAt}}' "$1"; }

# --dir holds dumps and markers: owned by the caller, closed to everybody else, no symlink.
open_dir() {
  matches "$dir" '^/' || die "--dir must be absolute"
  mkdir -p "$dir"
  [ ! -L "$dir" ] && [ -O "$dir" ] || die "$dir must be a real directory owned by the caller"
  chmod 700 "$dir"
  mkdir -p "$dir/state"
  marker="$dir/state/$1-$from-$to"
  if command -v flock >/dev/null; then
    exec 9>"$dir/state/$1-$to.lock"
    flock -n 9 || die "another run is writing to $to"
  fi
}

# `started` allows --wipe-partial; `verified` is the only "done" there is.
mark_started() { rm -f "$marker.verified"; printf '%s\n' "$1" >"$marker.started"; }
mark_verified() {
  printf '%s\n%s\n' "$1" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$marker.tmp"
  mv "$marker.tmp" "$marker.verified"
  rm -f "$marker.started"
}
already_verified() {
  [ -f "$marker.verified" ] && [ "$(head -n 1 "$marker.verified")" = "$1" ] || return 1
  say "already copied and verified at $(tail -n 1 "$marker.verified"); nothing to do"
}
was_started() { [ -f "$marker.started" ] && [ "$(cat "$marker.started")" = "$1" ]; }

is_number() { matches "$1" '^[0-9]+$'; }

# need_space <what> <free kb> <needed kb>
need_space() {
  is_number "$2" && is_number "$3" || die "could not read the free space of $1"
  say "disk: $1 has $(($2 / 1024)) MB free, the copy needs about $(($3 / 1024)) MB"
  [ "$2" -ge "$(($3 + min_free_kb))" ] || die "not enough free space on $1 ($((min_free_kb / 1024)) MB must stay free)"
}

container_free_kb() { docker exec "$1" df -Pk "$2" | awk 'NR > 1 { kb = $4 } END { print kb }'; }

# show_diff <a> <b>: prints at most 40 differing lines and fails if there are any.
show_diff() {
  local lines
  if cmp -s "$1" "$2"; then return 0; fi
  # `diff` answers 1 for "different"; the subshell keeps that from ending the script.
  lines=$(diff "$1" "$2" | grep '^[<>]' || true)
  say "DIFFERENT: $(printf '%s\n' "$lines" | wc -l | tr -d ' ') lines ( < source, > target )"
  printf '%s\n' "$lines" | awk 'NR <= 40'
  return 1
}

dry_run() {
  [ "$write" = 0 ] || return 1
  say "dry run: every check passed, nothing was written. Add --write to copy."
}

workspace() {
  work=$(mktemp -d "${TMPDIR:-/tmp}/engine-move.XXXXXX")
  trap 'cleanup' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM HUP
}
cleanup() { rm -rf -- "$work"; }
