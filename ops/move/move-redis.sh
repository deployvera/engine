#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Copies a Redis or Valkey container of Coolify into an empty engine Redis, compares the two, and
# copies it back into an EMPTY database number of the old container (docs/data-move.md).
#
#   move-redis.sh plan   --from <coolify uuid> [--to <engine container>]
#   move-redis.sh copy   --from <coolify uuid> --to <engine container> [--write] [--allow-clients]
#                        [--accept-extras] [--wipe-partial] [--dir DIR]
#   move-redis.sh verify --from <coolify uuid> --to <engine container> [--dir DIR]
#   move-redis.sh back   --from <engine container> --to <coolify uuid> --to-db N [--write]
#                        [--allow-clients] [--accept-extras] [--wipe-partial] [--dir DIR]
#
# The password of a container is taken from its own REDIS_PASSWORD, inside the container. If the old
# one has no such variable, --password-file names a 0600 file; it is sent over stdin.
# Without --write nothing is written.
# `a && b || die`: b is a test here, never a command. Scripts for the containers are single-quoted.
# shellcheck disable=SC2015,SC2016
set -euo pipefail
# shellcheck source=ops/move/lib.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

old_password=''

# in_redis <container> <shell script> <args...>: runs the script inside, with the password in the
# environment of redis-cli only. The first line of stdin is the password, the rest is the script's.
in_redis() {
  local container=$1 script=$2 password=''
  shift 2
  [ "$container" != "$old" ] || password=$old_password
  { printf '%s\n' "$password"; cat; } | docker exec -i "$container" sh -c '
    IFS= read -r REDISCLI_AUTH
    [ -n "$REDISCLI_AUTH" ] || REDISCLI_AUTH=${REDIS_PASSWORD:-}
    export REDISCLI_AUTH
    [ -n "$REDISCLI_AUTH" ] || unset REDISCLI_AUTH
    '"$script" sh "$@"
}
cli() { local container=$1; shift; in_redis "$container" 'exec redis-cli -e "$@"' "$@" </dev/null; }

answers() {
  [ "$(cli "$1" PING 2>&1 | head -n 1)" = PONG ] || die "$1 does not answer or refuses the password (the old container: --password-file)"
}

# field <container> <INFO section> <field>
field() { cli "$1" INFO "$2" | tr -d '\r' | awk -F: -v key="$3" '$1 == key { print $2 }'; }
databases() { cli "$1" INFO keyspace | tr -d '\r' | sed -n 's/^db\([0-9]*\):.*/\1/p' | sort -n; }

