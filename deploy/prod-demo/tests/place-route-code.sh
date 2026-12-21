#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Checks code() of bin/place-route against a stub curl: one value in every case. Needs no network.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
# Pulls the function out of the script, so the test runs the real one.
grep -A3 '^code()' "$here/../bin/place-route" | sed -n '1p' > "$tmp/code.sh"
[ -s "$tmp/code.sh" ] || { echo "code() not found in place-route" >&2; exit 1; }
cat > "$tmp/curl" <<'STUB'
#!/bin/sh
# STUB_MODE: ok200 | ok404 | fail (prints 000 and exits 7, like curl) | silent (nothing, exit 28) | junk
case $STUB_MODE in
  ok200) printf 200 ;;
  ok404) printf 404 ;;
  fail) printf 000; exit 7 ;;
  silent) exit 28 ;;
  junk) printf 'x'; exit 0 ;;
esac
STUB
chmod +x "$tmp/curl"
PATH="$tmp:$PATH"
. "$tmp/code.sh"
failed=0
check() { # mode expected
  got=$(STUB_MODE=$1 code demo.example.com)
  if [ "$got" = "$2" ]; then echo "ok   $1 -> $got"; else echo "FAIL $1 -> '$got', expected '$2'" >&2; failed=1; fi
}
check ok200 200
check ok404 404
check fail 000
check silent 000
check junk 000
exit "$failed"
