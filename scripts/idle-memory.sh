#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Idle memory and CPU of the three engine daemons with N idle workloads (docs/bench.md).
#
# Starts engine-controller, engine-api and engine-edge from release builds against a throwaway
# Postgres and a running Caddy, creates N image workloads through the API, waits until they are
# live, lets everything settle, then reads each process's resident set and CPU time from /proc.
# Fails when the total is more than 10% over bench/baseline.json; warns above the 30 MiB budget
# and when a single daemon is more than 10% over its baseline. Afterwards it starts the API once
# more with the admin UI listener on and a signed-in session, prints `api+admin: <kB>`, records it
# as rss_kb.api_admin (not part of the total) and only warns above the API baseline +15%.
#
# Needs: ENGINE_DATABASE_URL (empty database), Caddy admin API on 127.0.0.1:2019, Docker, curl, jq.
# Optional: ENGINE_BIN_DIR (target/release), ENGINE_IDLE_WORKLOADS (100),
# ENGINE_IDLE_SETTLE_SECONDS (60), ENGINE_IDLE_OUT (idle-memory.json),
# ENGINE_IDLE_ENFORCE_BUDGET (1; 0 only prints).
set -eu

count="${ENGINE_IDLE_WORKLOADS:-100}"
settle="${ENGINE_IDLE_SETTLE_SECONDS:-60}"
out="${ENGINE_IDLE_OUT:-idle-memory.json}"
enforce="${ENGINE_IDLE_ENFORCE_BUDGET:-1}"
baseline="$(dirname "$0")/../bench/baseline.json"

# Budget (docs/roadmap.md): all three daemons together at most 30 MB, in kB. The split between the
# daemons is not a limit of its own: each is held to +10% of its measured value in bench/baseline.json.
budget_total=30720

. "$(dirname "$0")/engine-up.sh"

# A small memory limit each: without one every workload counts as ENGINE_DEFAULT_MEMORY_MB (512) and the
# API's admission check (409) refuses the thirteenth on a small host. whoami uses about 2 MB.
i=1
while [ "$i" -le "$count" ]; do
  call -X POST "$api/v1/workloads" -d "{\"id\":\"idle-$i\",\"port\":80,\"hosts\":[\"idle-$i.example.test\"],\"source\":{\"kind\":\"image\",\"image\":\"traefik/whoami:v1.10\"},\"spec\":{\"limits\":{\"memory_mb\":16}}}" >/dev/null
  call -X POST "$api/v1/workloads/idle-$i/deploy" -d "{}" >/dev/null
  i=$((i + 1))
done

# Wait until every workload has a live release (the controller deploys one at a time).
for _ in $(seq 1 240); do
  live=0; i=1
  while [ "$i" -le "$count" ]; do
    if call "$api/v1/workloads/idle-$i/releases" | jq -e 'any(.[]; .status == "live")' >/dev/null; then
      live=$((live + 1))
    fi
    i=$((i + 1))
  done
  echo "$(date +%T) live $live of $count"
  [ "$live" -eq "$count" ] && break
  sleep 2
