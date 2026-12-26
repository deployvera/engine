#!/bin/sh
# SPDX-License-Identifier: FSL-1.1-ALv2
# Which answers of the engine let bin/engine-cutover go on. No Docker needed: `docker` is a stand-in that
# prints what busybox wget prints (for an error status it prints no headers, only the status). It stands for
# an app that forces https: a probe that does not say https gets a 301.
set -eu
bin=$(cd "$(dirname "$0")" && pwd)/../bin/engine-cutover
S=$(mktemp -d); trap 'rm -rf "$S"' EXIT
# The functions between these two headings, as they are in the script.
sed -n '/^# --- who answers the host/,/^# wait_for /p' "$bin" > "$S/lib.sh"
sed -n '/^restored() {/,/^}/p' "$bin" >> "$S/lib.sh"
. "$S/lib.sh"
PROXY_CONTAINER=proxy EDGE=edge:1 FIRST=a.example.com
docker() { case "$*" in *'X-Forwarded-Proto: https'*) printf '%s\n' "$WGET" ;; *) printf '  HTTP/1.1 301 Moved Permanently\n' ;; esac; }
base() { printf '%s' "$BASE"; }
check() { # <expected> <old copy's code> <what> ; $WGET is the engine's answer
  BASE=$2; r=$(edge_probe a.example.com /)
  if same_answer "$(pc "$r")" a.example.com && by_engine "$r" a.example.com; then got=yes; else got=no; fi
  [ "$got" = "$1" ] || { echo "FAIL $3: expected $1, got $got ($r)"; exit 1; }
}
VIA=$(printf '  HTTP/1.1 200 OK\n  Via: 1.1 Caddy\n')
WGET=$VIA; check yes 200 "a normal site"
WGET=$VIA; check yes 302 "2xx and 3xx are one class"
WGET=$VIA; check yes "" "a state file without a baseline"
WGET='wget: server returned error: HTTP/1.1 401 Unauthorized'
WGET=$(printf '  HTTP/1.1 401 Unauthorized\n%s' "$WGET"); check yes 401 "a site behind a password"
check no 200 "an open site that asks for a password on the engine"
WGET=$VIA; check no 401 "a site that lost its password"
WGET='  HTTP/1.1 403 Forbidden'; check yes 403 "a site that refuses"
WGET=$(printf '  HTTP/1.1 302 Found\n  Location: /admin\n  HTTP/1.1 401 Unauthorized\n')
check yes 302 "a site that redirects to its login page"
check no 401 "a site behind a password that redirects on the engine"
WGET='  HTTP/1.1 429 Too Many Requests'; check no 401 "too many requests"
WGET='  HTTP/1.1 502 Bad Gateway'; check no 200 "a broken app"
WGET='  HTTP/1.1 200 OK'; check no 200 "a host the edge does not know"
# After a rollback: does the old copy serve again? <expected> <answer: status, engine marker, bytes> <what>
back() {
  proxy_probe() { printf '%s' "$ANSWER"; }
  ANSWER=$2; got=$(restored a.example.com / 401 172)
  [ "$got" = "$1" ] || { echo "FAIL back, $3: expected '$1', got '$got'"; exit 1; }
}
back ok "401 0 172" "the old answer"
back ok "429 0 162" "a site that limits our own checks"
back "" "429 1 162" "still served by the engine"
back "" "502 0 11" "a dead old copy"
back "" "200 0 0" "an empty answer of the engine edge"
echo "cutover-answer ok"
