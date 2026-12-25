# Installing the engine for the live demos: the exact server steps

Status: **for review. Nothing here has been run on the server.** It turns [prod-demo.md](prod-demo.md)
into an ordered command list. The operator reads it, then runs the server steps; every step has its
check and its undo. Decisions behind it (2026-12-21): per-host HTTP-01 certificates through the
platform's existing resolver for **two demo hosts at most**; one static route file placed by root
and never written by the engine; admin on the tailnet address, port 8081; the builder is the
engine's own `docker-container` builder `engine-build` (the platform's builder is not touched); scale
to zero stays off; no customer workload.

Values read on the server on 2026-12-21 (R1 to R7): x86_64, kernel 5.15, glibc 2.35, systemd 249,
cgroup v2, Docker 29.10, buildx 0.39, 15 GiB of memory available, `/var/lib/docker` at 73 %, reverse
proxy Traefik v3.7 with a watched file-provider directory and the resolver `letsencrypt`
(HTTP-01 only, per-host certificates, no wildcard), `127.0.0.1:8081` held by another container.
No address, host or name of the server is written in this repository: the steps derive them with
commands, and the three demo hostnames and the three customer hostnames are shell variables.

Shell variables used throughout (set them in the session; nothing is written to a file):

```sh
VERSION=<short commit of the build>         # the name of the release directory
HELLO_HOST=<demo host 1>                    # the two public demo hosts, no others
MCP_HOST=<demo host 2>
CUSTOMERS="<live host 1> <live host 2> <live host 3>"   # three existing customer sites, for the checks
EDGE_PORT=8088
PROXY_NETWORK=<the reverse proxy's docker network>     # the operator reads these three on the server
export PROXY_CONTAINER=<the reverse proxy's container> PROXY_DIR=<its file-provider directory>
```

## Part A. On the operator's machine

**1. Build the release and read what it is.** The release step of the local gate builds the five
static `x86_64-unknown-linux-musl` binaries (under emulation on an arm machine) and the gate copies
them to `<log dir>/dist` (a directory `engine-<commit>-x86_64-musl` with `SHA256SUMS` and `BUILD-INFO`):

```sh
scripts/local-gate.sh . release          # on a checkout of main at the commit to deploy
DIST=$(ls -d /tmp/gate-logs/*/dist/engine-*-x86_64-musl | tail -n 1)
(cd "$DIST" && sha256sum -c SHA256SUMS && cat BUILD-INFO)    # `commit` must be the commit to deploy
```

Railpack (pinned, verified like the gate does):

```sh
RP=0.46.1; cd "$(mktemp -d)"
curl -sfLO https://github.com/railwayapp/railpack/releases/download/v$RP/railpack-v$RP-x86_64-unknown-linux-musl.tar.gz
curl -sfLO https://github.com/railwayapp/railpack/releases/download/v$RP/checksums.txt
grep " railpack-v$RP-x86_64-unknown-linux-musl.tar.gz\$" checksums.txt | sha256sum -c -
tar -xzf railpack-v$RP-x86_64-unknown-linux-musl.tar.gz && ls railpack
```

**2. Render and check the route file.** Only two hosts and the edge address vary; the script
refuses anything outside `engine-demo-*`, any middleware, any entry point but `https`, bad YAML, a
host that is not a plain lower-case DNS name (needs `ruby`, which a Mac has). `<gateway>` is read on
the server in step 4; render again with it before step 16 if it was not known yet.

```sh
deploy/prod-demo/bin/render-route "$HELLO_HOST" "$MCP_HOST" "<gateway>:$EDGE_PORT" ~/engine-demo.yaml
```

**3. Copy everything over the tailnet** (the server fetches nothing from the internet except
container images and the two demo repositories):

```sh
scp -r "$DIST" deploy/prod-demo scripts/backup.sh scripts/restore-rehearsal.sh \
  examples/systemd <server>:/root/engine-install/
scp ~/engine-demo.yaml <the railpack binary from step 1> <server>:/root/engine-install/
```

## Part B. On the server, as root

**4. Preflight, read only, and the baseline.**

```sh
df -h /var/lib/docker /; free -m; docker ps -q | wc -l
ss -ltn | grep -E ':(8088|2019|5433|18080|8081|19180|19181|19280|19281) ' || echo "ports free"
# 8081 on 127.0.0.1 is taken: expected. 19180 (proxy, on the proxy network's gateway address) and
# 19181 (health, 127.0.0.1) are taken when the platform's own web IP proxy runs here: expected, and
# they must stay its own. 19280 and 19281 are the engine hop's (step 19) and must be free.
GATEWAY=$(docker network inspect "$PROXY_NETWORK" --format '{{(index .IPAM.Config 0).Gateway}}'); echo "$GATEWAY"
echo "$GATEWAY" | grep -Eq '^[0-9]+(\.[0-9]+){3}$' || echo "NOT AN IPV4 ADDRESS: stop"
TAILNET_IP=$(tailscale ip -4 | head -n 1); echo "$TAILNET_IP"
command -v git docker sudo curl openssl ruby; docker info --format '{{.Driver}} {{.ServerVersion}}'
for h in $CUSTOMERS; do curl -sS -o /dev/null -m 10 -w "$h %{http_code} %{time_total}s\n" https://$h/; done   # keep this output
getent hosts $HELLO_HOST $MCP_HOST        # both must resolve to this machine (wildcard record)
ss -ltn | grep -E ':(80|443) ' | wc -l    # the count to compare with in step 10
```

