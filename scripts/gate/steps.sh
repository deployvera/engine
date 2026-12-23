#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Runs INSIDE the gate-runner container (scripts/local-gate.sh starts it and calls this per step).
# Usage: steps.sh prepare | services | <step>
# The commands of each step are copied from .github/workflows/ci.yml; keep them in sync.
set -euo pipefail

: "${DOCKER_HOST:?}" "${GATE_PG_IMAGE:?}" "${CARGO_TARGET_DIR:?}"
# No debug info in dev/test builds: far smaller target volume and faster links (same behaviour).
export CARGO_TERM_COLOR=never CARGO_PROFILE_DEV_DEBUG=0
tls=/gate-share/tls
pgurl=postgres://postgres:postgres@localhost:5432
# Throwaway credentials of the throwaway containers below (inside the gate's own Docker daemon).
export ENGINE_TEST_DATABASE_URL="$pgurl/postgres"
export ENGINE_TEST_CADDY_ADMIN_URL=http://127.0.0.1:2019
export ENGINE_TEST_TLS_DATABASE_URL="postgres://postgres:postgres@localhost:5433/postgres?sslmode=require"
export ENGINE_TEST_TLS_CA_FILE=$tls/ca.crt ENGINE_TEST_OTHER_CA_FILE=$tls/other.crt
export ENGINE_DATABASE_CA_FILE=$tls/ca.crt
export ENGINE_TEST_BUILDER=gate-engine-test DOCKER_TESTS=1 RAILPACK_TESTS=1 NETWORK_TESTS=1
scratch=/tmp/gate-scratch

prepare() {
  # Copy of the tested tree: unchanged files keep their mtime (--checksum), so cargo only rebuilds
  # what changed between two refs. The target directory lives in its own volume.
  rsync -a --checksum --delete --exclude .git --exclude target/ /src/ /work/
  mkdir -p "$CARGO_TARGET_DIR" "$scratch"
  # The tests' Docker client (bollard) connects to the default socket path and ignores DOCKER_HOST.
  ln -sf /gate-sock/docker.sock /var/run/docker.sock
}

wait_for() { # description command...
  local what=$1; shift
  for _ in $(seq 1 60); do "$@" >/dev/null 2>&1 && return 0; sleep 1; done
  echo "$what did not come up"; return 1
}

services() {
  docker rm -fv pg pgtls caddy >/dev/null 2>&1 || true
  docker volume rm gate-pgdata gate-pgtlsdata >/dev/null 2>&1 || true
  docker run -d --name pg -p 5432:5432 -e POSTGRES_PASSWORD=postgres -v gate-pgdata:/var/lib/postgresql \
    "$GATE_PG_IMAGE" >/dev/null
  # TLS Postgres with a throwaway CA (port 5433), as in ci.yml.
  rm -rf "$tls"; mkdir -p "$tls"; cd "$tls"
  for name in ca other; do
    openssl req -x509 -newkey rsa:2048 -nodes -keyout $name.key -out $name.crt -days 2 \
      -subj "/CN=test-$name" -addext "basicConstraints=critical,CA:TRUE" 2>/dev/null
  done
  openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj "/CN=localhost" 2>/dev/null
  printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' > ext.cnf
  openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -out server.crt -days 2 -extfile ext.cnf 2>/dev/null
  chown 999:999 server.key; chmod 600 server.key
  docker run -d --name pgtls -p 5433:5432 -e POSTGRES_PASSWORD=postgres -v "$tls":/tls:ro \
    -v gate-pgtlsdata:/var/lib/postgresql "$GATE_PG_IMAGE" \
    -c ssl=on -c ssl_cert_file=/tls/server.crt -c ssl_key_file=/tls/server.key >/dev/null
  docker run -d --name caddy --network host caddy:2 >/dev/null
  # The runner image has the Docker CLI and buildx but not the Compose plugin (GitHub's runners
  # have it): copy it from the CLI image that also reads Compose files in production.
  if ! docker compose version >/dev/null 2>&1; then
    mkdir -p "$HOME/.docker/cli-plugins"
    cli=$(docker create docker:29-cli)
    docker cp "$cli:/usr/local/libexec/docker/cli-plugins/docker-compose" "$HOME/.docker/cli-plugins/docker-compose"
    docker rm "$cli" >/dev/null
  fi
  wait_for "postgres" pg_isready -h 127.0.0.1 -p 5432 -U postgres
  wait_for "tls postgres" pg_isready -h 127.0.0.1 -p 5433 -U postgres
  wait_for "caddy" curl -sf http://127.0.0.1:2019/config/ || { docker logs caddy; exit 1; }
  # Resource-limited BuildKit builder; reused between runs (its cache lives in the gate's volume).
  docker buildx inspect gate-engine-test >/dev/null 2>&1 || docker buildx create --name gate-engine-test \
    --driver docker-container --driver-opt memory=2g,cpu-shares=128 >/dev/null
  docker buildx inspect --bootstrap gate-engine-test >/dev/null
}

