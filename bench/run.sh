#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Build and release timings of the sample projects (docs/bench.md), written as CSV.
#
#   bench/run.sh engine [runs] [samples]    needs ENGINE_DATABASE_URL, Caddy on :2019, Docker (it starts
#                                           the daemons itself, see scripts/engine-up.sh)
#   bench/run.sh coolify [runs] [samples]   needs COOLIFY_URL, COOLIFY_TOKEN and BENCH_COOLIFY_UUIDS
#                                           (file with lines "<sample> <application uuid> <https url>");
#                                           written from Coolify's public API docs, not yet run
#
# Lines: build_s (trigger to image ready; engine only), release_s (image ready to live; engine only),
# total_s (trigger to the new version answering). First build is "cold" only when ENGINE_BUILDER names
# a builder that can be emptied; the script never prunes anything else. Run it on a quiet machine;
# on a shared one the numbers are noisy and must be labelled so.
set -eu

platform="${1:?usage: run.sh engine|coolify [runs] [samples]}"
runs="${2:-5}"
samples="${3:-static node python dockerfile}"
here="$(cd "$(dirname "$0")" && pwd)"
out="${BENCH_OUT:-bench-runs.csv}"
now() { date +%s%3N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN {printf "%.1f", (b - a) / 1000}'; }
echo "platform,sample,run,kind,build_s,release_s,total_s" > "$out"

serving() { # url [host] -> waits until it answers 2xx or 3xx
  for _ in $(seq 1 600); do
    code=$(curl -s -o /dev/null -w '%{http_code}' ${2:+-H "Host: $2"} "$1" || true)
    case "$code" in 2* | 3*) return 0 ;; esac
    sleep 0.2
  done
  return 1
}

case "$platform" in
engine)
  . "$here/../scripts/engine-up.sh"
  for sample in $samples; do
    repo="$(mktemp -d)"; cp -R "$here/samples/$sample/." "$repo"
    git -C "$repo" init -q -b main
    git -C "$repo" add -A
    git -C "$repo" -c user.name=bench -c user.email=bench@example.com commit -q -m start
    id="bench-$sample"; host="$id.example.test"
    call -X POST "$api/v1/workloads" -d "{\"id\":\"$id\",\"port\":8080,\"hosts\":[\"$host\"],\"source\":{\"kind\":\"git\",\"url\":\"file://$repo\",\"ref\":\"main\"},\"spec\":{\"drain_seconds\":0,\"health\":{\"path\":\"/\",\"timeout_seconds\":120,\"interval_ms\":200}}}" >/dev/null
    run=1
    while [ "$run" -le "$runs" ]; do
      for kind in cold warm; do
        if [ "$kind" = cold ]; then
          [ -z "${ENGINE_BUILDER:-}" ] || docker buildx prune --builder "$ENGINE_BUILDER" -af >/dev/null
        else
          case "$sample" in # a one-line source change, as bench.md defines "warm"
            static) echo "<!-- $run -->" >> "$repo/index.html" ;;
            node) echo "// $run" >> "$repo/server.js" ;;
            python) echo "# $run" >> "$repo/main.py" ;;
            dockerfile) echo "// $run" >> "$repo/server.go" ;;
          esac
          git -C "$repo" -c user.name=bench -c user.email=bench@example.com commit -q -am "change $run"
        fi
        t0=$(now)
        release=$(call -X POST "$api/v1/workloads/$id/deploy" -d '{"ref":"main"}' | jq -r .id)
        t_built=""; t_live=""
        while [ -z "$t_live" ]; do
          status=$(call "$api/v1/workloads/$id/releases/$release" | jq -r .status)
          case "$status" in
            built | deploying) [ -n "$t_built" ] || t_built=$(now) ;;
            live) [ -n "$t_built" ] || t_built=$(now); t_live=$(now) ;;
            failed | cancelled) call "$api/v1/workloads/$id/releases/$release" | jq -r .error; exit 1 ;;
          esac
          sleep 0.2
        done
        serving "http://127.0.0.1:8088/" "$host" || { echo "$id never answered"; exit 1; }
        t_serving=$(now)
        echo "engine,$sample,$run,$kind,$(secs "$t0" "$t_built"),$(secs "$t_built" "$t_live"),$(secs "$t0" "$t_serving")" >> "$out"
      done
      run=$((run + 1))
    done
    call -X DELETE "$api/v1/workloads/$id" >/dev/null
  done
  ;;
coolify)
  : "${COOLIFY_URL:?}" "${COOLIFY_TOKEN:?}" "${BENCH_COOLIFY_UUIDS:?}"
  for sample in $samples; do
    read -r _ uuid url <<EOF2
$(grep "^$sample " "$BENCH_COOLIFY_UUIDS")
EOF2
    run=1
    while [ "$run" -le "$runs" ]; do
      for kind in cold warm; do
        # Cold needs the operator to empty the sample's build cache first; warm is a repeat build.
        t0=$(now)
        deployment=$(curl -sS --fail-with-body -H "Authorization: Bearer $COOLIFY_TOKEN" \
          "$COOLIFY_URL/api/v1/deploy?uuid=$uuid&force=$([ "$kind" = cold ] && echo true || echo false)" \
          | jq -r '.deployments[0].deployment_uuid')
        while :; do
          status=$(curl -sS -H "Authorization: Bearer $COOLIFY_TOKEN" "$COOLIFY_URL/api/v1/deployments/$deployment" | jq -r .status)
          case "$status" in finished) break ;; failed | cancelled*) echo "deployment $status"; exit 1 ;; esac
          sleep 1
        done
        serving "$url" || { echo "$sample never answered"; exit 1; }
        echo "coolify,$sample,$run,$kind,,,$(secs "$t0" "$(now)")" >> "$out"
      done
      run=$((run + 1))
    done
  done
  ;;
*) echo "unknown platform $platform"; exit 2 ;;
esac
cat "$out"