Read, before anything is installed, what the platform's own guards do with files and containers they
do not know (they run on timers and could remove or flag the engine's pieces; **not read yet**):
the units of the traefik guard, the container-security check, the runtime process guard, the
memory-pressure guard and the docker-retention timer (`systemctl list-timers`, then `systemctl cat`
each) and the scripts they call. Write down: does any of them delete or rewrite files in the
proxy's dynamic directory, stop or remove containers it does not recognise, or prune images and
volumes (a `docker image prune` or `docker volume prune` there would hit `engine-pgdata` or the
engine's images)? If yes, **stop and tell the engine's owner**; the steps below assume they do not.

**5. User and directories.**

```sh
useradd --system --home-dir /var/lib/engine --create-home --shell /usr/sbin/nologin engine
install -d -m 0750 -o root -g engine /etc/engine
install -d -m 0700 -o engine -g engine /var/lib/engine/work /var/backups/engine
install -d -m 0755 /opt/engine/$VERSION
```

The `engine` user is **not** in the `docker` group; only the controller unit gets that group (the
group is root-equivalent).

**6. Binaries.**

```sh
cd /root/engine-install/engine-*-x86_64-musl && sha256sum -c SHA256SUMS
install -m 0755 engine-* /opt/engine/$VERSION/ && install -m 0644 SHA256SUMS BUILD-INFO /opt/engine/$VERSION/
ln -sfn /opt/engine/$VERSION /opt/engine/current
install -m 0755 /root/engine-install/railpack /usr/local/bin/railpack && railpack --version
cd /root/engine-install/prod-demo/bin && install -m 0755 engine-stop engine-remove place-route engine-edge-firewall /usr/local/sbin/
```

**7. Configuration and secrets** (`root:root`, `0600`; systemd reads the file, no daemon needs to).
The token is printed **once**: put it in the password manager.

```sh
umask 077
PGPASS=$(openssl rand -hex 24); TOKEN=$(openssl rand -hex 32)
printf 'POSTGRES_USER=engine\nPOSTGRES_DB=engine\nPOSTGRES_PASSWORD=%s\n' "$PGPASS" > /etc/engine/postgres.env
cat > /etc/engine/engine.env <<EOF
ENGINE_DATABASE_URL=postgres://engine:${PGPASS}@127.0.0.1:5433/engine?sslmode=disable
ENGINE_DATABASE_ALLOW_PLAINTEXT=true
ENGINE_API_TOKEN=${TOKEN}
ENGINE_API_LISTEN=127.0.0.1:18080
ENGINE_ADMIN_LISTEN=${TAILNET_IP}:8081
ENGINE_CADDY_ADMIN_URL=http://127.0.0.1:2019
ENGINE_EDGE_LISTEN=${GATEWAY}:${EDGE_PORT}
ENGINE_EDGE_AUTO_HTTPS=false
ENGINE_EDGE_ON_DEMAND=false
ENGINE_NODE_ID=node-1
ENGINE_WORK_DIR=/var/lib/engine/work
ENGINE_BUILDER=engine-build
ENGINE_BUILD_CACHE_MB=2048
ENGINE_KEEP_IMAGES=2
ENGINE_SHADOW_MAX_QUEUED=2
EOF
chown root:root /etc/engine/*.env; chmod 0600 /etc/engine/*.env
echo "API token (once): $TOKEN"
# Not secret; read by the firewall script of step 14.
printf 'PROXY_NETWORK=%s\nPROXY_CONTAINER=%s\nEDGE_PORT=%s\n' "$PROXY_NETWORK" "$PROXY_CONTAINER" "$EDGE_PORT" > /etc/engine/edge-firewall.env
```

If the platform's own website or API run as Coolify resources, add
`ENGINE_PROTECTED_RESOURCES=<uuid>,<uuid>` (their resource uuids) so the admin UI can never start,
stop or restart them ([admin-ui.md](admin-ui.md)). `engine-api` and `engine-controller` both read
this file, so one line covers both; with separate environment files, set it in both.

To let an admin change applications from the admin UI, add
`DEPLOYVERA_ADMIN_ACTION_TOKEN=<openssl rand -hex 32>` here and give the DeployVera API the same
value as its `ENGINE_ADMIN_ACTION_TOKEN`. It must differ from the owner lookup token and needs
`DEPLOYVERA_OWNER_LOOKUP_URL` ending in `/owners`. Unset: no such controls
([admin-ui.md](admin-ui.md)).

Backups of managed databases ([databases.md](databases.md#backups)) need a directory of their own:
`install -d -m 0700 -o engine -g engine /var/backups/engine-databases`, then
`ENGINE_DATABASE_BACKUP_DIR=/var/backups/engine-databases` here, a restart of `engine-controller`, and
an off-site copy, either the engine's own (step 21, i) or the server's job. Do not put it inside
`/var/backups/engine`, which
`engine-remove --delete-data` deletes. Not done on the server yet.

For the domain card of the admin UI to judge DNS and show certificates, add
`ENGINE_PUBLIC_ADDRESSES=<public IPv4>[,<IPv6>]`, the addresses customers' DNS must point to (unset:
addresses are only listed). The certificate is read from the first IPv4 of that list on port 443,
that is from the front proxy when there is one; `ENGINE_EDGE_PROBE=<ip:port>` names another place.
`engine-edge` counts traffic from a UDP log that Caddy sends to `127.0.0.1:9125`;
`ENGINE_EDGE_TRAFFIC_LISTEN=<loopback ip:port>` moves it, `off` turns the figures off. Restart
`engine-api` or `engine-edge` after a change.

While the admin UI is reachable over the VPN alone, the 2FA step can be left out:
`DEPLOYVERA_ADMIN_NO_UNLOCK=true` here and `ENGINE_ADMIN_NO_UNLOCK_USER_ID=<admin user id>` at the API.
Anyone with an admin token of the engine can then change customer applications; the API still
records every change under that admin. Unset both before the page becomes reachable otherwise.

This file sets no `ENGINE_SECRET_KEY_FILE`, so environment values are stored in clear text until
step 21. That is enough for the demos, not for a customer.

`ENGINE_SLEEP` is **not** set; `ENGINE_ALLOW_LOCAL_SOURCES` is not set. Plain-text Postgres is
allowed only because the address is the loopback.

**8. Postgres** (own container, own volume, loopback port 5433 only, 256 MiB). The volume goes at
`/var/lib/postgresql`, not `.../data` (Postgres 18 image, see [prod-demo.md](prod-demo.md) section 4).

```sh
docker pull postgres:18-trixie
PG_IMAGE=$(docker image inspect --format '{{index .RepoDigests 0}}' postgres:18-trixie); echo "$PG_IMAGE"   # note it down
docker run -d --name engine-postgres --restart unless-stopped --memory 256m \
  --log-opt max-size=10m --log-opt max-file=3 \
  -p 127.0.0.1:5433:5432 -v engine-pgdata:/var/lib/postgresql --env-file /etc/engine/postgres.env "$PG_IMAGE"
sleep 10; docker exec engine-postgres pg_isready -U engine -d engine
docker exec engine-postgres psql -U engine -d engine -Atc 'show data_directory'    # under /var/lib/postgresql
docker inspect engine-postgres --format '{{range .Mounts}}{{.Name}} -> {{.Destination}}{{println}}{{end}}'
docker restart engine-postgres; sleep 8; docker exec engine-postgres pg_isready -U engine -d engine
```

**9. Schema** (version 8).

```sh
env $(grep -E '^ENGINE_DATABASE' /etc/engine/engine.env | xargs) /opt/engine/current/engine-migrate   # engine schema is at version 8
docker exec engine-postgres psql -U engine -d engine -Atc 'select max(version) from engine.schema_version'   # 8
```

(`engine.env` is readable by root only, so the migration runs as root with just the two database
variables; the daemons read the file through systemd.)

**10. Caddy** (the edge's proxy; host network so it can bind the gateway address; the image's
default command would load a config that listens on port 80, so the command is overridden to start
without any configuration, admin API on the loopback only).

```sh
docker pull caddy:2
CADDY_IMAGE=$(docker image inspect --format '{{index .RepoDigests 0}}' caddy:2); echo "$CADDY_IMAGE"        # note it down
docker run -d --name engine-caddy --restart unless-stopped --network host --memory 128m \
  --log-opt max-size=10m --log-opt max-file=3 "$CADDY_IMAGE" caddy run
sleep 3; curl -sf http://127.0.0.1:2019/config/ && echo; ss -ltn | grep -E ':(80|443) ' | wc -l   # same count as in step 4
```

**11. The builder.** It belongs to the `engine` user's Docker configuration (that is where the
controller looks); the platform's own builder is not touched. The memory ceiling is 2 GiB here (docs/operations.md
uses 4 GiB as a general example); raise it only if a demo build is killed.

```sh
sudo -u engine -g docker -H docker buildx create --name engine-build --driver docker-container \
  --driver-opt memory=2g,cpu-shares=128,cpu-quota=100000,cpu-period=100000
sudo -u engine -g docker -H docker buildx inspect --bootstrap engine-build | head -n 12
docker inspect buildx_buildkit_engine-build0 --format '{{.HostConfig.Memory}} {{.HostConfig.CpuShares}}'  # 2147483648 128
```

**12. Units, then start.**

```sh
S=/root/engine-install; U=/etc/systemd/system
install -m 0644 $S/prod-demo/systemd/engine.slice $S/prod-demo/systemd/engine.target $U/
for d in controller api edge; do
  install -m 0644 $S/systemd/engine-$d.service $U/
  install -d -m 0755 $U/engine-$d.service.d
  install -m 0644 $S/prod-demo/systemd/common.conf $U/engine-$d.service.d/10-demo.conf
  install -m 0644 $S/prod-demo/systemd/$d.conf $U/engine-$d.service.d/20-exec.conf
done
systemctl daemon-reload
systemd-analyze verify engine.target engine-controller.service engine-api.service engine-edge.service
systemctl enable engine.target && systemctl start engine.target
sleep 10; systemctl --no-pager status engine-controller engine-edge engine-api | grep -E 'Active|Loaded:|●'
```

**13. Is it healthy?**

```sh
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:18080/v1/status; echo     # 200, every check ok
curl -s -o /dev/null -w '%{http_code}\n' http://$TAILNET_IP:8081/                   # the admin page answers on the tailnet only
ss -ltnp | grep -E ':(5433|2019|18080|8081|'"$EDGE_PORT"') '       # exactly the addresses of the change list
systemd-cgtop -n 1 -b | grep -E 'engine|Control' | head
```

**14. Firewall: let the proxy, and only the proxy, reach the edge.** The host's INPUT policy is DROP
(ufw), so without a rule the proxy cannot reach `$GATEWAY:$EDGE_PORT` (found on the first run: the
step that only tested the connection failed). `engine-edge-firewall` keeps a chain
`DV_ENGINE_EDGE_IN` (ACCEPT from the proxy container's address on its network to that gateway
address and port, DROP everything else to it) and a jump to it at position 1 of INPUT. It is
idempotent. A timer reruns it 30 s after boot and every 2 minutes, because the proxy's address
changes when it restarts and a ufw reload or a reboot drops the jump. Install it first, then test
from inside the proxy:

```sh
install -m 0644 /root/engine-install/prod-demo/systemd/engine-edge-firewall.service \
  /root/engine-install/prod-demo/systemd/engine-edge-firewall.timer /etc/systemd/system/
systemctl daemon-reload
systemctl start engine-edge-firewall.service && systemctl enable --now engine-edge-firewall.timer
iptables -S INPUT | sed -n 2p                  # -A INPUT -j DV_ENGINE_EDGE_IN
iptables -S DV_ENGINE_EDGE_IN                  # one ACCEPT (the proxy's address), one DROP
docker exec "$PROXY_CONTAINER" wget -S -T 3 -O /dev/null http://$GATEWAY:$EDGE_PORT/ 2>&1 | head -n 3
```

Any HTTP answer from inside the proxy, even 404 or 502, is a pass; a timeout or refusal is a fail:
stop. **The host itself can no longer reach `$GATEWAY:$EDGE_PORT`, by design** (so `curl` on the host
times out; test through the proxy or from a container on its network). Only the proxy's address
is let in: if the proxy container is stopped there is no ACCEPT line and the port stays closed.

**15. Demo workloads, tested through the edge only** (no public route yet). The image demo has no
public host at all. `<owner>` is the account of the two public demo repositories named in
[prod-demo.md](prod-demo.md) P3 (check the URLs first); health paths are those read there.

```sh
api() { curl -sS -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' "$@"; echo; }
B=http://127.0.0.1:18080/v1/workloads
api -X POST $B -d '{"id":"demo-image","port":80,"hosts":["demo-image.example.test"],"source":{"kind":"image","image":"traefik/whoami:v1.10"},"spec":{"limits":{"memory_mb":64}}}'
api -X POST $B/demo-image/deploy -d '{}'
api -X POST $B -d '{"id":"demo-hello","port":8080,"hosts":["'$HELLO_HOST'"],"source":{"kind":"git","url":"https://github.com/<owner>/hello-deployvera","ref":"main"},"spec":{"health":{"path":"/healthz"},"limits":{"memory_mb":256}}}'
api -X POST $B/demo-hello/deploy -d '{}'
api -X POST $B -d '{"id":"demo-mcp","port":8080,"hosts":["'$MCP_HOST'"],"source":{"kind":"git","url":"https://github.com/<owner>/deployvera-template-mcp-server","ref":"main"},"spec":{"health":{"path":"/health"},"limits":{"memory_mb":256}}}'
api -X POST $B/demo-mcp/deploy -d '{}'
# Watch the builds (the platform must not notice: load, memory), then until each release is live:
api $B/demo-image/releases; api $B/demo-hello/releases; api $B/demo-mcp/releases
curl -sS -H 'Host: demo-image.example.test' http://$GATEWAY:$EDGE_PORT/ | head -n 3
curl -sS -H "Host: $HELLO_HOST" http://$GATEWAY:$EDGE_PORT/ | head -n 3
```

Stop conditions of prod-demo.md section 8 apply from here on (memory available under 6 GiB, disk free
under 25 GiB, a neighbour probe failing).

**16. The route file** (the only change to the platform). One command does a to e of the agreed
procedure: records how the three customer hosts answer; copies the file in with the owner and mode of
its siblings; watches the proxy log for 15 s; asks the customer hosts again (answers must be
identical); waits up to 120 s for the demo host to answer over HTTPS; **on any failure removes the
file at once**. Before it, validate once more on the server: `ruby -ryaml -e 'YAML.safe_load(File.read(ARGV[0]))' /root/engine-install/engine-demo.yaml`.

```sh
place-route /root/engine-install/engine-demo.yaml "$HELLO_HOST" $CUSTOMERS
```

*The visitor's address behind the proxy.* Traefik forwards to Caddy over the private edge address,
so Caddy sees Traefik as the peer, drops the `X-Forwarded-For` Traefik sent and the app would see
Traefik's address. If an app must see the visitor (header mode), add to `/etc/engine/engine.env`
`ENGINE_TRUSTED_PROXIES=<range>`, the private range Traefik reaches the edge from (placeholder:
`10.0.0.0/8` style; take the real, narrowest range from the proxy network read in step 4, never a
public one), and restart `engine-edge`. Caddy then believes `X-Forwarded-For` only from that range
and gives the app exactly `X-Forwarded-For: <visitor>` and `X-Real-IP: <visitor>`; from any other
peer both are the peer's own address. Default (unset): nobody is trusted, the app sees the peer,
that is Traefik. Rules: header mode only, **leave it empty when `ENGINE_HOP` is on** (the edge
refuses both together; the hop acts on the address Caddy reports); `0.0.0.0/0` and `::/0` are always
refused; wider than `/8` (IPv4) or `/32` (IPv6), and any range that is not private, loopback or
CGNAT, need `ENGINE_TRUSTED_PROXIES_ALLOW_WIDE=1` (do not set it: the trusted proxy is our own).
Check with `curl -H 'X-Forwarded-For: 6.6.6.6' https://<demo host>/` on an app that echoes its
request headers: it must show your address, not `6.6.6.6` and not Traefik's.

Then the second demo host by hand, same eyes: `curl -sS -o /dev/null -w '%{http_code}\n' https://$MCP_HOST/`
and the three customer hosts once more. To remove it at any time: `rm "$PROXY_DIR/engine-demo.yaml"`.

**17. Verify from outside and record.** From a machine outside the tailnet:
`curl -sS https://$HELLO_HOST/` and `https://$MCP_HOST/` answer from the engine's containers; the
admin UI answers from the tailnet and nowhere else. Record, for the neighbour-impact section of
prod-demo.md: `docker stats --no-stream`, `systemd-cgtop`, `free -m`, `df -h /var/lib/docker`,
load, the answer times of the three customer hosts.

## Part C. After the demo works (not part of the first run)

**18. Backup.** A daily dump of the `engine` schema plus a restore rehearsal of that dump, run by
`bin/engine-backup-run` in a throw-away container of the **same image as `engine-postgres`** (so the
client version equals the server's and the host needs no `pg_dump`). The container joins only the
Postgres container's network namespace (not the host's), reads the password from
`/etc/engine/postgres.env` (never on a command line), runs as the owner of `/var/backups/engine`
with every capability dropped, a read-only root file system and 256 MiB. Rehearsed on a laptop
against a throw-away Postgres 18 container (dump, rehearsal, retention, wrong password); **not run
on the server yet**.

```sh
cd /root/engine-install
install -d -m 0755 /usr/local/libexec/engine
install -m 0755 backup.sh restore-rehearsal.sh /usr/local/libexec/engine/
install -m 0755 prod-demo/bin/engine-backup-run /usr/local/sbin/
install -m 0644 prod-demo/systemd/engine-backup.service prod-demo/systemd/engine-backup.timer /etc/systemd/system/
systemctl daemon-reload
systemctl start engine-backup.service       # first run by hand; the dump, then the rehearsal
journalctl -u engine-backup.service -n 30 --no-pager
ls -l /var/backups/engine                   # engine-<UTC time>.dump, -rw------- ; the directory is drwx------
systemctl enable --now engine-backup.timer
systemctl list-timers engine-backup.timer   # next run: 03:30 UTC plus up to 10 minutes
```

The journal must end with `rehearsal ok: ... restored N tables` (the rehearsal also prints the row
count of every table next to the live one). To check an older dump by hand:
`engine-backup-run rehearse engine-<time>.dump` (a file name from the backup directory). A failure
in either step makes the unit fail (`systemctl is-failed engine-backup.service`; nothing alerts
yet) and leaves no half-written dump behind. The rehearsal creates and drops its own scratch
database, so the live data is only read.

Retention: the newest 30 dumps are kept (a month of daily ones). Change it with
`ENGINE_BACKUP_KEEP=14` in `/etc/engine/backup.env` (`0600`; the unit reads it if it exists), then
`systemctl start engine-backup.service`. The laptop test dump of a near-empty schema was 58 KB; the real size is not known yet. The directory is
on the same disk as the database, so **it is not an off-site copy**.

**The dump holds the workloads' environment variables**, in clear text until step 21 is done. It is `0600` in a `0700`
directory; keep it so, and anything that copies it off this machine must encrypt it first.

**Off-site copy of these dumps: TODO, not part of this step** (step 21, i copies the customers'
backups only, not the engine's own database). The platform's own backup units and its off-site job
have not been read, so how the copy should join them (and with which encryption) is undecided; do
that after reading them. Until then the only copies are on this machine. The restore drill of
[prod-demo.md](prod-demo.md) section 6 follows.

**19. Transparent client IP (optional, per workload).**

> **Do not run this step while the platform's Traefik is the first hop on ports 80/443 (today).**
> The hop gives a workload the real visitor address only when **Caddy is the first hop** on 80/443,
> that is, after the cutover to Caddy-first. With Traefik in front, Caddy sees Traefik as the
> visitor, so the container would see the host's address, not the visitor's. Until the cutover, leave
> step 19 out (no `ENGINE_HOP`, no hop units) and run the first pilot workload with
> `client_ip_mode = "header"`.
>
> **Never put `:19180` (the platform's web IP proxy port) into an engine label, a workload's
> environment or a spec.** The platform's label guard would then disable *its own* transparent apps
> for everyone. The engine's hop uses `127.0.0.1:19280` (proxy) and `127.0.0.1:19281` (health).

Gives a workload with `spec.client_ip_mode = "transparent"` the visitor's address as the peer
address of its connections (per-IP rate limits that read `getpeername`). Skip it and nothing
changes: the mode is then refused at the edge (those hosts answer 503), the default `header` mode
does not need it.

*Topology.* The hop trusts the address Caddy sees as the visitor, which is right only while Caddy
is the first hop (see the box above). Behind another proxy (the demo's Traefik in front of the
edge) do not enable the mode: `ENGINE_TRUSTED_PROXIES` (step 16) is for header mode only, and the
edge refuses to start with both set.

*Preflight (read only, before anything is installed).* Write down what each prints:

```sh
sysctl net.ipv4.conf.all.rp_filter net.ipv4.conf.all.src_valid_mark
lsmod | grep xt_socket || echo "xt_socket not loaded"
docker network inspect "$PROXY_NETWORK" engine --format '{{.Name}} {{(index .IPAM.Config 0).Subnet}}'
```

- `src_valid_mark` is `1` when Tailscale runs on the host (it sets it), otherwise `0`. The
  rehearsal (`tests/e2e.sh`) ran with `1` and the default `rp_filter`; any other combination is
  **untested here**. If a transparent site hangs while the hop answers, `rp_filter` is the first
  suspect (not confirmed). `apply.sh` changes neither value.
- `lsmod` must print an `xt_socket` line. If not, `modprobe xt_socket` and check again; if it does
  not load, stop: the mangle rule cannot be installed and the hop stays off (503), never header mode.
- The two subnets must not overlap each other, and the `engine` network's subnet must not overlap
  any other Docker network on the host (`docker network ls -q | xargs docker network inspect
  --format '{{.Name}} {{range .IPAM.Config}}{{.Subnet}} {{end}}'`). The proxy's own bridge here is the
  coolify one; an overlap sends the container's answers to the wrong bridge.

*What it changes on the host* (all of it removed by `apply.sh remove` and `systemctl disable`):
policy routing (`ip rule pref 5110 fwmark 0x10000000/0x10000000 lookup 1530`, table 1530 holds
`local 0.0.0.0/0 dev lo` and the engine subnet), one mangle chain `ENGINE_HOP_DIVERT` with one jump
at position 1 of `mangle/PREROUTING`, one HAProxy container `engine-hop` in the host network (listens
on `127.0.0.1:19280` and `:19281` only), three small files under `/var/lib/engine/hop`, `/run/engine-hop/ready`.
Check first that the mark, the table and the preference are free: `ip rule; ip route show table all;
iptables -t mangle -S`. If the platform's own transparent web IP runs on this host, its mark
(`0x20000000`), table (1520), preference (5100) and ports (19180, 19181) differ; keep them
different. The hop's HAProxy runs with `noreuseport` (HAProxy's default would let two instances
share one port silently), and `engine-hop.service` runs `engine-hop-apply check-ports` before it
starts: if any port of `haproxy.cfg` is already bound, the unit fails with a clear message instead of
starting. Even then the edge would not use a wrong answerer (it needs the hop's own generation
string). IPv4 only: `apply.sh` refuses an `engine` network with IPv6.

```sh
cd /root/engine-install/transparent-ip      # ops/transparent-ip/ of the release
install -m 0755 apply.sh /usr/local/sbin/engine-hop-apply
install -m 0644 engine-hop-apply.service engine-hop-apply.timer engine-hop.service \
  engine-hop-reload.path engine-hop-reload.service /etc/systemd/system/
install -D -m 0644 90-engine-foreign.conf /etc/systemd/networkd.conf.d/90-engine-foreign.conf
docker pull haproxy:3.2-alpine
HOP_IMAGE=$(docker image inspect --format '{{index .RepoDigests 0}}' haproxy:3.2-alpine)
printf 'ENGINE_HOP_IMAGE=%s\n' "$HOP_IMAGE" > /etc/engine/hop.env && chmod 0600 /etc/engine/hop.env
install -d -o engine -g engine -m 0750 /var/lib/engine/hop
# the secret: written once into the edge's environment, never printed
printf 'ENGINE_HOP=true\nENGINE_HOP_KEY=%s\n' "$(openssl rand -hex 32)" >> /etc/engine/engine.env
systemctl daemon-reload
systemctl start engine-hop-apply.service && cat /run/engine-hop/ready      # subnet= and gateway=
systemctl enable --now engine-hop-apply.timer engine-hop-reload.path
systemctl restart engine-edge       # reads ENGINE_HOP; networkd's drop-in applies at its next restart
```

The edge starts the hop by itself: when the first transparent workload exists it writes
`/var/lib/engine/hop/haproxy.cfg` and `targets.map`, the path unit starts or reloads `engine-hop`,
and only after the hop reports that generation does the edge point Caddy at it.

*Test (a throw-away workload of yours, then from outside the host):*
`api -X PATCH $B/<id> -d '{"spec":{"client_ip_mode":"transparent"}}'` (the controller moves the
routes within a pass); `curl -sS https://<host>/` against an app that prints its peer address
(`getpeername`, or `ss -tn` inside the container) shows your address; with a forged header,
`curl -H 'X-Forwarded-For: 6.6.6.6' ...`, it still shows yours. Fail-closed check: `engine-hop-apply remove`
(or `systemctl stop engine-hop-apply.timer; rm /run/engine-hop/ready`), wait for the next edge
sync (at most `ENGINE_EDGE_RESYNC_SECS`, 60 s) and the host answers `503`, with `transparent
client IP is off` in the edge's journal; back to normal after `systemctl start engine-hop-apply`.
Back to header mode: PATCH the spec back, or `ENGINE_HOP=` off and restart the edge.

Undo: the step 19 row of the Undo table below. Rehearsal without the server:
`ops/transparent-ip/tests/e2e.sh` runs the real configuration, rules and a container-like namespace
in a privileged throw-away container (needs a kernel with `xt_socket`; not part of the gate).
`ops/transparent-ip/tests/apply-scope.sh` (in the gate) checks with stub commands that `apply.sh
remove` deletes only its own rule and that `check-ports` refuses a busy port. The unit files, the
timer and the reload path are **not** exercised by either: they have never run on a server.

**20. Moving one project (traffic step; optional, per project, one at a time).** Moves ONE stateless
project from the old runtime (Coolify) to the engine without stopping the old copy, and moves it back
in one command. Script: `deploy/prod-demo/bin/engine-cutover` (POSIX sh; needs `curl`, `docker`,
`jq`, root). It never starts, stops or edits the old copy and never touches Coolify.

*Several hosts.* `plan` and `switch` take up to 20 hosts (`<workload-id> <host> [host...]`); each gets
its own router in the one file (so the proxy keeps the certificate it already has for each), its own
baseline and its own check, and `back` confirms every one. The **first** host must be one the app serves:
it has to show the `Via` marker. A later host may be one the edge only redirects (`www_redirect` or a
redirect rule): the edge answers that itself without `Via`, so for those a 3xx with `Server: Caddy` and
no `Via` counts, and the switch refuses if the old copy already answers that way.

*How.* The engine workload is a **draft**: a live release, no hosts, `replicas` 0. `switch` gives it
the host and one replica, waits until the engine edge answers for that host (asked from inside the
proxy container, because the firewall of step 14 lets only the proxy in), then writes **one** file,
`$PROXY_DIR/engine-cutover-<workload>.yaml`: a Traefik router for that host with `priority: 10000000`
(Traefik's automatic priority is the length of the rule, a few dozen) and the same certificate
resolver as `engine-demo.yaml`, pointing at the edge. The highest priority wins, so that file alone moves
the host to the engine, and deleting it alone moves it back; the old copy keeps running the whole time. The proxy reloads
the directory by itself, no restart. The script then asks `https://<host>/` through the proxy on this
host (`curl --resolve`, certificate not checked: a local check) and requires the **`Via: ... Caddy`
header** that Caddy's reverse proxy adds to every response and neither Traefik nor the old copy sends
(seen with `caddy:2` 2.11.9 in `tests/cutover.sh`; the engine's edge uses the plain `reverse_proxy`
handler). Without it the switch undoes itself.

*Capacity.* The API sums the memory limits of all running workloads and answers 409 above the host's
memory. Customers' plan limits overcommit it by design (2026-12-23: 330 GB of limits on Coolify, 24 GB
of memory), so set `ENGINE_NODE_MEMORY_MB` (and `ENGINE_NODE_CPU_OVERCOMMIT`) in engine.env above the
sum of the workloads to be moved before moving them. `spec.cgroup_parent` caps each customer, not the host:
watch the host's real memory while moving.

*Settings.* Environment variables, or `KEY=value` lines in `/etc/engine/cutover.env` (mode 0600; read
like `/etc/engine/edge-firewall.env`, which already has `PROXY_CONTAINER`). `PROXY_DIR` is **new in a file**:
add it (`printf 'PROXY_DIR=%s\n' "$PROXY_DIR" >> /etc/engine/cutover.env`). The token, the API address, the edge address and the disk floor are read
from `/etc/engine/engine.env` (`ENGINE_API_TOKEN`, `ENGINE_API_LISTEN`, `ENGINE_EDGE_LISTEN`, `ENGINE_MIN_FREE_GB`; the token is never printed
and only travels through a pipe to `curl`).

| Variable | Default | Meaning |
|---|---|---|
| `PROXY_DIR`, `PROXY_CONTAINER` | none, required | the proxy's file-provider directory and container (as for `place-route`) |
| `ENGINE_ENV` | `/etc/engine/engine.env` | where the three engine values are read |
| `CUTOVER_CERT_RESOLVER` | read from `$PROXY_DIR/engine-demo.yaml` | certificate resolver name for the new router; none found = refuses |
| `CUTOVER_HTTPS_PORT` | `443` | the proxy's https port on this host (the check connects to 127.0.0.1) |
| `CUTOVER_PRIORITY` | `10000000` | router priority; must beat the old router's automatic one (check its labels for an explicit `priority`) |
| `CUTOVER_STATE_DIR` | `/var/lib/engine-cutover` | state files `<workload>.json` (0600): previous hosts and replicas, route file path, times; no secrets |
| `CUTOVER_MIN_FREE_GB` | `ENGINE_MIN_FREE_GB` of `engine.env`, else `15` | refuse when the Docker root has less free disk |
| `CUTOVER_DOCKER_ROOT` | `docker info` root dir | the path measured |
| `CUTOVER_WAIT_SECS` | `120` | bound of every wait |

```sh
install -m 0755 /root/engine-install/prod-demo/bin/engine-cutover /usr/local/sbin/
printf 'PROXY_DIR=%s\n' "$PROXY_DIR" > /etc/engine/cutover.env; chmod 0600 /etc/engine/cutover.env
engine-cutover plan   <workload-id> <host> [host...]   # read only: every check, and what switch would do
engine-cutover switch <workload-id> <host> [host...]
engine-cutover status <workload-id>
engine-cutover back   <workload-id>            # the way back, one step
```

*Domains added later.* A domain added or changed in the panel reaches the engine workload but not the
front proxy. `engine-cutover sync` (all switched workloads, or `sync <workload-id>`) rewrites a route
file when the set of hosts changed: the moved hosts plus the workload's current ones. A moved host is
never dropped (the old copy still knows it and would serve a stale site); wildcards and hosts named in
another engine route file are skipped with a message; a route file that is gone or emptied is not
recreated (it reports it: run `back`); when the API does not answer, nothing changes (exit 3). Hosts
added this way have no old copy behind them: `back` names them and they stop being served. `switch`,
`back` and `sync` take a lock on `PROXY_DIR` (`flock`). Install the timer (every minute, stopped with
`engine.target`):

```sh
install -m 0644 /root/engine-install/prod-demo/systemd/engine-cutover-sync.service \
  /root/engine-install/prod-demo/systemd/engine-cutover-sync.timer /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now engine-cutover-sync.timer
journalctl -u engine-cutover-sync.service -n 20     # silent unless something changed or failed
```

*Pre-flight list (the operator, before `switch`; `plan` checks the ones marked *).*
1. The project is **stateless**: no volume, no database inside it; its data lives elsewhere and
   stays where it is. Its environment variables are set on the engine workload (`PUT .../env`; the API never
   returns them), and the engine copy has been run once through the edge (step 15 style) and looked at.
2. Draft workload: a live release (an image), a port, **no hosts**, replicas 0 (after its first deploy,
   `POST .../stop`)*. Not Compose*, not `client_ip_mode: transparent`* (refused: the hop sees the visitor only when Caddy is
   the first hop, step 19 Topology; here the proxy is in front). The check path is `spec.health.path`, else `/`.
3. `GET /v1/status` healthy*; the host is **not** held by another engine workload or another engine route file*; the proxy container
   runs and reaches the edge (step 14 done)*; at least `ENGINE_MIN_FREE_GB` (15) free on the Docker root*.
4. The host answers **2xx, 3xx, 401 or 403** through the proxy now, from the old copy (the engine must then answer the same way: a site behind a password must ask for it there too), **without** a `Via ... Caddy` header*. Otherwise the
   way back could not be confirmed, or the two copies could not be told apart.
5. The old copy has no explicit router `priority` of 10000000 or more (`docker inspect` its labels). DNS and the certificate stay as
   they are: the host already has a certificate from the same resolver, which the new router reuses.
6. Do it in a quiet hour, one project, with the operator watching `engine-cutover status` and the site.

*Exit codes.* 0 done; 1 a check failed and **nothing was changed**; 2 usage; 3 something failed after the
first change (a failing `switch` has already undone itself: it prints `rolling back`) or `back` could not confirm that the old copy answers.

*Undo.* `engine-cutover back <workload-id>`: first empties the route file (a write reaches the proxy's directory watcher more reliably than a delete, which a rehearsal on a laptop bind mount sometimes missed; traffic is back on the old copy within the
proxy's reload), then asks the host again until it answers **without** the Via header, of the same class (2xx/3xx count as one)
and, if the old copy sent a body, with a body (an engine edge without a route also answers 200, empty, without the header), and only then sets the workload back to what the state file says
(a draft: no hosts, replicas 0), so no visitor ever meets an engine without a route, and last deletes the file. It is idempotent and works after a `switch`
that was killed at any point (the state file is written before the first change). **If the old copy does not answer, it says so loudly and exits
3; it does not start the old copy**: start it in the platform. Without the script: `rm "$PROXY_DIR/engine-cutover-<id>.yaml"`, then
`PATCH /v1/workloads/<id>` with `{"hosts":[],"replicas":0}`. `engine-stop` removes every `engine-cutover-*.yaml` first when `PROXY_DIR`
is set, so stopping the engine never leaves a host pointing at a stopped edge.

**21. Encrypt the stored environment values (before the first customer database).** Without this step
the values are in clear text in Postgres. The engine keeps running; the API and the controller are
restarted once. The order matters: **every engine binary must know the encrypted format before the
key is set**, because an older one gives the encrypted text to the container as the value.

```sh
# a. The new binaries are installed and running (step 6, then restart), still without a key.
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:18080/v1/status; echo
# b. A dump to fall back on. It holds the values in clear text.
systemctl start engine-backup.service
# c. The key: root owns it, the engine group may read it.
test ! -e /etc/engine/secret.key && (umask 077; openssl rand -hex 32 > /etc/engine/secret.key)
chown root:engine /etc/engine/secret.key; chmod 0640 /etc/engine/secret.key
```

**d. Copy the key into the password manager now**, not next to the dumps. If it is lost, every
encrypted value is lost with it.

```sh
# e. New writes are encrypted from here on.
echo 'ENGINE_SECRET_KEY_FILE=/etc/engine/secret.key' >> /etc/engine/engine.env
systemctl restart engine-controller engine-api
systemctl --no-pager status engine-controller engine-api | grep Active      # an unusable key file stops the start
# f. The rows that are already there: one transaction, safe to repeat.
E=$(grep -E '^ENGINE_(DATABASE|SECRET_KEY)' /etc/engine/engine.env | xargs)
env $E /opt/engine/current/engine-migrate encrypt-secrets      # encrypted N value(s)
env $E /opt/engine/current/engine-migrate encrypt-secrets      # encrypted 0 value(s): all of them open
docker exec engine-postgres psql -U engine -d engine -Atc \
  "select count(*) from engine.workload_env where value not like 'engine-sealed:v1:%'"     # 0
# g. Drop the old row versions from the table files (a short exclusive lock on each table).
docker exec engine-postgres psql -U engine -d engine -c 'vacuum full engine.workload_env' \
  -c 'vacuum full engine.releases' -c 'vacuum full engine.release_credentials'
# h. The first dump with encrypted values.
systemctl start engine-backup.service
```

Then deploy one demo workload that has a variable and check that the app sees it. The dumps made
before step h still hold clear values: they leave with the retention (30 days) unless you delete
them. The same goes for Postgres's write-ahead log until it is recycled.

**i. Copies of the backups in a bucket (optional).** Needs the key above and
`ENGINE_DATABASE_BACKUP_DIR`. Make a private bucket (R2, B2, S3), a key that may read, write and
delete objects in that bucket only, and a lifecycle rule that aborts incomplete multipart uploads. In
the admin UI: Ayarlar, Yedek hedefi, fill the form, Kaydet, "Bağlantıyı dene". Then "Şimdi yedekle" on
one database, wait for the copy, and open it once on another machine with `engine-migrate
decrypt-backup` and the key **from the password manager**: that proves both. See
[databases.md](databases.md#copies-in-a-bucket).

*Going back to a binary without encryption*, in this order:

```sh
systemctl stop engine-controller engine-api
E=$(grep -E '^ENGINE_(DATABASE|SECRET_KEY)' /etc/engine/engine.env | xargs)
env $E /opt/engine/current/engine-migrate decrypt-secrets      # with the new binary and the key
sed -i '/^ENGINE_SECRET_KEY_FILE=/d' /etc/engine/engine.env
# point /opt/engine/current at the older release, then:
systemctl start engine-controller engine-api
```

**22. Runtime logs in the admin UI (optional)** ([admin-ui.md](admin-ui.md#çalışma-kaydı-runtime-logs)).
Needs the platform's log collector (`/usr/local/lib/deployvera/app_logs.py`, `python3`, its rclone
settings for old days). Copy `ops/app-logs/` of the engine's repository to
`/root/engine-install/app-logs/`, then as root:

```sh
bash /root/engine-install/app-logs/install.sh install     # the reader, engine-app-logs.socket and @.service
ls -l /run/engine-app-logs.sock                            # srw-rw---- root engine
echo '{"action":"days","app":"000000000000000000000000"}' | sudo -u engine python3 -c \
  'import socket,sys;s=socket.socket(socket.AF_UNIX);s.connect("/run/engine-app-logs.sock");s.sendall(sys.stdin.buffer.read());print(s.recv(200))'
# b'{"days": [], "before": null}'
echo 'ENGINE_APP_LOGS_SOCKET=/run/engine-app-logs.sock' >> /etc/engine/engine.env
systemctl restart engine-api
```

Then open "Çalışma kaydı" of one resource. Undo: delete the line from `engine.env`, restart
`engine-api`, `install.sh uninstall` (the log data belongs to the collector and stays).
`engine-remove` does not know these files. Not run on a server yet.

**23. Private repositories over ssh, and deploy on push (optional).** Both need step 21: without the
encryption key nothing can be stored. ssh needs the client on the host:

```sh
apt-get install -y openssh-client; command -v ssh
```

Deploy on push limits wrong calls per visitor's address, so the engine must see that address. While
Traefik is the first hop, **`ENGINE_TRUSTED_PROXIES` is required here**: set it as step 16 describes and
restart `engine-edge`. Without it everyone, the forge included, arrives as Traefik's address, and
31 wrong calls a minute from anyone stop all pushes. Only with `ENGINE_HOP` on (step 19) does it stay
empty; the hop hands the address over itself. Do not go on until this prints a line:

```sh
grep -E '^(ENGINE_TRUSTED_PROXIES=.+|ENGINE_HOP=true)' /etc/engine/engine.env || echo "STOP: set it first"
```

The hook itself is off until both lines below are set. The listener stays on the loopback; the edge
reaches it because Caddy runs in the host network (step 10). Pick a host name for it, for example
`hooks.<your domain>`, and point its DNS record at the server.

```sh
HOOK_HOST=hooks.example.com            # yours
ss -ltn | grep ':19290 ' || echo free
cat >> /etc/engine/engine.env <<EOF
ENGINE_HOOK_LISTEN=127.0.0.1:19290
ENGINE_HOOK_URL=https://$HOOK_HOST
EOF
systemctl restart engine-api
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:19290/hooks/none      # 401
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:19290/v1/workloads            # 404
docker exec engine-postgres psql -U engine -d engine -c \
  "INSERT INTO engine.routes (host, upstreams) VALUES ('$HOOK_HOST', ARRAY['127.0.0.1:19290'])"
```

While the platform's Traefik is the first hop, the host also needs a route there, as the demo hosts
have (step 16): the same file with `$HOOK_HOST`, placed with `place-route`. Then from outside:

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST https://$HOOK_HOST/hooks/none            # 401
```

Then check that visitors are told apart. Send 31 wrong signatures from your own machine, and within the
same minute one from the server, whose address is another one:

```sh
# your machine: the last line is 429
for i in $(seq 31); do curl -s -o /dev/null -w '%{http_code}\n' -X POST \
  -H 'X-Hub-Signature-256: sha256=00' https://$HOOK_HOST/hooks/none; done | tail -n 1
# the server, at once: must be 401
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H 'X-Hub-Signature-256: sha256=00' \
  https://$HOOK_HOST/hooks/none
```

429 on the server means both arrive as one address: the range in `ENGINE_TRUSTED_PROXIES` is wrong.
Delete the route row again until it is right. Repeat this check whenever the proxy's network changes.

Turn it on per application in the admin UI: the application, "Git", "Otomatik yayını aç". Undo: delete
the route row and the two lines, restart `engine-api`. Not run on a server yet.

**24. Previews of pull requests (optional).** Needs step 23 and the edge as the first hop: every preview has a
host name of its own, and Traefik would need a route for each. Every open pull request of an application
with the switch on gets `<number>-<application>.<ENGINE_PREVIEW_DOMAIN>`
([management-api.md](management-api.md#previews-of-pull-requests)).

Use a domain that nothing else runs on, best a separately registered one:

- The code of a pull request runs on these names. A page on `7-shop.pr.example.com` can set cookies for
  `example.com`, so the names must not be below the domain of the site, the panel or a customer.
- There is no wildcard certificate. The edge asks for one certificate per preview when its address is first
  opened, and only for names that have a route. Let's Encrypt issues at most 50 new certificates per
  registered domain in 7 days (<https://letsencrypt.org/docs/rate-limits/>); below the platform's own
  domain, previews would use up what customers' names need. The names also become public in the
  certificate logs: put a password in front of the application if a preview must not be seen.

Add one wildcard DNS record, `*.pr.example.com`, to the server's address. Then:

```sh
PREVIEW_DOMAIN=pr.example.com          # yours
getent hosts 1-test.$PREVIEW_DOMAIN    # must be this machine
docker exec engine-postgres psql -U engine -d engine -tAc \
  "SELECT id FROM engine.workloads WHERE starts_with(id, 'pull-preview-')"   # must print nothing
echo "ENGINE_PREVIEW_DOMAIN=$PREVIEW_DOMAIN" >> /etc/engine/engine.env
systemctl restart engine-api
```

In the admin UI: the application, "Git", "Önizlemeleri aç". The webhook of the repository must also send pull
request events: GitHub "Pull requests" besides "Pushes"; GitLab "Merge request events"; Gitea "Pull Request"
and "Pull Request Synchronized". Open a pull request from a branch of the same repository, and check the
address and that it answers with `X-Robots-Tag: noindex`. Undo: "Önizlemeleri kapat" on every application
that has it, then remove the line and restart `engine-api`. Not run on a server yet.

## VPN access to databases

Only needed with `ENGINE_DATABASE_VPN_ADDRESS` ([databases.md](databases.md)). **Nothing in this
section has been run or tested on any machine.**

**Firewall.** A published Docker port does not pass the host's `INPUT` rules, and other containers on
the host can very likely reach it. This rule, in the chain Docker leaves to the operator, is meant to
drop every connection to the VPN ports that did not arrive on the VPN interface (replace the address
and `tailscale0`):

```sh
iptables -I DOCKER-USER -p tcp -m conntrack --ctorigdst 100.64.0.10 --ctorigdstport 20000:20999 \
  ! -i tailscale0 -j DROP
```

Check it from a container (`nc -z -w 3 100.64.0.10 20000` must fail) and from your own computer over
the VPN (it must work). Traffic that Docker hands to its userland proxy would not pass this chain,
which the first check shows. The rule is gone after a reboot unless the server's firewall saves it.

**Reboots.** Docker starts the database containers again by itself. When the VPN address is not there
yet, a container with a VPN port fails to start and stays down. Order Docker after the VPN service and
give the address up to a minute, in `/etc/systemd/system/docker.service.d/10-vpn.conf`:

```ini
[Unit]
After=tailscaled.service
Wants=tailscaled.service

[Service]
ExecStartPre=/bin/sh -c 'for i in $$(seq 60); do ip -o addr | grep -qF " 100.64.0.10/" && break; sleep 1; done'
```

A deploy or restart by the engine does not have this problem: without the address it starts the
database without the VPN port and writes a warning to the controller's log.

## Expected changes on the server

| Kind | What |
|---|---|
| Users, files | user `engine`; `/opt/engine/<version>/` and `current`; `/etc/engine/{engine.env,postgres.env}` (0600); `/var/lib/engine/{work,.docker}`; `/var/backups/engine` (empty until step 18, then the dumps); `/usr/local/bin/railpack`; `/usr/local/sbin/{engine-stop,engine-remove,place-route,engine-edge-firewall,engine-backup-run}`; `/usr/local/libexec/engine/{backup.sh,restore-rehearsal.sh}`; optionally `/etc/engine/backup.env`; `/etc/engine/edge-firewall.env`; `/root/engine-install` (delete after) |
| systemd | `engine.slice`, `engine.target` (enabled), `engine-{controller,api,edge}.service` with drop-ins, `engine-edge-firewall.{service,timer}`, `engine-backup.{service,timer}` (step 18; the timer enabled); step 19 only: `engine-hop-apply.{service,timer}`, `engine-hop.service`, `engine-hop-reload.{path,service}` (timer and path enabled into `engine.target`), and a networkd drop-in; nothing of the platform's units is edited |
| Docker | containers `engine-postgres`, `engine-caddy`, `buildx_buildkit_engine-build0`, and one per running demo (step 19 only: `engine-hop`, HAProxy in the host network with `NET_ADMIN` and `DAC_READ_SEARCH`); a short-lived `engine-backup-run` container each night (removed by `--rm`); volumes `engine-pgdata` and the builder's state volume; images `postgres:18-trixie`, `caddy:2`, (step 19 only: `haproxy:3.2-alpine`), the BuildKit image, `busybox:musl`, the demos' images (`engine/*` tags and `traefik/whoami`); the builder `engine-build` (**the platform's own builder untouched**) |
| Listening | `127.0.0.1:5433` (Postgres), `127.0.0.1:2019` (Caddy admin), `127.0.0.1:18080` (API), `<tailnet>:8081` (admin UI), `<proxy gateway>:8088` (edge), one `127.0.0.1:<ephemeral>` per running demo container; step 19 only: `127.0.0.1:19280` (hop) and `127.0.0.1:19281` (hop health). Nothing on a public address, nothing on 80/443, nothing on `127.0.0.1:8081`, nothing on 19180/19181 (the platform's) |
| Reverse proxy | one file, `engine-demo.yaml`, in the proxy's dynamic directory; two per-host certificates through the existing resolver (two ACME orders) |
| Firewall and routing | chain `DV_ENGINE_EDGE_IN` and one jump to it at position 1 of INPUT (iptables); step 19 only: chain `ENGINE_HOP_DIVERT` with one jump at position 1 of `mangle/PREROUTING`, `ip rule` preference 5110 (fwmark `0x10000000`) and routing table 1530; nothing else in the firewall changes, no sysctl is written |
| Transparent client IP (step 19, optional) | `/usr/local/sbin/engine-hop-apply`, `engine-hop-apply.{service,timer}`, `engine-hop.service`, `engine-hop-reload.{path,service}`, `/etc/engine/hop.env`, `/etc/systemd/networkd.conf.d/90-engine-foreign.conf`, `/var/lib/engine/hop/`, `/run/engine-hop/ready`; two lines in `engine.env`; container `engine-hop` (HAProxy, host network, loopback ports 19280/19281); ip rule 5110, table 1530, mangle chain `ENGINE_HOP_DIVERT` |
| Moving one project (step 20, optional) | `/usr/local/sbin/engine-cutover`, `/etc/engine/cutover.env` (0600), `/var/lib/engine-cutover/<workload>.json` (0600); while a project is moved: one file `engine-cutover-<workload>.yaml` in the proxy's dynamic directory, and on the engine workload `hosts` and `replicas` set. Nothing of the old copy changes |
| Deploy on push (step 23, optional) | two lines in `engine.env`, `127.0.0.1:19290`, one row in `engine.routes`, one host in the front proxy; package `openssh-client` |
| Previews of pull requests (step 24, optional) | one line in `engine.env`, one wildcard DNS record |
| Encrypted values (step 21) | `/etc/engine/secret.key` (0640, `root:engine`) and one line in `engine.env` |
| Not changed | the platform's database, Coolify, Traefik's own configuration, the rest of the firewall, sysctl, cron, other timers, the proxy's networks |

## Disk

All on `/var/lib/docker` (73 % used on 2026-12-21; the size of the volume was not read). **Estimates,
none measured on the server** (sizes of the same images on an arm laptop): Postgres image 0.7 GB,
Caddy 0.1, BuildKit 0.2, whoami 0.02, two demo apps at most 0.8 GB per release and two releases kept
(`ENGINE_KEEP_IMAGES=2`) = up to 1.6, build cache capped at 2.0 (`ENGINE_BUILD_CACHE_MB=2048`),
database and logs under 0.2: **about 5 GB at the ceiling, about 3 GB typical**. The platform's 75 %
warning is two points away; whether 5 GB crosses it depends on the volume size, which the operator
reads in step 4 **before step 8**. If it would, lower the cache cap to 1024 or free space first.

Guard: the controller refuses a new build while the Docker root has less than `ENGINE_MIN_FREE_GB`
(default 15) free and warns in the release log below `ENGINE_WARN_FREE_GB` (default 25); neither is
set in the environment file above, the defaults apply (see [operations.md](operations.md) section 2).
`ENGINE_BUILD_CACHE_MB` is one cap over every engine builder, not per builder.

Pruning: the controller keeps the last `ENGINE_KEEP_IMAGES` releases' images per workload and
removes the other `engine/*` tags; the layers go with their last tag. Docker's global
`image prune` is **no longer called** (it removed every dangling image of the host, the platform's
included; changed in this PR because the engine shares this Docker). Untagged leftovers of failed
builds stay until the next build-cache trim. The platform's own retention timer is not read yet and
might prune what the engine needs (step 4 asks).

## Undo, in the order a problem is most likely

| Problem at | Undo |
|---|---|
| step 16 | `rm "$PROXY_DIR/engine-demo.yaml"` (`place-route` does this itself); the proxy reloads the directory, no restart |
| anything after step 12 | `engine-stop` (daemons, workload containers, Caddy, Postgres, builder stopped; data kept; the firewall chain, its jump, its timer and units removed, so a later start repeats step 14); `engine-stop --remove-route` also removes the route file |
| steps 5 to 12 | `engine-remove` (everything above; the data volume and dumps stay), then `engine-remove --delete-data` only if the data is not wanted. Both touch only names of this document |
| step 18 | `systemctl disable --now engine-backup.timer`, then `rm /etc/systemd/system/engine-backup.{service,timer} /usr/local/sbin/engine-backup-run`, `rm -r /usr/local/libexec/engine`, `systemctl daemon-reload` (`engine-remove` does all of this); the dumps in `/var/backups/engine` stay unless `engine-remove --delete-data` |
| step 19 | In this order, engine names only: `systemctl disable --now engine-hop-apply.timer engine-hop-reload.path engine-hop.service`; then `engine-hop-apply remove` (after the timer is gone, so nothing re-adds the rules; it deletes only the rule with the engine's mark and table, the chain `ENGINE_HOP_DIVERT` and its jump, table 1530, the state file); then `docker rm -f engine-hop`; then `rm /etc/systemd/system/engine-hop-apply.{service,timer} /etc/systemd/system/engine-hop.service /etc/systemd/system/engine-hop-reload.{path,service} /usr/local/sbin/engine-hop-apply /etc/systemd/networkd.conf.d/90-engine-foreign.conf`, delete the two `ENGINE_HOP` lines (`ENGINE_HOP`, `ENGINE_HOP_KEY`) from `/etc/engine/engine.env`; then `systemctl daemon-reload` (and restart `engine-edge` if it stays up). `engine-remove` does all of it; `engine-stop` deliberately leaves the host rules in place (they only touch packets with the engine's mark; the hop's units stop with `engine.target`). The pinned `haproxy` image and `/etc/engine/hop.env` (removed with `/etc/engine`) stay until you remove them; without the networkd file networkd's default applies again (it may delete rules it does not manage at its next restart) |
| step 20, a moved project | `engine-cutover back <workload-id>` (removes the route file, resets the workload, checks the old copy answers); or `rm "$PROXY_DIR/engine-cutover-<id>.yaml"` and PATCH `{"hosts":[],"replicas":0}` |
| step 21 | the "going back" commands at its end; never delete the key file while encrypted rows exist (`engine-remove` keeps it with the data; `--delete-data` removes both) |
| a bad Postgres minor | `engine-backup-run backup` first (it dumps with the running container's own image), then recreate `engine-postgres` from the previous digest on the same volume |

## Measured on the server (first run, 2026-12-21; reported by the operator, not re-measured here)

| What | Value |
|---|---|
| Build time | `demo-hello` (Railpack path) 2 min 17 s; `demo-mcp` (Dockerfile path) 52 s |
| Idle memory | whoami 1.7 MB, hello 18 MB, mcp 22 MB, BuildKit container 278 MB, Caddy 12 MB, Postgres 37 MB |
| Disk | `/var/lib/docker` at 74 % after the platform's own retention run |
| Load | stayed around 2.5 during the whole run |

BuildKit is the largest resident piece (278 MB, inside the builder's 2 GiB ceiling); the engine's
three daemons were not part of this list.

## Not verified, said plainly

- Part B was run once by the operator (results above). What changed since is tested only as listed:
  `place-route`'s `code()` has a stub-curl test (`deploy/prod-demo/tests/place-route-code.sh`, in
  the gate's fmt step); `engine-edge-firewall` has a container test (`tests/edge-firewall.sh`,
  manual, in a throw-away network namespace, iptables-nft) but was **not** compared with the script
  the operator installed by hand on the server; the status check has unit and integration tests.
- The unit files pass `systemd-analyze verify` (systemd 255 in a container; the server has 249).
  `render-route` was run on good and bad input. `engine-stop` and `engine-remove` were only
  syntax-checked: rehearse them on a throw-away machine before using them (prod-demo.md section 7).
- `place-route` and `engine-stop` take the proxy container and directory from `PROXY_CONTAINER` and
  `PROXY_DIR` (values read in R5, kept out of this repository). Whether the container has a
  health check was not read: the guard accepts `healthy`, or `running` when there is none.
- The platform's guard timers (step 4) and its backup units are unread: they may interfere.
- Step 19: the units (`engine-hop.service` with its `check-ports` pre-check, the apply timer, the
  reload path unit) and the path-triggered reload were **never run on the server**. Only
  `apply.sh`, the HAProxy configuration and the rules were rehearsed in a throw-away container
  (`tests/e2e.sh`), and `noreuseport` was checked on a laptop with HAProxy 3.2 (a second HAProxy
  with default settings fails to bind the same port; a reload with `noreuseport` dropped no request in
  a 150-request poll). Whether the hop gives the real visitor address in production is untested: it needs
  Caddy as the first hop.
- The demo repository URLs and ports, and that both build within the builder's 2 GiB.
- The disk numbers above are estimates.
- Step 20: `deploy/prod-demo/tests/cutover.sh` rehearses `engine-cutover` on a laptop against a real Traefik v3.7 and a real
  Caddy 2, with a stand-in for the old copy and a **stand-in for the engine API** (no engine binary, no Postgres, no
  firewall, no certificate authority). Not seen on the server: Coolify's real labels and priority, the real edge's `Via` header
  (assumed from Caddy's default; if it is missing, `switch` undoes itself at its last step and nothing stays changed),
  `wget` inside the real proxy container, the real controller starting the container on `replicas=1`, and that a draft
  workload is created with `replicas` 0 and no hosts by the steps of step 15 plus `POST .../stop`.
- Binaries built by the gate under emulation have not run on the server's architecture; step 12 is
  the first run. The `Slice=` memory ceiling (768 MiB for the three daemons) is a guess from idle
  measurements (about 11 MB controller); the builds' memory is the builder's, not the slice's.
