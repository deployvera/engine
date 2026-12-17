# Engine

[![Deployed on DeployVera](https://raw.githubusercontent.com/deployvera/.github/main/badges/deployed-on-deployvera.svg)](https://deployvera.com/?utm_source=github&utm_medium=badge&utm_campaign=deployed-on&utm_content=deployvera-engine)

A small platform engine for running customer apps on a handful of servers: a per-node agent,
an edge router, a builder and a scheduler, glued together by a documented Postgres schema.
It is being built to replace Coolify at DeployVera, and is written so it can be open-sourced.

- **License:** [AGPL-3.0-only](LICENSE). Anyone who runs a modified engine as a network service must offer
  their users the source of those modifications.
- **Status:** early. Nothing here is deployed to production.
- **Docs:** [schema contract](docs/schema.md) · [provider plugins](docs/providers.md) ·
  [prior art](docs/prior-art.md) · [management API design](docs/management-api.md) · [roadmap](docs/roadmap.md) ·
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
| Scheduler: placement rule (most free RAM, never onto a draining node) | `crates/scheduler` | rule and tests only |
| Builder: BuildKit builds, push to the registry | `crates/builder` | design only |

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

```bash
# schema
ENGINE_DATABASE_URL=postgres://... cargo run -p contract --bin engine-migrate

# agent: JSON lines on stdout; set ENGINE_NODE_ID too to mirror into Postgres
cargo run -p agent --bin engine-agent

# edge: needs a running Caddy with its admin API
cargo run -p edge --bin engine-edge
```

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
