#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Runs bin/engine-edge-firewall in a throw-away container (its own network namespace, so the
# host's firewall is untouched) against a stub `docker`. Needs docker and network for apt. Not part
# of the gate. Container name: gate-firewall-test.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
docker rm -f gate-firewall-test >/dev/null 2>&1 || true
docker run --rm --name gate-firewall-test --cap-add NET_ADMIN -v "$here/bin:/b:ro" ubuntu:24.04 bash -c '
set -eu
apt-get update -qq >/dev/null 2>&1; DEBIAN_FRONTEND=noninteractive apt-get install -y -qq iptables >/dev/null 2>&1
cat > /usr/local/bin/docker <<STUB
#!/bin/sh
case "\$1" in
  network) echo 10.0.0.1 ;;
  inspect) [ -f /proxy-up ] && echo 10.0.0.5 || true ;;
esac
STUB
chmod +x /usr/local/bin/docker
export PROXY_NETWORK=net PROXY_CONTAINER=proxy EDGE_PORT=8088 EDGE_FIREWALL_ENV=/nonexistent
iptables -P INPUT DROP
iptables -A INPUT -p tcp --dport 22 -j ACCEPT      # something already there, as ufw would have
fail=0; t() { if eval "$1"; then echo "ok   $2"; else echo "FAIL $2"; fail=1; fi; }
touch /proxy-up
sh /b/engine-edge-firewall >/dev/null
t "[ \"\$(iptables -S INPUT | sed -n 2p)\" = \"-A INPUT -j DV_ENGINE_EDGE_IN\" ]" "jump is at position 1"
t "iptables -S DV_ENGINE_EDGE_IN | grep -q -- \"-s 10.0.0.5/32 -d 10.0.0.1/32 -p tcp -m tcp --dport 8088 -j ACCEPT\"" "proxy is accepted"
t "iptables -S DV_ENGINE_EDGE_IN | grep -q -- \"-d 10.0.0.1/32 -p tcp -m tcp --dport 8088 -j DROP\"" "everyone else is dropped"
sh /b/engine-edge-firewall >/dev/null; sh /b/engine-edge-firewall >/dev/null
t "[ \"\$(iptables -S INPUT | grep -c DV_ENGINE_EDGE_IN)\" = 1 ]" "three runs leave one jump"
t "[ \"\$(iptables -S DV_ENGINE_EDGE_IN | grep -c -- -A)\" = 2 ]" "three runs leave two rules"
iptables -D INPUT -j DV_ENGINE_EDGE_IN; iptables -I INPUT 1 -p tcp --dport 80 -j ACCEPT   # a ufw reload moved things
sh /b/engine-edge-firewall >/dev/null
t "[ \"\$(iptables -S INPUT | sed -n 2p)\" = \"-A INPUT -j DV_ENGINE_EDGE_IN\" ]" "jump is put back at position 1"
rm /proxy-up; sh /b/engine-edge-firewall >/dev/null 2>&1
t "! iptables -S DV_ENGINE_EDGE_IN | grep -q ACCEPT" "stopped proxy: no accept rule, port closed"
touch /proxy-up; sh /b/engine-edge-firewall >/dev/null
sh /b/engine-edge-firewall remove >/dev/null
t "! iptables -S | grep -q DV_ENGINE_EDGE_IN" "remove deletes chain and jump"
t "iptables -S INPUT | grep -q -- \"--dport 22 -j ACCEPT\"" "other rules untouched"
sh /b/engine-edge-firewall remove >/dev/null
t "true" "remove twice is fine"
exit $fail
'
