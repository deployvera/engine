#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Idle memory and CPU of the three engine daemons with N idle workloads (docs/bench.md).
#
# Starts engine-controller, engine-api and engine-edge from release builds against a throwaway
# Postgres and a running Caddy, creates N image workloads through the API, waits until they are
# live, lets everything settle, then reads each process's resident set and CPU time from /proc.
# Fails when the total is more than 10% over bench/baseline.json; warns above the 30 MiB budget
# and when a single daemon is more than 10% over its baseline.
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

i=1
while [ "$i" -le "$count" ]; do
  call -X POST "$api/v1/workloads" -d "{\"id\":\"idle-$i\",\"port\":80,\"hosts\":[\"idle-$i.example.test\"],\"source\":{\"kind\":\"image\",\"image\":\"traefik/whoami:v1.10\"}}" >/dev/null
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
  tail -n 40 "$dir"/*.log; echo "only $live of $count workloads went live"; exit 1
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
else
  echo "no bench/baseline.json yet: the numbers above are the first measurement"
fi
[ "$enforce" = 1 ] || status=0
exit "$status"
