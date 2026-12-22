#!/bin/sh
# SPDX-License-Identifier: FSL-1.1-ALv2
# Rehearses bin/engine-cutover on this machine with throw-away Docker objects named gate-cutover-*
# (a network, four containers) and one background process. Needs docker, curl, ruby, python3 and
# the images traefik:v3.7, caddy:2 and python:3.13-slim-trixie (pulled if missing). Not part of the gate.
#
# REAL: Traefik v3.6 (file provider directory watched; the old copy has a Docker-label router, as
# Coolify's apps do), Caddy 2 as the edge (same `reverse_proxy` handler, so the same `Via` header),
# bin/render-route for the demo route file, and bin/engine-cutover itself, unchanged.
# STAND-INS: the old copy and the engine's app are two tiny web servers with different bodies; the
# engine management API is tests/cutover-fake-api.py (it also plays controller and edge sync by
# loading Caddy's configuration a moment after each PATCH). No engine binary, no Postgres, no
# firewall, no certificate authority (Traefik serves its own default certificate; -k is used).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin=$here/../bin/engine-cutover
TOK=gate-cutover-fake-key-0000000000000000
NET=gate-cutover-net APIPORT=18980 ADMINPORT=12019 HTTPSPORT=18443 HOST=app.example.com
S=$(mktemp -d)
mkdir -p "$S/dyn" "$S/ctl"
cleanup() {
  [ -z "${apipid:-}" ] || kill "$apipid" 2>/dev/null || true
  docker rm -f gate-cutover-traefik gate-cutover-coolify gate-cutover-app gate-cutover-edge >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  rm -rf "$S"
}
trap cleanup EXIT
docker rm -f gate-cutover-traefik gate-cutover-coolify gate-cutover-app gate-cutover-edge >/dev/null 2>&1 || true
docker network rm "$NET" >/dev/null 2>&1 || true

# --- the rig ------------------------------------------------------------------------------------
docker network create --subnet 10.213.0.0/24 "$NET" >/dev/null
web() { # name body [extra docker args]
  _n=$1 _b=$2; shift 2
  docker run -d --name "$_n" --network "$NET" "$@" python:3.13-slim-trixie \
    sh -c "mkdir -p /s && echo $_b > /s/index.html && exec python3 -m http.server 8000 -d /s" >/dev/null
}
web gate-cutover-app ENGINE-COPY
# The priority is the highest the platform's web IP routers had on the server (2026-12-22).
web gate-cutover-coolify COOLIFY-COPY --label traefik.enable=true \
  --label "traefik.http.routers.coolify-app.rule=Host(\`$HOST\`)" \
  --label traefik.http.routers.coolify-app.entrypoints=https --label traefik.http.routers.coolify-app.tls=true \
  --label traefik.http.routers.coolify-app.priority=1000076 \
  --label traefik.http.services.coolify-app.loadbalancer.server.port=8000
cat > "$S/caddy.json" <<'EOF'
{"admin":{"listen":":2019"},"apps":{"http":{"servers":{"engine":{"listen":[":8088"],"automatic_https":{"disable":true},"routes":[]}}}}}
EOF
docker create --name gate-cutover-edge --network "$NET" --ip 10.213.0.20 -p "127.0.0.1:$ADMINPORT:2019" \
  caddy:2 caddy run --config /c.json >/dev/null
docker cp "$S/caddy.json" gate-cutover-edge:/c.json && docker start gate-cutover-edge >/dev/null
"$here/../bin/render-route" demo-hello.example.com demo-mcp.example.com 10.213.0.20:8088 "$S/dyn/engine-demo.yaml" >/dev/null
docker run -d --name gate-cutover-traefik --network "$NET" -p "127.0.0.1:$HTTPSPORT:443" \
  -v /var/run/docker.sock:/var/run/docker.sock:ro -v "$S/dyn:/dyn" traefik:v3.7 \
  --entrypoints.http.address=:80 --entrypoints.https.address=:443 \
  --providers.docker=true --providers.docker.exposedbydefault=false --providers.docker.network="$NET" \
  --providers.file.directory=/dyn --providers.file.watch=true \
  --certificatesresolvers.letsencrypt.acme.email=ops@example.com \
  --certificatesresolvers.letsencrypt.acme.storage=/acme.json \
  --certificatesresolvers.letsencrypt.acme.caserver=https://127.0.0.1:1/dir \
  --certificatesresolvers.letsencrypt.acme.httpchallenge.entrypoint=http >/dev/null
