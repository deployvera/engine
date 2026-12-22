#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
# Host side of the transparent client IP (spec.client_ip_mode = "transparent"). Run as root; it is
# idempotent and safe to run any number of times (a timer does, every minute).
#
# The hop (HAProxy, host network) connects to a container from the visitor's address
# (IP_TRANSPARENT). The container's answer goes to that address, so it must come back to the hop
# instead of leaving through the internet. This script keeps what that needs:
#   ip rule   pref $PREF   fwmark $MARK  ->  table $TABLE
#   table $TABLE           local 0.0.0.0/0 dev lo   and   <engine subnet> dev <engine bridge>
#   mangle/PREROUTING -> ENGINE_HOP_DIVERT: answers of the engine network that belong to a local
#                        transparent socket (-m socket --transparent) get the mark
# Only marked packets are affected; nothing else changes routes. IPv4 only: a network with IPv6
# enabled is refused (the hop cannot bind a visitor's IPv6 address to an IPv4 container).
#
# Fail closed: after it has set everything up it checks every piece and only then writes
# $STATE (subnet and gateway of the engine network). The edge serves transparent hosts only while
# that file is fresh (ENGINE_HOP_STATE_MAX_AGE_SECS, default 300 s); when anything is missing the
# file is deleted and those hosts answer 503, they never fall back to header mode.
#
#   apply.sh           set up, verify, write the state file
#   apply.sh remove    delete the rules, the chain and the state file
#
# Settings (environment or /etc/engine/hop.env): ENGINE_HOP_NETWORK (default engine),
# ENGINE_HOP_FWMARK (0x10000000), ENGINE_HOP_TABLE (1530), ENGINE_HOP_RULE_PREF (5110),
# ENGINE_HOP_STATE (/run/engine-hop/ready). For a host without Docker's CLI (tests):
# ENGINE_HOP_SUBNET, ENGINE_HOP_GATEWAY and ENGINE_HOP_BRIDGE replace the lookup.
# Check that the mark, table and preference are unused on the host (ip rule; ip route show table all).
set -euo pipefail

conf=${ENGINE_HOP_ENV:-/etc/engine/hop.env}
# shellcheck disable=SC1090
[ ! -f "$conf" ] || { set -a; . "$conf"; set +a; }

network=${ENGINE_HOP_NETWORK:-engine}
mark=${ENGINE_HOP_FWMARK:-0x10000000}
table=${ENGINE_HOP_TABLE:-1530}
pref=${ENGINE_HOP_RULE_PREF:-5110}
state=${ENGINE_HOP_STATE:-/run/engine-hop/ready}
chain=ENGINE_HOP_DIVERT

ipt() { iptables -w 5 "$@"; }
log() { echo "engine-hop-apply: $*" >&2; }

remove_state() { rm -f "$state"; }

if [ "${1:-}" = remove ]; then
  remove_state
  while ipt -t mangle -C PREROUTING -j "$chain" 2>/dev/null; do ipt -t mangle -D PREROUTING -j "$chain"; done
  ipt -t mangle -F "$chain" 2>/dev/null || true
  ipt -t mangle -X "$chain" 2>/dev/null || true
  while ip -4 rule show pref "$pref" 2>/dev/null | grep -q "lookup $table"; do ip -4 rule del pref "$pref"; done
  ip -4 route flush table "$table" 2>/dev/null || true
  echo "removed the transparent client IP rules"
  exit 0
fi

case $mark in 0x[0-9a-fA-F]*) ;; *) log "ENGINE_HOP_FWMARK must be hexadecimal"; exit 2 ;; esac
case $table$pref in '' | *[!0-9]*) log "ENGINE_HOP_TABLE and ENGINE_HOP_RULE_PREF must be numbers"; exit 2 ;; esac
for tool in iptables iptables-restore ip; do
  command -v "$tool" >/dev/null || { log "$tool is missing"; remove_state; exit 1; }
done

# Anything that goes wrong from here on removes the state file: the edge then stops using the hop.
trap 'rc=$?; [ "$rc" = 0 ] || { remove_state; log "failed, the hop is off until this succeeds"; }' EXIT

