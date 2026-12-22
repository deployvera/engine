# Engine

[![Deployed on DeployVera](https://raw.githubusercontent.com/deployvera/.github/main/badges/deployed-on-deployvera.svg)](https://deployvera.com/?utm_source=github&utm_medium=badge&utm_campaign=deployed-on&utm_content=deployvera-engine)

A small platform engine for running customer apps on a handful of servers: a per-node agent,
an edge router and a builder, glued together by a documented Postgres schema.
It is being built to replace Coolify at DeployVera, and is written so its source can be published.

- **License:** [FSL-1.1-ALv2](LICENSE), source-available. You may read, run and change it, but not offer it to
  others as a commercial product or service that competes with it. Each version becomes Apache-2.0 two years
  after it is published.
- **Status:** early. It runs one pilot app in production at DeployVera, beside Coolify; customer apps
  have not moved yet.
- **Docs:** [schema contract](docs/schema.md) · [provider plugins](docs/providers.md) ·
  [prior art](docs/prior-art.md) · [management API design](docs/management-api.md) · [managed databases](docs/databases.md) · [roadmap](docs/roadmap.md) ·
  [architecture (Turkish, full)](docs/tr/mimari.md) · [contributing](CONTRIBUTING.md) ·
  [security policy](SECURITY.md)

## Architecture in short

The engine never polls. State is read once, then followed through events (Docker events,
Postgres `LISTEN/NOTIFY`, streaming connections). On the reference host, Coolify spent about a
third of the CPU on periodic status queries; avoiding that is the design's first rule.

```mermaid
flowchart LR
  client[client: panel, CLI, script] -->|desired state| pg[(Postgres<br/>engine schema)]
  pg -->|observed state| client
  agent[agent, one per node] -->|instances| pg
  pg -->|NOTIFY routes| edge[edge-sync + Caddy]
  edge -->|reverse proxy| apps[app containers]
  agent --- docker[Docker] --- apps
  builder[builder: BuildKit] -->|push| registry[(OCI registry)]
  docker -->|pull| registry
```

| Component | Crate | State |
|---|---|---|
| Agent: follows Docker events, writes container state to stdout and `engine.instances` | `crates/agent` | working |
| Schema contract: versioned SQL, `engine-migrate`, version check | `crates/contract` | working |
| Edge: renders `engine.routes` into Caddy's JSON config and reloads it on `NOTIFY` | `crates/edge` | working (first slice) |
| Controller: builds, health-checks, swaps, rolls back, cleans up | `crates/controller` | working |
| Management API and admin UI | `crates/api` | working |
| Builder: Dockerfile, Railpack and Compose builds on BuildKit (images stay on the node) | `crates/builder` | working |

Key decisions (details in the [Turkish architecture doc](docs/tr/mimari.md), section 9):

- **Docker underneath, no Kubernetes.** A thin engine over Docker keeps existing host tooling;
  k3s is re-evaluated beyond about eight servers.
- **The Postgres schema is the contract.** Clients write desired state; the agent and controller
  write observed state; the edge reads routes. No component depends on a particular control panel.
- **Caddy at the edge**, driven by a small Rust sync process. Static sites are served from disk, no containers.
- **Zero-downtime moves:** new copy on the target, health check, flip the route, stop the old one.
  Databases move through replication, never copy-and-restart. No scale-to-zero.
- **Provider specifics sit behind plugins**; the default needs only WireGuard and plain DNS.

## Try it

One server, one Postgres, Docker with BuildKit, [Railpack](https://railpack.com) on the `PATH`
(only for apps without a Dockerfile). Replace the connection string with your own.

```bash
export ENGINE_DATABASE_URL=postgres://engine:secret@localhost/engine   # remote host: add ?sslmode=require

cargo run -p contract --bin engine-migrate                    # schema
cargo run -p controller --bin engine-controller &             # builds, runs, swaps
ENGINE_API_TOKEN=change-me-to-something-long cargo run -p api --bin engine-api &
cargo run -p edge --bin engine-edge &                          # needs a running Caddy admin API

T="Authorization: Bearer change-me-to-something-long"
curl -s -H "$T" -H 'Content-Type: application/json' localhost:8080/v1/workloads -d '{
  "id": "hello", "port": 3000, "hosts": ["hello.example.com"],
  "source": {"kind": "git", "url": "https://github.com/example/app.git", "ref": "main"}}'
curl -s -H "$T" -X POST localhost:8080/v1/workloads/hello/deploy      # 202, a release is queued
curl -s -H "$T" localhost:8080/v1/workloads/hello/releases/1          # status and build log
curl -s -H "$T" -X POST localhost:8080/v1/workloads/hello/rollback    # back to the previous release
```

`ENGINE_API_TOKEN` is the bootstrap administrator. For anything that automates calls, create a
scoped token (`POST /v1/tokens`, scopes `read`, `deploy`, `write`, `admin`) and keep the bootstrap
value offline; every write lands in `GET /v1/audit`.

A repository with a `Dockerfile` is built with Docker, anything else with Railpack. A deploy starts
the new container beside the old one, waits for `GET /` (configurable) to answer, then moves the
route; if it never answers, the old container keeps serving and the release is `failed` with the
container's last log lines. The API only writes desired state to Postgres and reads the result; the
controller does the work and follows changes through `NOTIFY` instead of polling. The `agent`
(`cargo run -p agent --bin engine-agent`, with `ENGINE_NODE_ID` to mirror into Postgres) is for
multi-node setups and is not needed on one server yet.

All configuration comes from environment variables; see [examples/engine.env.example](examples/engine.env.example).
No domain, address or secret is built into the code.

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked   # integration tests are skipped unless the variables below are set
cargo deny check                  # license and advisory policy (deny.toml)
```

Integration tests: `DOCKER_TESTS=1` (a Docker daemon), `ENGINE_TEST_DATABASE_URL` (a throwaway
Postgres), `ENGINE_TEST_CADDY_ADMIN_URL` (a Caddy on the host network, with port 8080 free).
CI runs all of them.