printf 'ENGINE_API_TOKEN=%s\nENGINE_API_LISTEN=127.0.0.1:%s\nENGINE_EDGE_LISTEN=10.213.0.20:8088\n' "$TOK" "$APIPORT" > "$S/engine.env"
python3 "$here/cutover-fake-api.py" "$APIPORT" "$TOK" "http://127.0.0.1:$ADMINPORT" gate-cutover-app:8000 "$S/ctl" &
apipid=$!
export EDGE_FIREWALL_ENV=$S/none CUTOVER_ENV=$S/none ENGINE_ENV=$S/engine.env PROXY_DIR=$S/dyn \
  PROXY_CONTAINER=gate-cutover-traefik CUTOVER_STATE_DIR=$S/state CUTOVER_HTTPS_PORT=$HTTPSPORT \
  CUTOVER_DOCKER_ROOT=/ CUTOVER_WAIT_SECS=40

# --- helpers ------------------------------------------------------------------------------------
fail=0
body() { curl -sk --max-time 10 --resolve "$HOST:$HTTPSPORT:127.0.0.1" "https://$HOST:$HTTPSPORT/" | tr -d '\n' || true; }
wait_body() { # expected; the proxy needs a moment to learn the labels or the file
  _i=0; while [ "$_i" -lt 30 ]; do [ "$(body)" != "$1" ] || return 0; sleep 1; _i=$((_i + 1)); done; return 1
}
t() {
  if eval "$2"; then echo "  PASS  $1"
  else
    echo "  FAIL  $1"; fail=1
    docker logs --tail 6 gate-cutover-traefik 2>&1 | grep -iv acme | sed 's/^/        traefik: /'
    echo "        (rc=$rc, workload: $(wl web), route file: $([ -e "$S/dyn/engine-cutover-web.yaml" ] && echo yes || echo no), body: $(body), curl: $(curl -sk -m 5 -o /dev/null -w '%{exitcode}/%{http_code}' --resolve "$HOST:$HTTPSPORT:127.0.0.1" "https://$HOST:$HTTPSPORT/"), old copy running: $(docker inspect -f '{{.State.Running}}' gate-cutover-coolify))"
  fi
}
run() { # prints the command and its output; sets $rc
  echo; echo "\$ engine-cutover $*"; rc=0; "$bin" "$@" > "$S/out" 2>&1 || rc=$?
  sed 's/^/    /' "$S/out"; echo "    [exit $rc]"
}
wl() { curl -s -H "Authorization: Bearer $TOK" "http://127.0.0.1:$APIPORT/v1/workloads/$1" \
  | ruby -rjson -e 'd = JSON.parse(STDIN.read); print "hosts=#{d["hosts"].inspect} replicas=#{d["replicas"]}"'; }
