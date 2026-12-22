#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
# End-to-end test of the transparent hop and its host rules, in one throw-away privileged container
# (its own network namespaces: the host's firewall and routes are untouched). Needs docker, network
# (apt, the rust image) and a kernel with xt_socket (Docker Desktop's VM may lack it: then the run
# stops at "kernel lacks xt_socket"; use a Linux host). Not part of the gate.
#
#   ops/transparent-ip/tests/e2e.sh
#
# What runs: the HAProxy configuration and token that engine-edge renders (hop.rs, from a unit test
# in --ignored mode), apply.sh with the same ip rule, route and mangle chain as production, a
# bridge with a "container" in its own namespace (172.30.0.5) that answers with the address it sees
# as its peer, and HAProxy playing the hop. Caddy is replaced by curl sending the two headers Caddy
# would send (X-Forwarded-For with the visitor, X-DV-Hop-Sig).
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
toolchain=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$root/rust-toolchain.toml" | head -n 1)

echo "== rendering the hop files with the edge's own code"
docker run --rm -v "$root":/src:ro -v "$out":/out -e CARGO_TARGET_DIR=/tmp/t -w /src \
  -e E2E_OUT=/out -e E2E_TARGET=172.30.0.5:8000 \
  -e E2E_STATE=$'subnet=172.30.0.0/16\ngateway=172.30.0.1\n' \
  "rust:${toolchain:-1.100.1}-trixie" \
  cargo test -q -p edge --lib -- --ignored write_files_for_the_e2e_script >/dev/null
ls "$out"

docker rm -f engine-hop-e2e >/dev/null 2>&1 || true
docker run --rm --name engine-hop-e2e --privileged -v "$out":/out:ro -v "$here":/ops:ro ubuntu:24.04 bash -c '
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null; apt-get install -y -qq haproxy iptables iproute2 curl python3 kmod >/dev/null
modprobe xt_socket 2>/dev/null || true
iptables -t mangle -N probe && iptables -t mangle -A probe -m socket --transparent -j RETURN 2>/dev/null ||
  { echo "kernel lacks xt_socket: cannot run here"; exit 3; }
iptables -t mangle -F probe; iptables -t mangle -X probe

fail=0; t() { if eval "$1"; then echo "ok   $2"; else echo "FAIL $2"; fail=1; fi; }

mkdir -p /usr/local/etc/engine-hop; cp /out/haproxy.cfg /out/targets.map /usr/local/etc/engine-hop/
token=$(cat /out/token)

# the engine network: a bridge, and one container in its own namespace
ip link add br-engine type bridge; ip addr add 172.30.0.1/16 dev br-engine; ip link set br-engine up
ip netns add app
ip link add veth-h type veth peer name veth-a
ip link set veth-h master br-engine up; ip link set veth-a netns app
ip netns exec app ip addr add 172.30.0.5/16 dev veth-a
ip netns exec app ip link set veth-a up; ip netns exec app ip link set lo up
ip netns exec app ip route add default via 172.30.0.1
sysctl -qw net.ipv4.ip_forward=1 net.ipv4.conf.all.src_valid_mark=1   # as Tailscale sets it
cat > /server.py <<PY
import http.server
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (self.client_address[0] + "|" + (self.headers.get("X-Real-IP") or "-")).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("0.0.0.0", 8000), H).serve_forever()
PY
ip netns exec app python3 /server.py & sleep 1

export ENGINE_HOP_ENV=/nonexistent ENGINE_HOP_SUBNET=172.30.0.0/16 ENGINE_HOP_GATEWAY=172.30.0.1 ENGINE_HOP_BRIDGE=br-engine ENGINE_HOP_STATE=/run/engine-hop/ready
bash /ops/apply.sh
t "grep -qx subnet=172.30.0.0/16 /run/engine-hop/ready && grep -qx gateway=172.30.0.1 /run/engine-hop/ready" "state file written"
bash /ops/apply.sh; bash /ops/apply.sh
t "[ \"\$(iptables -t mangle -S PREROUTING | grep -c ENGINE_HOP_DIVERT)\" = 1 ]" "three runs leave one jump"
t "[ \"\$(ip -4 rule show pref 5110 | wc -l)\" = 1 ]" "three runs leave one ip rule"
t "[ \"\$(iptables -t mangle -S ENGINE_HOP_DIVERT | grep -c -- -A)\" = 2 ]" "three runs leave two chain rules"

