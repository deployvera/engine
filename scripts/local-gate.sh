#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Local gate: runs every job of .github/workflows/ci.yml on a checkout, in Linux containers on this
# machine, while GitHub Actions is unavailable. See "Local gate" in docs/operations.md.
#
#   scripts/local-gate.sh <path-to-checkout> [step ...]
#   steps: fmt clippy test reload sleep backup bench-smoke deny audit secrets idle-memory release
#          (on demand only: builder, the builder tests with their printed times)
#          (default: all of them in that order; release only if the checkout's ci.yml has the job)
#
#   GATE_REPEAT=N     run each selected step N times (flaky-test hunting)
#   GATE_TEST_ARGS    extra arguments of the test step, e.g. "--test compose" for one test file
#   GATE_EVENTS=1     capture `docker events` of the gate's Docker daemon into the log directory
#   GATE_PG_IMAGE     Postgres image of the services (default postgres:18-trixie)
#   GATE_LOG_DIR      where logs go (default /tmp/gate-logs)
#   GATE_REFRESH_TOOLS=1  reinstall cargo-deny and cargo-audit
#   GATE_MIN_FREE_GB  abort (remaining steps SKIP) when the host has less free disk (default 30),
#                     checked at the start and before every step
#
# Everything the gate creates on the host's Docker is named gate-*: containers gate-dind, gate-runner
# and gate-runner-amd64 (removed on exit), volumes gate-dind-data, gate-work, gate-target, gate-cargo,
# gate-share (kept as caches, trimmed after each run), gate-sock (the daemon's socket, recreated every run), images gate-rust:*. Postgres, Caddy, the test
# containers and the BuildKit builder run inside gate-dind, a Docker daemon of their own, never in
# the host's daemon. Only gate-dind is privileged. The host's docker.sock is mounted nowhere; the
# checkout is mounted read-only into gate-runner only, and nothing is written outside the checkout's
# worktree except the log directory (default /tmp/gate-logs, also holds the lock).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
src="${1:?usage: local-gate.sh <path-to-checkout> [step ...]}"; shift || true
src="$(cd "$src" && pwd)"
[ -f "$src/.github/workflows/ci.yml" ] || { echo "$src has no .github/workflows/ci.yml"; exit 2; }
ci="$src/.github/workflows/ci.yml"

toolchain="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$src/rust-toolchain.toml" 2>/dev/null | head -n 1 || true)"
toolchain="${toolchain:-1.100.1}"
railpack="$(sed -n 's/^ *version=\([0-9][0-9.]*\)$/\1/p' "$ci" | head -n 1 || true)"
railpack="${railpack:-0.46.1}"
pg_image="${GATE_PG_IMAGE:-postgres:18-trixie}"
has_release=0; grep -q '^  release:' "$ci" && has_release=1
sha="$(git -C "$src" rev-parse HEAD 2>/dev/null || echo 0000000000000000000000000000000000000000)"
dirty=""; [ -z "$(git -C "$src" status --porcelain 2>/dev/null)" ] || dirty="+dirty"

all="fmt clippy test reload sleep backup bench-smoke deny audit secrets idle-memory"
[ "$has_release" = 1 ] && all="$all release"
steps="${*:-$all}"
for s in $steps; do
  case " $all release builder " in *" $s "*) ;; *) echo "unknown step: $s"; exit 2 ;; esac
done
if [ "${steps#*release}" != "$steps" ] && [ "$has_release" = 0 ]; then
  echo "this ref's ci.yml has no release job"; exit 2
fi
repeat="${GATE_REPEAT:-1}"

log_root="${GATE_LOG_DIR:-/tmp/gate-logs}"
logs="$log_root/$(date +%Y%m%d-%H%M%S)-${sha:0:7}"
mkdir -p "$logs"
echo "gate: ref ${sha:0:12}$dirty, rust $toolchain, railpack $railpack, postgres $pg_image"
echo "gate: logs in $logs"

# A full host disk stops the Docker VM mid-run (seen once: every later step then failed read-only).
# df reports APFS purgeable space as used, so this errs on the side of stopping.
data=/System/Volumes/Data; [ -d "$data" ] || data=/
min_free_gb="${GATE_MIN_FREE_GB:-30}"
free_gb() { echo $(( $(df -Pk "$1" | awk 'NR == 2 {print $4}') / 1048576 )); }
disk_ok() { # prints the reason and fails when the host or the log directory is low on disk
  local d
  for d in "$data" "$log_root"; do
    [ "$(free_gb "$d")" -ge "$min_free_gb" ] || { echo "only $(free_gb "$d") GB free on $d (GATE_MIN_FREE_GB=$min_free_gb)"; return 1; }
  done
}
disk_ok || exit 2

