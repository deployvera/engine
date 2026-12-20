# SPDX-License-Identifier: AGPL-3.0-only
# Sourced by scripts/idle-memory.sh and bench/run.sh: migrates the database in ENGINE_DATABASE_URL,
# starts engine-controller, engine-api and engine-edge from ENGINE_BIN_DIR (target/release) and
# defines `call` (authenticated curl against the API). Everything started here is stopped on exit,
# together with the containers the controller created. Needs a Caddy admin API on 127.0.0.1:2019.
: "${ENGINE_DATABASE_URL:?ENGINE_DATABASE_URL is not set}"
bin="${ENGINE_BIN_DIR:-target/release}"
dir="$(mktemp -d)"
api="http://127.0.0.1:18080"
token="engine-up-$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')"
pids=""

cleanup() {
  rc=$?
  if [ "$rc" -ne 0 ]; then
    for log in "$dir"/*.log; do echo "==> $log"; grep -v 'image cleanup failed' "$log" | tail -n 15; done
    echo "==> containers by state"; docker ps -a --format '{{.Status}}' | cut -d' ' -f1 | sort | uniq -c
    echo "==> caddy"; docker logs --tail 5 caddy 2>&1 || true
  fi
  for pid in $pids; do kill "$pid" 2>/dev/null || true; done
  docker ps -aq --filter "label=engine.managed=true" | xargs -r docker rm -f >/dev/null 2>&1 || true
  exit "$rc"
}
trap cleanup EXIT

call() {
  reply=$(curl -sS --fail-with-body -H "Authorization: Bearer $token" -H 'Content-Type: application/json' "$@" 2>&1) \
    || { echo "$reply" >&2; return 1; }
  printf '%s\n' "$reply"
}

"$bin/engine-migrate"
export ENGINE_WORK_DIR="$dir/work" ENGINE_API_TOKEN="$token" ENGINE_API_LISTEN="127.0.0.1:18080"
export ENGINE_CADDY_ADMIN_URL="http://127.0.0.1:2019" ENGINE_EDGE_LISTEN=":8088" ENGINE_EDGE_AUTO_HTTPS=false
export ENGINE_ALLOW_LOCAL_SOURCES=true
"$bin/engine-controller" >"$dir/controller.log" 2>&1 & controller=$!; pids="$pids $controller"
"$bin/engine-api" >"$dir/api.log" 2>&1 & apid=$!; pids="$pids $apid"
"$bin/engine-edge" >"$dir/edge.log" 2>&1 & edge=$!; pids="$pids $edge"

for _ in $(seq 1 60); do curl -sf "$api/healthz" >/dev/null && break; sleep 1; done
curl -sf "$api/healthz" >/dev/null || { echo "API did not come up"; exit 1; }