# Lua, run once per SCAN step on the source, read-only. The first line of the reply is the next
# cursor. `dump` and `rebuild` answer with Redis commands ready for `redis-cli --pipe`, `digest` with
# one line per key.
# - dump: DUMP and RESTORE, exact, for a target that reads the source's dump format.
# - rebuild: the commands that make the same key, for a target that does not.
# - digest: database, sha1 of the name, type, expiry, sha1 of the content. Elements are sorted by
#   their own sha1, so the order of a set or a hash does not matter. Names never leave the server.
# shortcut: a key is handled in memory as a whole, so a key of hundreds of MB needs as much free
# memory again and blocks the source meanwhile; use SSCAN/HSCAN per key if such a key turns up.
read -r -d '' lua <<'LUA' || true
local mode, db = ARGV[1], ARGV[2]
local out = {}
local function call(...) return redis.call(...) end
local function emit(args)
  local parts = { '*' .. #args .. '\r\n' }
  for _, a in ipairs(args) do
    a = tostring(a)
    parts[#parts + 1] = '$' .. #a .. '\r\n' .. a .. '\r\n'
  end
  out[#out + 1] = table.concat(parts)
end
local function int(n) return string.format('%.0f', n) end
-- Field expiry exists from Redis 7.4 and Valkey 9 on.
local function field_expiry(key, fields)
  if #fields == 0 then return {} end
  local all = {}
  for first = 1, #fields, 1000 do
    local last = math.min(first + 999, #fields)
    local r = redis.pcall('HPEXPIRETIME', key, 'FIELDS', last - first + 1, unpack(fields, first, last))
    if r.err then
      if string.find(string.lower(r.err), 'unknown') then return {} end
      error(r.err)
    end
    for i, at in ipairs(r) do all[fields[first + i - 1]] = at end
  end
  return all
end
local function pairs_to_map(list)
  local map = {}
  for i = 1, #list, 2 do map[list[i]] = list[i + 1] end
  return map
end
local function pending(key, group)
  local all, from = {}, '-'
  while true do
    local page = call('XPENDING', key, group, from, '+', 1000)
    for _, p in ipairs(page) do all[#all + 1] = p end
    if #page < 1000 then return all end
    from = '(' .. page[#page][1]
  end
end
local function in_chunks(command, key, items, size)
  for first = 1, #items, size do
    local args = { command, key }
    for i = first, math.min(first + size - 1, #items) do args[#args + 1] = items[i] end
    emit(args)
  end
end

local function rebuild_stream(key)
  local info = pairs_to_map(call('XINFO', 'STREAM', key))
  -- Also makes a stream without entries.
  emit({ 'XGROUP', 'CREATE', key, 'move', '0', 'MKSTREAM' })
  emit({ 'XGROUP', 'DESTROY', key, 'move' })
  for _, e in ipairs(call('XRANGE', key, '-', '+')) do
    local args = { 'XADD', key, e[1] }
    for _, v in ipairs(e[2]) do args[#args + 1] = v end
    emit(args)
  end
  emit({ 'XSETID', key, info['last-generated-id'], 'ENTRIESADDED', int(info['entries-added']),
    'MAXDELETEDID', info['max-deleted-entry-id'] })
  for _, g in ipairs(call('XINFO', 'GROUPS', key)) do
    g = pairs_to_map(g)
    emit({ 'XGROUP', 'CREATE', key, g.name, g['last-delivered-id'], 'ENTRIESREAD',
      g['entries-read'] and int(g['entries-read']) or '-1' })
    for _, c in ipairs(call('XINFO', 'CONSUMERS', key, g.name)) do
      emit({ 'XGROUP', 'CREATECONSUMER', key, g.name, pairs_to_map(c).name })
    end
    for _, p in ipairs(pending(key, g.name)) do
      emit({ 'XCLAIM', key, g.name, p[2], '0', p[1], 'IDLE', int(p[3]), 'RETRYCOUNT', int(p[4]), 'FORCE', 'JUSTID' })
    end
  end
end

local function rebuild(key, kind, expiry)
  emit({ 'DEL', key })
  if kind == 'string' then emit({ 'SET', key, call('GET', key) })
  elseif kind == 'list' then in_chunks('RPUSH', key, call('LRANGE', key, 0, -1), 1000)
  elseif kind == 'set' then in_chunks('SADD', key, call('SMEMBERS', key), 1000)
  elseif kind == 'zset' then
    local items, flipped = call('ZRANGE', key, 0, -1, 'WITHSCORES'), {}
    for i = 1, #items, 2 do flipped[i], flipped[i + 1] = items[i + 1], items[i] end
    in_chunks('ZADD', key, flipped, 1000)
  elseif kind == 'hash' then
    local items, fields = call('HGETALL', key), {}
    in_chunks('HSET', key, items, 1000)
    for i = 1, #items, 2 do fields[#fields + 1] = items[i] end
    for field, at in pairs(field_expiry(key, fields)) do
      if at > 0 then emit({ 'HPEXPIREAT', key, int(at), 'FIELDS', '1', field }) end
    end
  elseif kind == 'stream' then rebuild_stream(key)
  else error('cannot copy a key of type ' .. kind) end
  if expiry > 0 then emit({ 'PEXPIREAT', key, int(expiry) }) end
end

local function digest(key, kind, expiry)
  local sha, parts = redis.sha1hex, {}
  local function add(...)
    local hashes = {}
    for _, v in ipairs({ ... }) do hashes[#hashes + 1] = sha(tostring(v)) end
    parts[#parts + 1] = sha(table.concat(hashes))
  end
  local sorted = kind == 'set' or kind == 'hash'
  if kind == 'string' then add(call('GET', key))
  elseif kind == 'list' then for _, v in ipairs(call('LRANGE', key, 0, -1)) do add(v) end
  elseif kind == 'set' then for _, v in ipairs(call('SMEMBERS', key)) do add(v) end
  elseif kind == 'zset' then
    local items = call('ZRANGE', key, 0, -1, 'WITHSCORES')
    for i = 1, #items, 2 do add(items[i], string.format('%.17g', tonumber(items[i + 1]))) end
  elseif kind == 'hash' then
    local items, fields = call('HGETALL', key), {}
    for i = 1, #items, 2 do fields[#fields + 1] = items[i] end
    local at = field_expiry(key, fields)
    for i = 1, #items, 2 do add(items[i], items[i + 1], int(at[items[i]] or -1)) end
  elseif kind == 'stream' then
    local info = pairs_to_map(call('XINFO', 'STREAM', key))
    add(info['last-generated-id'], int(info['entries-added']), info['max-deleted-entry-id'])
    for _, e in ipairs(call('XRANGE', key, '-', '+')) do add(e[1], unpack(e[2])) end
    for _, g in ipairs(call('XINFO', 'GROUPS', key)) do
      g = pairs_to_map(g)
      add('group', g.name, g['last-delivered-id'], g['entries-read'] and int(g['entries-read']) or '-')
      local names = {}
      for _, c in ipairs(call('XINFO', 'CONSUMERS', key, g.name)) do names[#names + 1] = sha(pairs_to_map(c).name) end
      table.sort(names)
      add('consumers', table.concat(names))
      for _, p in ipairs(pending(key, g.name)) do add('pending', p[1], p[2], int(p[4])) end
    end
  else error('cannot compare a key of type ' .. kind) end
  if sorted then table.sort(parts) end
  out[#out + 1] = db .. ' ' .. sha(key) .. ' ' .. kind .. ' ' .. int(expiry) .. ' ' .. sha(table.concat(parts)) .. '\n'
end

local step = call('SCAN', ARGV[3], 'COUNT', 500)
for _, key in ipairs(step[2]) do
  local kind = call('TYPE', key).ok
  -- An expired key is still listed by SCAN.
  if kind ~= 'none' then
    local expiry = call('PEXPIRETIME', key)
    if mode == 'digest' then digest(key, kind, expiry)
    elseif mode == 'rebuild' then rebuild(key, kind, expiry)
    else emit({ 'RESTORE', key, expiry > 0 and int(expiry) or '0', call('DUMP', key), 'REPLACE', 'ABSTTL' }) end
  end
end
return step[1] .. '\n' .. table.concat(out)
LUA

# walk <container> <mode> <db> <label>: runs the script over every key. The reply is binary, so the shell
# reads the cursor line only and the rest passes on through descriptor 4. `label` is the database
# number that digests show.
walk() {
  in_redis "$1" '
    exec 4>&1
    cursor=0
    while :; do
      cursor=$({ redis-cli -e --raw -n "$3" EVAL_RO "$1" 0 "$2" "$4" "$cursor" 2>/dev/null \
        | { IFS= read -r next; printf %s "$next" >&3; cat >&4; }; } 3>&1)
      case $cursor in
        0) exit 0 ;;
        "" | *[!0-9]*) echo "reading the keys failed: $cursor" >&2; exit 1 ;;
      esac
    done' "$lua" "$2" "$3" "$4" </dev/null
}

# digests <container> <label or empty> <db...>
digests() {
  local container=$1 label=$2 n
  shift 2
  for n in "$@"; do
    walk "$container" digest "$n" "${label:-$n}" || return 1
  done | sed '/^$/d' | sort
}

# compare <container> <label or empty> <dbs> <container> <dbs>: both sides at the same time.
compare() {
  local reader now
  # shellcheck disable=SC2086 # lists of numbers
  digests "$1" "$2" $3 >"$work/a.all" &
  reader=$!
  # shellcheck disable=SC2086
  digests "$4" "" $5 >"$work/b.all" || die "could not read $4"
  wait "$reader" || die "could not read $1"
  # A key that expired while one side was read is on neither side now.
  now=$(cli "$4" TIME | awk 'NR == 1 { printf "%.0f", $1 * 1000 + 1000 }')
  is_number "$now" || die "could not read the time of $4"
  awk -v now="$now" '$4 < 0 || $4 > now' "$work/a.all" >"$work/a"
  awk -v now="$now" '$4 < 0 || $4 > now' "$work/b.all" >"$work/b"
  show_diff "$work/a" "$work/b" \
    || { say "(database, sha1 of the key's name, type, expiry in ms, sha1 of the content)"; return 1; }
  say "identical: $(wc -l <"$work/a" | tr -d ' ') keys ($(awk '{ n[$3]++ } END { for (t in n) printf "%s%s %d", s, t, n[t]; }' s=' ' "$work/a" | sed 's/^ //')), $(awk '$4 > 0' "$work/a" | wc -l | tr -d ' ') with an expiry"
}

version() {
  local v
  v=$(field "$1" server valkey_version)
  if [ -n "$v" ]; then say "valkey $v"; else say "redis $(field "$1" server redis_version)"; fi
}

# A target reads the dump format of its own version and of older ones. Valkey 9 writes format 80
# and later, which no Redis reads.
method() {
  local a b
  a=$(version "$1") b=$(version "$2")
  matches "$a" '^redis [0-9.]+$' && matches "$b" '^redis [0-9.]+$' || { say rebuild; return 0; }
  if [ "$(printf '%s\n%s\n' "$a" "$b" | sort -V | head -n 1)" = "$a" ]; then say dump; else say rebuild; fi
}

# Health checks and this script use loopback.
no_clients() {
  local n
  n=$(cli "$1" CLIENT LIST | awk '/ addr=/ && !/ addr=(127\.0\.0\.1|\[::1\]):/' | wc -l | tr -d ' ')
  say "clients: $n connected to $1"
  [ "$n" = 0 ] || [ "$allow_clients" = 1 ] || die "$n clients are connected to $1: stop them, or rehearse with --allow-clients"
}

# What does not arrive, or behaves differently on the target.
extras() {
  local mine theirs
  cli "$1" ACL USERS | awk 'NF && $0 != "default"' | wc -l | awk '$1 { print $1 " ACL users stay behind" }' || return 1
  [ -z "$(cli "$1" FUNCTION LIST)" ] || say "functions (FUNCTION LOAD) stay behind"
  [ -n "$2" ] || return 0
  mine=$(cli "$1" CONFIG GET maxmemory-policy | tail -n 1) theirs=$(cli "$2" CONFIG GET maxmemory-policy | tail -n 1)
  [ "$mine" = "$theirs" ] || say "eviction policy $mine against $theirs on the target (with noeviction, writes fail when it is full)"
}

check() {
  local found used limit there
  say "versions: $(version "$1") to $(version "$2"), method $(method "$1" "$2")"
  no_clients "$1"
  found=$(extras "$1" "$2") || die "could not read the settings of $1"
  if [ -n "$found" ]; then
    say "$found"
    [ "$accept_extras" = 1 ] || die "read the items above, then repeat with --accept-extras"
  fi
  used=$(field "$1" memory used_memory) limit=$(field "$2" memory maxmemory) there=$(field "$2" memory used_memory)
  is_number "$used" && is_number "$limit" && is_number "$there" || die "could not read the memory use"
  say "memory: $((used / 1048576)) MB used, limit of the target $((limit / 1048576)) MB (0 is none)"
  [ "$limit" = 0 ] || [ $((used + there)) -le $((limit * 9 / 10)) ] || die "the target's memory limit is too small"
  need_space "the target's /data" "$(container_free_kb "$2" /data)" $((used * 2 / 1024))
}

# transfer <container> <container> <dbs> <target db or empty>
transfer() {
  local how n db
  how=$(method "$1" "$2")
  for n in $3; do
    db=${4:-$n}
    printf '*2\r\n$6\r\nSELECT\r\n$%d\r\n%s\r\n' "${#db}" "$db"
    walk "$1" "$how" "$n" "$n" || exit 1
  done | in_redis "$2" 'exec redis-cli --pipe' >"$work/pipe" \
    || die "the target refused a key or the source stopped answering: $(tail -n 1 "$work/pipe")"
  grep -q '^errors: 0,' "$work/pipe" || die "the target reported errors: $(tail -n 1 "$work/pipe")"
}

read_password() {
  [ -n "$password_file" ] || return 0
  [ -f "$password_file" ] && [ ! -L "$password_file" ] && [ -O "$password_file" ] || die "--password-file must be a file of the caller"
  [ -z "$(find "$password_file" -perm +077 2>/dev/null || find "$password_file" -perm /077)" ] || die "--password-file must have mode 0600"
  IFS= read -r old_password <"$password_file" || true
}

plan() {
  local n
  check_old "$from"
  answers "$from"
  say "source: $from, $(version "$from"), $(field "$from" memory used_memory_human) used"
  allow_clients=1 no_clients "$from"
  [ -n "$to" ] || extras "$from" ""
  for n in $(databases "$from"); do
    say "database $n: $(field "$from" keyspace "db$n")"
  done
  [ -n "$to" ] || return 0
  check_engine "$to"
  answers "$to"
  say "target: $to, $(version "$to"), databases in use: $(databases "$to" | tr '\n' ' ')(none is empty)"
  extras "$from" "$to" | sort -u
  say "method: $(method "$from" "$to")"
}

copy() {
  local identity source there
  check_old "$from"
  answers "$from"
  check_engine "$to"
  answers "$to"
  open_dir redis
  identity=$(volume_identity "$(data_volume "$to")")
  if already_verified "$identity"; then return 0; fi
  no_clients "$to"
  # Assigned first: a failed answer ends the script instead of looking like an empty target.
  there=$(databases "$to")
  if [ -n "$there" ]; then
    [ "$wipe_partial" = 1 ] || die "the target is not empty. If an earlier run was cut off, repeat with --wipe-partial"
    was_started "$identity" || die "the target is not empty, and not by an unfinished run of this script: nothing is wiped"
  fi
  check "$from" "$to"
  if dry_run; then return 0; fi
  mark_started "$identity"
  [ -z "$there" ] || cli "$to" FLUSHALL >/dev/null
  source=$(databases "$from")
  transfer "$from" "$to" "$source" ""
  no_clients "$from"
  source=$(databases "$from") there=$(databases "$to")
  compare "$from" "" "$source" "$to" "$there" || die "the copy is not identical to the source: do not use it"
  mark_verified "$identity"
  say "done: $from is copied to $to and verified"
}

verify() {
  local identity source there
  check_old "$from"
  answers "$from"
  check_engine "$to"
  answers "$to"
  open_dir redis
  identity=$(volume_identity "$(data_volume "$to")")
  source=$(databases "$from") there=$(databases "$to")
  if compare "$from" "" "$source" "$to" "$there"; then mark_verified "$identity"; return 0; fi
  rm -f "$marker.verified"
  exit 1
}

back() {
  local used identity
  check_engine "$from"
  check_old "$to"
  answers "$from"
  answers "$to"
  matches "$to_db" '^[0-9]{1,3}$' || die "--to-db needs a database number"
  open_dir "redis-back-$to_db"
  identity=$(inspect "$to" '{{.Id}}')
  used=$(databases "$from")
  is_number "$used" || die "the engine Redis must use exactly one database number to go back, not: ${used:-none}"
  # Anything but a plain 0 counts as filled.
  if [ "$(cli "$to" -n "$to_db" DBSIZE | tr -dc 0-9)" != 0 ]; then
    [ "$wipe_partial" = 1 ] || die "database $to_db of $to is not empty: choose another one, or --wipe-partial after a run that was cut off"
    was_started "$identity" || die "database $to_db of $to was not filled by an unfinished run of this script: nothing is wiped"
  fi
  check "$from" "$to"
  if dry_run; then return 0; fi
  mark_started "$identity"
  cli "$to" -n "$to_db" FLUSHDB >/dev/null
  transfer "$from" "$to" "$used" "$to_db"
  no_clients "$from"
  compare "$from" "$to_db" "$used" "$to" "$to_db" || die "the copy is not identical to the engine Redis"
  rm -f "$marker.started"
  say "done: the engine Redis is now database $to_db of $to; the other databases were not touched"
}

parse "$@"
workspace
case $verb in
  plan | copy | verify) old=$from ;;
  back) old=$to ;;
  *) die "usage: move-redis.sh plan|copy|verify|back --from NAME [--to NAME] (see the head of this file)" ;;
esac
read_password
"$verb"