done
if [ "$live" -ne "$count" ]; then
  tail -n 40 "$dir"/*.log
  # What the stuck workloads look like: the newest release of each, by status, and the log and
  # error of the first one that is not live (a hung deploy and a failed one look the same above).
  echo "==> newest release of each workload, by status"
  i=1; : > "$dir/stuck.txt"
  while [ "$i" -le "$count" ]; do
    call "$api/v1/workloads/idle-$i/releases" | jq -r --arg id "idle-$i" \
      'if any(.[]; .status == "live") then "live" else ((.[0].status // "none") + "\t" + $id) end' >> "$dir/stuck.txt"
    i=$((i + 1))
  done
  cut -f1 "$dir/stuck.txt" | sort | uniq -c
  first=$(awk -F'\t' '$1 != "live" {print $2; exit}' "$dir/stuck.txt")
  [ -z "$first" ] || call "$api/v1/workloads/$first/releases" | jq -c '.[0] | {status, error, log: (.log // "" | .[-600:])}'
  echo "==> host"; uptime; docker ps -q | wc -l | sed 's/^/containers running: /'
  echo "==> controller threads and open files"
  grep -E '^(Threads|VmRSS)' "/proc/$controller/status"; ls "/proc/$controller/fd" | wc -l | sed 's/^/open fds: /'
  # A controller that makes no progress and prints nothing is blocked in a call. Which one: what
  # the kernel says about the process, its sockets (unread bytes in Recv-Q mean it is not reading),
  # and what Postgres says about the sessions of the engine (a lock wait, an idle-in-transaction).
  echo "==> controller process: wait channel, state, utime and stime in ticks, context switches"
  cat "/proc/$controller/wchan"; echo
  cut -d' ' -f3,14,15 "/proc/$controller/stat"
  grep -E 'ctxt_switches' "/proc/$controller/status"
  echo "==> controller sockets: local remote state tx_queue:rx_queue"
  awk 'NR > 1 {print $2, $3, $4, $5}' "/proc/$controller/net/tcp"
  echo "==> postgres sessions"
  psql "$ENGINE_DATABASE_URL" -X -P pager=off -c "SELECT pid, state, wait_event_type, wait_event, now() - state_change AS since, left(query, 70) AS query FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()" 2>&1 || true
  echo "==> postgres locks that are waiting"
  psql "$ENGINE_DATABASE_URL" -X -P pager=off -c "SELECT pid, locktype, mode, granted FROM pg_locks WHERE NOT granted" 2>&1 || true
  echo "==> postgres log"; docker logs --tail 15 pg 2>&1 || true
  echo "only $live of $count workloads went live"; exit 1
fi

sleep "$settle"
ticks=$(getconf CLK_TCK)
cpu_ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }
c0=$(cpu_ticks "$controller"); a0=$(cpu_ticks "$apid"); e0=$(cpu_ticks "$edge")
sleep "$settle"
rss() { awk '/^VmRSS:/ {print $2}' "/proc/$1/status"; }
threads() { awk '/^Threads:/ {print $2}' "/proc/$1/status"; }
controller_kb=$(rss "$controller"); api_kb=$(rss "$apid"); edge_kb=$(rss "$edge")
pct() { awk -v d="$(( $1 - $2 ))" -v t="$ticks" -v s="$settle" 'BEGIN {printf "%.3f", d / t / s * 100}'; }
total_kb=$((controller_kb + api_kb + edge_kb))
jq -n --argjson workloads "$count" --argjson controller "$controller_kb" --argjson api "$api_kb" \
  --argjson edge "$edge_kb" --argjson total "$total_kb" \
  --argjson cc "$(pct "$(cpu_ticks "$controller")" "$c0")" --argjson ac "$(pct "$(cpu_ticks "$apid")" "$a0")" \
  --argjson ec "$(pct "$(cpu_ticks "$edge")" "$e0")" \
  --argjson tc "$(threads "$controller")" --argjson ta "$(threads "$apid")" --argjson te "$(threads "$edge")" \
  '{workloads: $workloads, rss_kb: {controller: $controller, api: $api, edge: $edge, total: $total},
    threads: {controller: $tc, api: $ta, edge: $te},
    cpu_percent_of_one_core: {controller: $cc, api: $ac, edge: $ec}}' | tee "$out"

# The API again with ENGINE_ADMIN_LISTEN set (a second process on other ports, same database), one
# signed-in session that has loaded the status page and the list of all the workloads. Measured
# after the numbers above so the extra seconds do not stretch their CPU window.
admin_listen="127.0.0.1:18081"
ENGINE_API_LISTEN="127.0.0.1:18082" ENGINE_ADMIN_LISTEN="$admin_listen" \
  "$bin/engine-api" >"$dir/api-admin.log" 2>&1 & adminpid=$!; pids="$pids $adminpid"
for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:18082/healthz" >/dev/null && break; sleep 1; done
jar="$dir/admin.cookies"
curl -sS --fail-with-body -o /dev/null -c "$jar" --data-urlencode "token=$token" "http://$admin_listen/login"
curl -sS --fail-with-body -o /dev/null -b "$jar" "http://$admin_listen/"
curl -sS --fail-with-body -o /dev/null -b "$jar" "http://$admin_listen/workloads"
sleep 5
admin_kb=$(rss "$adminpid")
echo "api+admin: $admin_kb kB"
jq --argjson v "$admin_kb" '.rss_kb.api_admin = $v' "$out" >"$out.tmp" && mv "$out.tmp" "$out"

status=0
warn() { echo "WARNING: $1"; }
fail() { echo "OVER: $1"; status=1; }
# The target is the budget; the build fails only on a regression, because the resident set of a daemon
# after a burst of deploys moves by about 15% between identical runs (docs/bench.md).
[ "$total_kb" -le "$budget_total" ] || warn "total is $total_kb kB, above the $budget_total kB budget"
if [ -f "$baseline" ]; then
  for name in controller api edge total; do
    base=$(jq -r ".rss_kb.$name" "$baseline"); now=$(jq -r ".rss_kb.$name" "$out")
    [ "$now" -le "$((base + base / 10))" ] && continue
    if [ "$name" = total ]; then fail "total is $now kB, more than 10% above the baseline $base kB"
    else warn "$name is $now kB, more than 10% above its baseline $base kB"; fi
  done
  base_api=$(jq -r ".rss_kb.api" "$baseline")
  [ "$admin_kb" -le "$((base_api + base_api * 15 / 100))" ] \
    || warn "api+admin is $admin_kb kB, more than 15% above the API baseline $base_api kB"
else
  echo "no bench/baseline.json yet: the numbers above are the first measurement"
fi
[ "$enforce" = 1 ] || status=0
exit "$status"