lock="$log_root/.lock"
mkdir "$lock" 2>/dev/null || { echo "another gate run holds $lock"; exit 2; }
events_pid=""; sizes=""
t() { if command -v timeout >/dev/null; then timeout 300 "$@"; else "$@"; fi; }
vol_kb() { # volume -> size in kB (read-only mount of a throwaway gate-sizer container)
  t docker run --rm --name gate-sizer -v "$1":/v:ro "gate-rust:$toolchain" du -sk /v 2>/dev/null | awk '{print $1}'
}
housekeeping() { # runs on every exit; trims the caches, never touches anything not named gate-*
  local kb gb
  if docker exec gate-runner true 2>/dev/null; then
    t docker exec gate-runner docker builder prune -af >/dev/null 2>&1 || true
    t docker exec gate-runner docker buildx prune --builder gate-engine-test -af >/dev/null 2>&1 || true
    t docker exec gate-runner docker image prune -f >/dev/null 2>&1 || true
    t docker exec gate-runner docker volume prune -f >/dev/null 2>&1 || true
  fi
  kb=""
  docker exec gate-dind true 2>/dev/null && kb="$(t docker exec gate-dind du -sk /var/lib/docker 2>/dev/null | awk '{print $1}')"
  docker rm -f gate-runner gate-runner-amd64 gate-dind >/dev/null 2>&1 || true
  if [ -n "$kb" ]; then
    echo "gate: gate-dind-data $(( kb / 1048576 )) GB after pruning the inner build cache and dangling images"
    if [ "$kb" -gt 20971520 ]; then
      docker volume rm gate-dind-data >/dev/null 2>&1 && echo "gate: gate-dind-data was over 20 GB: volume removed (next run pulls and builds again)"
    fi
  fi
  if docker image inspect "gate-rust:$toolchain" >/dev/null 2>&1; then
    kb="$(vol_kb gate-target)"
    if [ -n "$kb" ] && [ "$kb" -gt 15728640 ]; then
      t docker run --rm --name gate-sizer -v gate-target:/v "gate-rust:$toolchain" sh -c 'rm -rf /v/arm64 /v/amd64 /v/tools'
      echo "gate: gate-target was $(( kb / 1048576 )) GB (cap 15 GB): wiped, the next run rebuilds"
    else
      echo "gate: gate-target $(( ${kb:-0} / 1024 )) MB"
    fi
    for v in gate-cargo gate-work gate-share; do
      kb="$(vol_kb $v)"; echo "gate: $v $(( ${kb:-0} / 1024 )) MB"
    done
  fi
}
cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  [ -z "$events_pid" ] || kill "$events_pid" 2>/dev/null || true
  housekeeping || true
  rm -rf "$lock" "${history:-}"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
docker rm -f gate-runner gate-runner-amd64 gate-dind gate-sizer >/dev/null 2>&1 || true

build_image() { # platform tag
  local have; have="$(docker image inspect -f '{{index .Config.Labels "gate.railpack"}}' "$2" 2>/dev/null || true)"
  [ "$have" = "$railpack" ] && return 0
  echo "gate: building image $2"
  docker build -q --platform "$1" --build-arg "RUST_VERSION=$toolchain" --build-arg "RAILPACK_VERSION=$railpack" \
    -t "$2" -f "$here/gate/Dockerfile" "$here/gate" >/dev/null
}

# The gate's own Docker daemon: its own network namespace (so :8080, :5432, :2019 never clash with
# what the host's containers publish), its own containers (tests remove containers by label).
# The tests connect to /var/run/docker.sock (bollard's local default, DOCKER_HOST is not read), so the
# daemon also listens on a socket in the shared volume gate-sock, which the runner links to that path.
docker volume rm gate-sock >/dev/null 2>&1 || true   # no stale socket from an earlier run
docker run -d --name gate-dind --privileged -v gate-dind-data:/var/lib/docker -v gate-share:/gate-share \
  -v gate-sock:/gate-sock \
  docker:29-dind dockerd --host=tcp://127.0.0.1:2375 --host=unix:///var/run/docker.sock --host=unix:///gate-sock/docker.sock \
  --bip=10.200.0.1/24 --default-address-pool=base=10.201.0.0/16,size=24 >/dev/null
for _ in $(seq 1 60); do docker exec gate-dind docker -H tcp://127.0.0.1:2375 info >/dev/null 2>&1 && break; sleep 1; done
docker exec gate-dind docker -H tcp://127.0.0.1:2375 info >/dev/null 2>&1 || { docker logs gate-dind | tail; exit 1; }