ipv4='^[0-9]{1,3}(\.[0-9]{1,3}){3}$'
cidr='^[0-9]{1,3}(\.[0-9]{1,3}){3}/[0-9]{1,2}$'
subnet=${ENGINE_HOP_SUBNET:-}
gateway=${ENGINE_HOP_GATEWAY:-}
bridge=${ENGINE_HOP_BRIDGE:-}
if [ -z "$subnet$gateway$bridge" ]; then
  command -v docker >/dev/null || { log "docker is missing"; exit 1; }
  [ "$(docker network inspect "$network" --format '{{.EnableIPv6}}')" = false ] ||
    { log "network $network has IPv6 enabled; the transparent client IP is IPv4 only"; exit 1; }
  subnet=$(docker network inspect "$network" --format '{{(index .IPAM.Config 0).Subnet}}')
  gateway=$(docker network inspect "$network" --format '{{(index .IPAM.Config 0).Gateway}}')
  bridge=$(docker network inspect "$network" --format '{{index .Options "com.docker.network.bridge.name"}}')
  [ -n "$bridge" ] && [ "$bridge" != "<no value>" ] ||
    bridge="br-$(docker network inspect "$network" --format '{{printf "%.12s" .Id}}')"
fi
printf '%s' "$subnet" | grep -Eq "$cidr" || { log "no IPv4 subnet on $network"; exit 1; }
printf '%s' "$gateway" | grep -Eq "$ipv4" || { log "no IPv4 gateway on $network"; exit 1; }
[[ "$bridge" =~ ^[A-Za-z0-9_.-]{1,15}$ ]] && [ -e "/sys/class/net/$bridge" ] ||
  { log "bridge $bridge of $network not found"; exit 1; }

# 1) Policy routing. systemd-networkd may delete rules it does not know after a restart
# (90-engine-foreign.conf stops that); every run puts them back and checks.
ip -4 route replace local 0.0.0.0/0 dev lo table "$table"
# With net.ipv4.conf.all.src_valid_mark=1 (Tailscale sets it) the reverse path check of a marked
# packet looks in this table: without a route for the subnet the container's address counts as
# local and its answer is dropped silently. A more specific route ties it to the right bridge;
# marked answers to any other destination are still delivered locally.
ip -4 route replace "$subnet" dev "$bridge" table "$table"
ip -4 rule show pref "$pref" | grep -q "fwmark $mark/$mark lookup $table" ||
  ip -4 rule add pref "$pref" fwmark "$mark/$mark" lookup "$table"

# 2) Marking. One chain, filled in one atomic load; the jump is added once.
iptables-restore -w 5 --noflush <<RULES
*mangle
:$chain - [0:0]
-A $chain -i $bridge -s $subnet ! -d $subnet -p tcp -m conntrack --ctdir REPLY -m socket --transparent -j MARK --set-xmark $mark/$mark
-A $chain -j RETURN
COMMIT
RULES
ipt -t mangle -C PREROUTING -j "$chain" 2>/dev/null || ipt -t mangle -I PREROUTING 1 -j "$chain"

# 3) Verify every piece before saying "ready".
ip -4 rule show pref "$pref" | grep -q "fwmark $mark/$mark lookup $table" || { log "ip rule missing"; exit 1; }
ip -4 route show table "$table" | grep -q '^local default dev lo' || { log "table $table has no local route"; exit 1; }
ip -4 route show table "$table" | grep -q "^$subnet dev $bridge" || { log "table $table has no route for $subnet"; exit 1; }
ipt -t mangle -C PREROUTING -j "$chain" 2>/dev/null || { log "mangle jump missing"; exit 1; }
ipt -t mangle -S "$chain" | grep -q -- '-m socket --transparent' || { log "mangle rule missing"; exit 1; }

install -d -m 0755 "$(dirname "$state")"
tmp=$(mktemp "$(dirname "$state")/.ready.XXXXXX")
printf 'subnet=%s\ngateway=%s\n' "$subnet" "$gateway" > "$tmp"
chmod 0644 "$tmp"
mv -f "$tmp" "$state"
echo "ok: engine-hop rules for $subnet on $bridge (mark $mark, table $table)"