fresh_caddy() { docker restart caddy >/dev/null; wait_for caddy curl -sf http://127.0.0.1:2019/config/; }
fresh_db() { # name
  PGPASSWORD=postgres psql -h 127.0.0.1 -U postgres -qc "DROP DATABASE IF EXISTS $1" -c "CREATE DATABASE $1"
}

tool() { # binary crate [version]: installed once into the gate-cargo volume
  if [ ! -x "/gate-cargo/tools/bin/$1" ] || [ "${GATE_REFRESH_TOOLS:-0}" = 1 ] \
     || { [ -n "${3:-}" ] && ! "$1" --version | grep -q "$3"; }; then
    CARGO_TARGET_DIR=/target/tools cargo install --locked --root /gate-cargo/tools --force "$2" ${3:+--version "$3"}
    rm -rf /target/tools
  fi
}

step_fmt() { cargo fmt --all --check && sh deploy/prod-demo/tests/place-route-code.sh && bash ops/transparent-ip/tests/apply-scope.sh; }
step_clippy() { cargo clippy --workspace --all-targets --locked -- -D warnings; }
# --no-fail-fast: same verdict as CI, but one failing test binary does not hide the others.
# The tests that mount files into containers need a path the inner Docker daemon has as well.
step_test() { ENGINE_TEST_SHARED_DIR=/gate-share cargo test --workspace --locked --no-fail-fast ${GATE_TEST_ARGS:-}; }
step_reload() {
  cargo test -p edge --test reload --locked -- --nocapture
  docker stats --no-stream --format 'caddy memory after loading 5000 routes: {{.MemUsage}}' caddy
}
step_sleep() { cargo test -p edge --test sleep --locked -- --nocapture; }
# Not in the default list (`test` already runs it); on demand, for the measured times it prints.
step_builder() { cargo test -p builder --test build --locked -- --nocapture; }
step_backup() {
  local tmp=/tmp/gate-backup shim=/tmp/gate-backup/pgshim
  rm -rf "$tmp"; mkdir -p "$shim"
  # The client tools of the image are older than the server; run the server's own.
  for t in pg_dump pg_restore psql; do
    printf '#!/bin/sh\nexec docker run --rm -i --network host -e PGHOST -e PGPORT -e PGUSER -e PGPASSWORD -e PGDATABASE %s %s "$@"\n' "$GATE_PG_IMAGE" "$t" > "$shim/$t"
    chmod +x "$shim/$t"
  done
  export PATH="$shim:$PATH" PGHOST=127.0.0.1 PGPORT=5432 PGUSER=postgres PGPASSWORD=postgres PGDATABASE=postgres
  export ENGINE_BACKUP_DIR="$tmp/backups" ENGINE_BACKUP_KEEP=2
  sh scripts/backup.sh; sleep 1; sh scripts/backup.sh; sleep 1; sh scripts/backup.sh
  test "$(ls "$ENGINE_BACKUP_DIR"/engine-*.dump | wc -l)" = 2   # the oldest was pruned
  local newest; newest="$(ls "$ENGINE_BACKUP_DIR"/engine-*.dump | sort | tail -n 1)"
  test "$(stat -c %a "$newest")" = 600                          # owner only
  ENGINE_REHEARSAL_STRICT=1 sh scripts/restore-rehearsal.sh
  head -c 1000 "$newest" > "$tmp/broken.dump"
  if sh scripts/restore-rehearsal.sh "$tmp/broken.dump"; then
    echo "a broken dump passed the rehearsal"; exit 1
  fi
  local leftover; leftover="$(psql -At -c "SELECT datname FROM pg_database WHERE datname LIKE 'engine_rehearsal_%'")"
  test -z "$leftover"                                           # scratch databases are dropped
}
step_bench-smoke() {
  fresh_db bench
  cargo build --locked -p controller -p api -p edge -p contract
  export ENGINE_DATABASE_URL=$pgurl/bench
  export ENGINE_BIN_DIR=$CARGO_TARGET_DIR/debug ENGINE_BUILDER="$ENGINE_TEST_BUILDER" BENCH_OUT=/tmp/bench-runs.csv
  sh bench/run.sh engine 1
  cat "$BENCH_OUT"
}
step_idle-memory() {
  # arm64 numbers are not comparable with the x86_64 baseline: print them, enforce nothing.
  fresh_caddy; fresh_db idle
  cargo build --release --locked -p controller -p api -p edge -p contract
  export ENGINE_DATABASE_URL=$pgurl/idle ENGINE_BIN_DIR=$CARGO_TARGET_DIR/release
  export ENGINE_IDLE_ENFORCE_BUDGET=0 ENGINE_IDLE_OUT=/tmp/idle-memory.json
  docker stats --no-stream --format 'caddy memory, no routes: {{.MemUsage}}' caddy
  sh scripts/idle-memory.sh
  docker stats --no-stream --format 'caddy memory, 100 routes loaded: {{.MemUsage}}' caddy
}
# What EmbarkStudios/cargo-deny-action v2.1.5 runs (read with `gh api`, not from memory):
#   action.yml 9-28, 51-65: defaults command "check", arguments "--all-features", manifest-path
#     "./Cargo.toml", log-level "warn", command-arguments ""; container args are
#     `--log-level warn --manifest-path ./Cargo.toml --all-features check`
#   entrypoint.sh 43: `cargo-deny $*` (the empty arguments disappear), cwd = the repository root
#   Dockerfile 3: the action's cargo-deny is 0.22.2 (the gate installs that version, pinned)
# The action's `rustup show` workaround and its Rust 1.85 image have no equivalent here: cargo-deny
# only reads Cargo metadata, so the toolchain of the image does not matter.
deny_version=0.22.2
step_deny() {
  tool cargo-deny cargo-deny "$deny_version"
  cargo-deny --log-level warn --manifest-path ./Cargo.toml --all-features check
}
step_audit() { tool cargo-audit cargo-audit; cargo audit --deny warnings; }
step_secrets() {
  rm -rf /gate-share/history.git; cp -r /history.git /gate-share/history.git
  cp /src/.gitleaksignore /gate-share/history.git/ # a mirror has no working tree to hold it
  docker run --rm -v /gate-share/history.git:/repo:ro ghcr.io/gitleaks/gitleaks:v8.30.1 git --no-banner --redact /repo
}
step_release() { # runs in the amd64 container
  export TARGET=x86_64-unknown-linux-musl GITHUB_SHA=${GATE_SHA:?}
  cargo build --release --locked --target "$TARGET" -p agent -p api -p controller -p edge -p contract
  local name="engine-${GITHUB_SHA::7}-x86_64-musl" dist=/tmp/gate-dist
  rm -rf "$dist"; mkdir -p "$dist/$name"
  for bin in engine-agent engine-api engine-controller engine-edge engine-migrate; do
    install -m 755 "$CARGO_TARGET_DIR/$TARGET/release/$bin" "$dist/$name/$bin"
    strip --strip-all "$dist/$name/$bin"
    # Static: no interpreter and no shared library, so the server's glibc is irrelevant.
    if readelf -lW "$dist/$name/$bin" | grep -q INTERP || readelf -dW "$dist/$name/$bin" | grep -q NEEDED; then
      echo "$bin is dynamically linked"; exit 1
    fi
    file "$dist/$name/$bin"
  done
  cd "$dist/$name"
  sha256sum engine-agent engine-api engine-controller engine-edge engine-migrate > SHA256SUMS
  printf 'commit %s\nrustc %s\nbuilt %s\ntarget %s\n' "$GITHUB_SHA" "$(rustc --version)" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$TARGET" > BUILD-INFO
  sha256sum -c SHA256SUMS
  ls -l
  # The real thing for the database path: musl's resolver, rustls and the schema, on the gate's Postgres.
  fresh_db release
  ENGINE_DATABASE_URL=$pgurl/release ./engine-migrate
  # Without configuration every daemon must exit on its own with a message (the agent runs until
  # stopped, hence the timeout); a loader or CPU failure would be 126, 127 or 128+.
  for bin in engine-agent engine-api engine-controller engine-edge engine-migrate; do
    code=0; env -i timeout 3 "./$bin" > /dev/null 2>&1 || code=$?
    echo "$bin without configuration: exit $code"
    case $code in 0 | 1 | 2 | 124) ;; *) exit 1 ;; esac
  done
}

cmd=${1:?usage: steps.sh prepare|services|STEP}
case $cmd in
  prepare | services) "$cmd" ;;
  *) cd /work; "step_$cmd" ;;
esac