snapshot() { { ls "$S/dyn"; ls "$S/state" 2>&1 | sed 's/^ls: .*/no-state-dir/'; wl web; wl noimg; docker exec gate-cutover-edge wget -q -O- http://127.0.0.1:2019/config/ | cksum 2>/dev/null || true; } ; }
coolify_running() { [ "$(docker inspect -f '{{.State.Running}}' gate-cutover-coolify)" = true ]; }

i=0; until curl -s "http://127.0.0.1:$ADMINPORT/config/" >/dev/null 2>&1 && curl -s "http://127.0.0.1:$APIPORT/" >/dev/null 2>&1; do
  i=$((i + 1)); [ "$i" -lt 30 ] || { echo "rig did not come up" >&2; exit 1; }; sleep 1; done
echo "== 0. the old copy serves the host through the real Traefik"
wait_body COOLIFY-COPY && echo "  $HOST -> $(body)" || { echo "  rig: Traefik does not serve the old copy" >&2; docker logs gate-cutover-traefik 2>&1 | tail -5 >&2; exit 1; }

echo; echo "== 1. plan is read only"
before=$(snapshot)
run plan web $HOST
t "plan says it would proceed" "[ $rc = 0 ]"
t "plan changed nothing (files, state dir, workload, edge config)" "[ \"\$(snapshot)\" = \"\$before\" ]"
t "the token is nowhere in the output" "! grep -q "$TOK" '$S/out'"
t "still the old copy" "[ \"\$(body)\" = COOLIFY-COPY ]"

echo; echo "== 2. switch refuses and changes nothing when a precondition fails"
before=$(snapshot)
run switch trans $HOST
t "transparent workload refused (exit 1)" "[ $rc = 1 ] && grep -q 'client_ip_mode is transparent' '$S/out'"
run switch noimg $HOST
t "workload without a successful release refused" "[ $rc = 1 ] && grep -q 'needs a live' '$S/out'"
touch "$S/ctl/unhealthy"; run switch web $HOST; rm "$S/ctl/unhealthy"
t "unhealthy engine refused" "[ $rc = 1 ] && grep -q '/v1/status answers 503' '$S/out'"
run switch web taken.example.com
t "host held by another workload refused" "[ $rc = 1 ] && grep -q 'already routed by another engine workload' '$S/out'"
export CUTOVER_MIN_FREE_GB=999999; run switch web $HOST; unset CUTOVER_MIN_FREE_GB
t "too little disk refused" "[ $rc = 1 ] && grep -q 'GB free' '$S/out'"
t "nothing changed by any of the five refusals" "[ \"\$(snapshot)\" = \"\$before\" ]"
t "still the old copy" "[ \"\$(body)\" = COOLIFY-COPY ]"

echo; echo "== 3. switch moves the host to the engine"
run switch web $HOST
t "switch succeeded" "[ $rc = 0 ]"
t "the response body changed to the engine's" "wait_body ENGINE-COPY"
t "state file exists, mode 0600, phase switched, no token" "[ \"\$(ls -l '$S/state/web.json' | cut -c1-10)\" = -rw------- ] && grep -q '\"phase\": \"switched\"' '$S/state/web.json' && ! grep -q "$TOK" '$S/state/web.json'"
t "route file present with a high priority" "grep -q 'priority: 10000000\$' '$S/dyn/engine-cutover-web.yaml'"
t "the old copy is still running" "coolify_running"
t "engine workload has the host and one replica" "[ \"\$(wl web)\" = 'hosts=[\"$HOST\"] replicas=1' ]"
echo "--- state file:"; sed 's/^/    /' "$S/state/web.json"
echo "--- route file:"; sed 's/^/    /' "$S/dyn/engine-cutover-web.yaml"

echo; echo "== 4. switch twice is harmless"
sum=$(cat "$S/state/web.json" "$S/dyn/engine-cutover-web.yaml" | cksum)
run switch web $HOST
t "second switch: already switched, exit 0" "[ $rc = 0 ] && grep -q 'already switched' '$S/out'"
t "state and route unchanged" "[ \"\$(cat '$S/state/web.json' '$S/dyn/engine-cutover-web.yaml' | cksum)\" = \"\$sum\" ]"
run status web

echo; echo "== 5. back restores the old copy"
run back web
t "back succeeded" "[ $rc = 0 ]"
t "the response body is the old copy's again" "wait_body COOLIFY-COPY"
t "route file removed, workload is a draft again, state says reverted" "[ ! -e '$S/dyn/engine-cutover-web.yaml' ] && [ \"\$(wl web)\" = 'hosts=[] replicas=0' ] && grep -q reverted '$S/state/web.json'"
run back web
t "second back is idempotent (exit 0)" "[ $rc = 0 ]"
run back noimg
t "back for a workload never switched changes nothing (exit 0)" "[ $rc = 0 ] && grep -q 'nothing to undo' '$S/out'"

echo; echo "== 6. back after a switch killed (kill -9) while it waited for the engine"
echo 30 > "$S/ctl/delay"
"$bin" switch web $HOST > "$S/out" 2>&1 & pid=$!
sleep 6; kill -9 "$pid" || { echo "the switch ended before it could be killed:"; cat "$S/out"; exit 1; }; wait "$pid" 2>/dev/null || true
echo "  killed. engine workload now: $(wl web); route file: $([ -e "$S/dyn/engine-cutover-web.yaml" ] && echo yes || echo no); state: $(sed -n 's/.*"phase": //p' "$S/state/web.json")"
t "the kill left the workload half moved" "[ \"\$(wl web)\" = 'hosts=[\"$HOST\"] replicas=1' ]"
echo 2 > "$S/ctl/delay"
run back web
t "back after the killed switch: draft again, old copy answers" "[ $rc = 0 ] && [ \"\$(wl web)\" = 'hosts=[] replicas=0' ] && wait_body COOLIFY-COPY"

echo; echo "== 7. back after a switch killed right after the route file appeared; then switch resumes"
"$bin" switch web $HOST > "$S/out" 2>&1 & pid=$!
i=0; until [ -e "$S/dyn/engine-cutover-web.yaml" ] || [ "$i" -gt 600 ]; do sleep 0.1; i=$((i + 1)); done
kill -9 "$pid" || { echo "the switch ended before it could be killed:"; cat "$S/out"; exit 1; }; wait "$pid" 2>/dev/null || true
echo "  killed. route file: $([ -e "$S/dyn/engine-cutover-web.yaml" ] && echo yes || echo no); state phase: $(sed -n 's/.*"phase": //p' "$S/state/web.json")"
t "the kill left a route file behind" "[ -e '$S/dyn/engine-cutover-web.yaml' ]"
run switch web $HOST
t "switch resumed and completed" "[ $rc = 0 ] && grep -q resuming '$S/out' && wait_body ENGINE-COPY"
"$bin" back web > /dev/null 2>&1 || true
"$bin" switch web $HOST > /dev/null 2>&1 & pid=$!
i=0; until [ -e "$S/dyn/engine-cutover-web.yaml" ] || [ "$i" -gt 600 ]; do sleep 0.1; i=$((i + 1)); done
kill -9 "$pid"; wait "$pid" 2>/dev/null || true
run back web
t "back after the second kill: route gone, draft, old copy" "[ $rc = 0 ] && [ ! -e '$S/dyn/engine-cutover-web.yaml' ] && [ \"\$(wl web)\" = 'hosts=[] replicas=0' ] && wait_body COOLIFY-COPY"

echo; echo "== 8. a failing switch rolls itself back"
touch "$S/ctl/app-broken"
export CUTOVER_WAIT_SECS=8; run switch web $HOST; export CUTOVER_WAIT_SECS=40
rm "$S/ctl/app-broken"
t "engine app broken: switch exits 3 and rolled back" "[ $rc = 3 ] && grep -q 'rolling back' '$S/out' && [ \"\$(wl web)\" = 'hosts=[] replicas=0' ] && [ ! -e '$S/dyn/engine-cutover-web.yaml' ] && wait_body COOLIFY-COPY"
export CUTOVER_PRIORITY=1 CUTOVER_WAIT_SECS=8; run switch web $HOST; unset CUTOVER_PRIORITY; export CUTOVER_WAIT_SECS=40
t "priority too low (the old router wins): verification fails, rolled back" "[ $rc = 3 ] && grep -q 'does not answer from the engine through the proxy' '$S/out' && [ ! -e '$S/dyn/engine-cutover-web.yaml' ] && wait_body COOLIFY-COPY"

echo; echo "== 9. back when the old copy is not running: loud, and it is not started"
run switch web $HOST
wait_body ENGINE-COPY || true
docker stop gate-cutover-coolify >/dev/null
export CUTOVER_WAIT_SECS=8; run back web; export CUTOVER_WAIT_SECS=40
t "back says it loud (exit 3) and did not start the old copy" "[ $rc = 3 ] && grep -q 'old copy does NOT answer' '$S/out' && ! coolify_running && [ \"\$(wl web)\" = 'hosts=[] replicas=0' ] && [ ! -e '$S/dyn/engine-cutover-web.yaml' ]"
docker start gate-cutover-coolify >/dev/null
wait_body COOLIFY-COPY || true
run back web
t "after the old copy is back, back finishes (exit 0)" "[ $rc = 0 ]"

echo
[ "$fail" = 0 ] && echo "ALL PASSED" || echo "SOME FAILED"
exit "$fail"
