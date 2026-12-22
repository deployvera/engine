#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Stub test of apply.sh (no root, no kernel changes): `remove` deletes only the ip rule that carries
# this script's own mark and table, refuses a system routing table, and `check-ports` fails while
# another process holds a port the hop's configuration binds.
set -u
here=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"
cat > "$tmp/bin/ip" <<'STUB'
#!/bin/sh
echo "ip $*" >> "$STUB_LOG"
case "$*" in
  "-4 rule show pref "*) cat "$STUB_RULES" ;;
  "-4 rule del "*) grep -v 0x10000000 "$STUB_RULES" > "$STUB_RULES.new"; mv "$STUB_RULES.new" "$STUB_RULES" ;;
esac
exit 0
STUB
cat > "$tmp/bin/iptables" <<'STUB'
#!/bin/sh
for a in "$@"; do [ "$a" != -C ] || exit 1; done
exit 0
STUB
cat > "$tmp/bin/ss" <<'STUB'
#!/bin/sh
case "$*" in *":$STUB_BUSY_PORT") echo "LISTEN 0 4096 127.0.0.1:$STUB_BUSY_PORT 0.0.0.0:*" ;; esac
exit 0
STUB
chmod +x "$tmp/bin/"*
export PATH="$tmp/bin:$PATH" ENGINE_HOP_ENV=/nonexistent ENGINE_HOP_STATE="$tmp/ready" STUB_LOG="$tmp/log" STUB_RULES="$tmp/rules"
: > "$tmp/log"
failed=0
check() { if eval "$1"; then echo "ok   $2"; else echo "FAIL $2" >&2; failed=1; fi; }
ours='5110:	from all fwmark 0x10000000/0x10000000 lookup 1530'
foreign='5110:	from all fwmark 0x7/0x7 lookup 77'

printf '%s\n' "$foreign" > "$tmp/rules"
bash "$here/apply.sh" remove >/dev/null 2>&1
check '! grep -q "rule del" "$tmp/log"' "remove leaves a foreign rule at the same preference alone"

printf '%s\n%s\n' "$foreign" "$ours" > "$tmp/rules"
bash "$here/apply.sh" remove >/dev/null 2>&1
check 'grep -qx "ip -4 rule del pref 5110 fwmark 0x10000000/0x10000000 lookup 1530" "$tmp/log"' "remove deletes the rule with its own mark and table, scoped"
check '! grep -q 0x10000000 "$tmp/rules" && grep -q 0x7/0x7 "$tmp/rules"' "only the engine's rule is gone"

: > "$tmp/log"
ENGINE_HOP_TABLE=254 bash "$here/apply.sh" remove >/dev/null 2>&1; rc=$?
check '[ "$rc" = 2 ] && [ ! -s "$tmp/log" ]' "a system table is refused before anything runs"

mkdir "$tmp/hop"; printf 'frontend health\n    bind 127.0.0.1:19281\nfrontend hop_in\n    bind 127.0.0.1:19280\n' > "$tmp/hop/haproxy.cfg"
export ENGINE_HOP_DIR="$tmp/hop"
STUB_BUSY_PORT=19281 bash "$here/apply.sh" check-ports 2>"$tmp/err"; rc=$?
check '[ "$rc" = 1 ] && grep -q "port 19281 is already bound" "$tmp/err"' "check-ports refuses while the health port is held by another process"
STUB_BUSY_PORT=1 bash "$here/apply.sh" check-ports; rc=$?
check '[ "$rc" = 0 ]' "check-ports passes when both ports are free"
exit "$failed"