history=""
case " $steps " in *" secrets "*)
  history="$logs/history"; mkdir -p "$history"; git clone -q --mirror "$src" "$history/history.git" ;;
esac

start_runner() { # name image platform archdir
  # --pid: the controller reads /proc/<pid>/net/tcp of the containers the gate's daemon starts, so the
  # pids that daemon reports must exist in the runner's /proc (on a real host they do).
  docker run -d --name "$1" --platform "$3" --network container:gate-dind --pid container:gate-dind \
    -e DOCKER_HOST=tcp://127.0.0.1:2375 -e "GATE_PG_IMAGE=$pg_image" -e "GATE_SHA=$sha" -e "GATE_TEST_ARGS=${GATE_TEST_ARGS:-}" \
    -e CARGO_HOME=/gate-cargo -e "CARGO_TARGET_DIR=/target/$4" -e "PATH=/gate-cargo/tools/bin:/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin" \
    -v "$src":/src:ro -v "$here/gate":/gate:ro ${history:+-v "$history/history.git":/history.git:ro} \
    -v gate-work:/work -v gate-target:/target -v gate-cargo:/gate-cargo -v gate-share:/gate-share -v gate-sock:/gate-sock:ro \
    "$2" sleep infinity >/dev/null
  docker exec "$1" bash /gate/steps.sh prepare
}

need_services=0
for s in $steps; do case $s in test|reload|sleep|backup|bench-smoke|idle-memory|release|builder) need_services=1 ;; esac; done
build_image linux/arm64 "gate-rust:$toolchain"
start_runner gate-runner "gate-rust:$toolchain" linux/arm64 arm64
if [ "$need_services" = 1 ]; then
  echo "gate: starting services (postgres, tls postgres, caddy, builder)"
  docker exec gate-runner bash /gate/steps.sh services > "$logs/services.log" 2>&1 \
    || { tail -n 30 "$logs/services.log"; exit 1; }
fi
if [ "${steps#*release}" != "$steps" ]; then
  build_image linux/amd64 "gate-rust:$toolchain-amd64"
  start_runner gate-runner-amd64 "gate-rust:$toolchain-amd64" linux/amd64 amd64
fi
if [ "${GATE_EVENTS:-0}" = 1 ]; then
  docker exec gate-runner docker events --filter type=container --format '{{json .}}' > "$logs/events.log" 2>&1 &
  events_pid=$!
fi

rows=""; failed=0; aborted=""
for step in $steps; do
  runner=gate-runner; [ "$step" = release ] && runner=gate-runner-amd64
  i=1
  while [ "$i" -le "$repeat" ]; do
    label="$step"; [ "$repeat" -gt 1 ] && label="$step#$i"
    if [ -z "$aborted" ] && ! aborted="$(disk_ok)"; then
      echo "gate: ABORT before $label: $aborted"; failed=1
    fi
    if [ -n "$aborted" ]; then
      rows="$rows$(printf '%-14s %-5s %7s  %s' "$label" SKIP - "$aborted")"$'\n'
      i=$((i + 1)); continue
    fi
    log="$logs/$label.log"
    echo "gate: $label ..."
    start=$(date +%s); echo "$start start $label" >> "$logs/iterations.log"
    # In the background and waited for, so that a trapped INT or TERM is handled at once.
    docker exec "$runner" bash /gate/steps.sh "$step" > "$log" 2>&1 & wait $! \
      && result=PASS || { result=FAIL; failed=1; }
    echo "$(date +%s) end $label $result" >> "$logs/iterations.log"
    note=""
    if [ "$step" = test ]; then
      note="$(awk '/^test result:/ {p += $4; f += $6; i += $8} END {printf "%d passed, %d failed, %d ignored", p, f, i}' "$log")"
    fi
    rows="$rows$(printf '%-14s %-5s %6ss  %s' "$label" "$result" "$(( $(date +%s) - start ))" "$note")"$'\n'
    echo "gate: $label $result"
    i=$((i + 1))
  done
done
docker cp gate-runner:/tmp/idle-memory.json "$logs/idle-memory.json" 2>/dev/null || true
# The release step's static binaries (a directory with SHA256SUMS and BUILD-INFO), for the install.
[ "${steps#*release}" = "$steps" ] || docker cp gate-runner-amd64:/tmp/gate-dist "$logs/dist" 2>/dev/null || true

echo; echo "ref ${sha:0:12}$dirty   logs: $logs"
printf '%-14s %-5s %7s  %s\n' STEP RESULT TIME NOTE
printf '%s' "$rows"
exit "$failed"