haproxy -f /usr/local/etc/engine-hop/haproxy.cfg -db >/tmp/haproxy.log 2>&1 &
sleep 1
gen=$(grep -o "Generation [0-9a-f]*" /usr/local/etc/engine-hop/haproxy.cfg | cut -d" " -f2)
t "[ \"\$(curl -s http://127.0.0.1:19181/__engine_hop_health)\" = \"$gen\" ]" "health reports the configuration generation"

hop() { curl -s --max-time 6 -H "X-DV-Hop-Sig: $token" "$@" http://127.0.0.1:19180/; }
t "[ \"\$(hop -H \"X-Forwarded-For: 203.0.113.9\")\" = \"203.0.113.9|203.0.113.9\" ]" "the container sees the visitor as its peer address"
t "[ \"\$(hop -H \"X-Forwarded-For: 6.6.6.6, 203.0.113.10\")\" = \"203.0.113.10|203.0.113.10\" ]" "only the last X-Forwarded-For value counts"
t "[ \"\$(hop -H \"X-Forwarded-For: 10.1.2.3\")\" = \"172.30.0.1|10.1.2.3\" ]" "a private visitor is served through the host address"
t "[ \"\$(hop -H \"X-Forwarded-For: 2001:db8::1\")\" = \"172.30.0.1|2001:db8::1\" ]" "an IPv6 visitor is served through the host address"
pids=""; for i in $(seq 1 24); do ( hop -H "X-Forwarded-For: 198.51.100.$i" > /tmp/p$i ) & pids="$pids $!"; done; wait $pids
same=1; for i in $(seq 1 24); do [ "$(cat /tmp/p$i)" = "198.51.100.$i|198.51.100.$i" ] || same=0; done
t "[ \"\$same\" = 1 ]" "24 parallel visitors each see their own address"
code() { curl -s -o /dev/null -w "%{http_code}" --max-time 6 "$@" http://127.0.0.1:19180/; }
t "[ \"\$(code -H \"X-Forwarded-For: 203.0.113.9\")\" = 403 ]" "no token: 403"
t "[ \"\$(code -H \"X-DV-Hop-Sig: $(printf %064d 0)\" -H \"X-Forwarded-For: 203.0.113.9\")\" = 403 ]" "unknown token: 403"
t "[ \"\$(code -H \"X-DV-Hop-Sig: $token\")\" = 400 ]" "no visitor address: 400"
t "[ \"\$(code -H \"X-DV-Hop-Sig: $token\" -H \"X-DV-Hop-Sig: $token\" -H \"X-Forwarded-For: 203.0.113.9\")\" = 403 ]" "two tokens: 403"

bash /ops/apply.sh remove
t "[ ! -e /run/engine-hop/ready ]" "remove deletes the state file"
t "! iptables -t mangle -S | grep -q ENGINE_HOP_DIVERT && [ -z \"\$(ip -4 rule show pref 5110)\" ]" "remove deletes chain, jump and rule"
t "[ \"\$(code -H \"X-DV-Hop-Sig: $token\" -H \"X-Forwarded-For: 203.0.113.9\")\" != 200 ]" "without the rules the transparent path does not work (the edge would serve 503)"
IPV6=1 ENGINE_HOP_SUBNET= ENGINE_HOP_GATEWAY= ENGINE_HOP_BRIDGE= bash /ops/apply.sh >/dev/null 2>&1 && ok6=1 || ok6=0
t "[ \"\$ok6\" = 0 ] && [ ! -e /run/engine-hop/ready ]" "without docker or a network the script fails and leaves no state file"
[ "$fail" = 0 ] || { echo "--- haproxy log"; cat /tmp/haproxy.log; }
exit $fail
'
