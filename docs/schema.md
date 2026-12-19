# Schema contract

The engine's components and its clients talk through one Postgres schema, `engine`. It is a
contract, not an implementation detail: anything that writes the *desired* tables can drive the
engine, and nothing in the engine depends on a specific control panel.

The SQL lives in `crates/contract/schema/` as numbered files. `engine-migrate` applies them and
records the version in `engine.schema_version`. Components refuse to start against a schema older
than the version they were built for; newer schemas are fine because changes within a contract
version are additive (new tables, new nullable or defaulted columns).

## Tables and who writes them

| Table | Meaning | Written by | Read by |
|---|---|---|---|
| `engine.nodes` | Desired: the servers, their private address, `draining` flag | client / operator | scheduler |
| `engine.workloads` | Desired: image, replicas, port, hosts, spec, `generation` | client | scheduler |
| `engine.instances` | Observed: containers per node (state, exit code, health) | agent | client, scheduler |
| `engine.routes` | Routing: host to ready upstreams (`address:port`); `workload_id` is set on routes the controller wrote | controller, or a client for static setups | edge |
| `engine.releases` | One row per deploy attempt: status, image, log, error (contract 2) | client (queues), controller (progress) | client |
| `engine.api_tokens` | Management API tokens: SHA-256 of the token, scopes, usage, revocation (contract 3) | API | API |
| `engine.audit_log` | One row per state-changing or refused API call; no request bodies (contract 3) | API | API |
| `engine.workload_env` | Environment variables of a workload (contract 2) | client | controller |

One writer per table keeps reasoning simple. `instances` has no foreign key to `nodes` on
purpose: an agent may report before its node is registered.

## Notifications

Every change of `engine.routes` runs `NOTIFY engine_routes` (statement-level trigger). The edge
`LISTEN`s, then reads the table, so a change can never fall between the two. Consumers coalesce
bursts into one reload.

`engine_work` wakes the controller: any change of `engine.workloads` and every new
`engine.releases` row. Releases do not fire on update, so the controller's own progress
bookkeeping never wakes it. `NOTIFY` is lossy by nature, so the controller also resyncs on a timer.

## Deploying (contract 2)

A workload has a `source` (a git repository, or an image) and a `spec` (health check, limits,
drain time, build strategy). A client queues work by inserting a release:

- `status = 'queued'`: build the source (Dockerfile in the repository, otherwise Railpack), then deploy.
- `status = 'built'` with an `image`: deploy that image (image sources, restarts, rollbacks).

The controller builds, starts a new container next to the live one, waits until it passes the
health check, moves the route, then retires the old container after `drain_seconds`. If the new
container never becomes healthy the release is `failed` and the old one keeps serving.
`workloads.generation` counts changes of the desired state; `observed_generation` is the generation
whose replicas and routes the controller has applied. Container-level changes (environment, port,
limits) take effect at the next deploy or restart.

## Writing a client

Insert or update the desired tables in your own transaction; bump `workloads.generation` when
you change a workload's spec. For a static setup, write `engine.routes` directly:
[examples/routes.example.sql](../examples/routes.example.sql).

## Compatibility rules

- A change is a new numbered SQL file; released files are never edited.
- Within version 1, changes are additive. Removing or repurposing a column needs a new major
  version of the contract and a migration period where both are supported.
- Secrets never go into these tables in clear text: `spec` carries references, not values.
  Exception for now: `workload_env` stores values in clear text (the management API never returns
  them) until an encrypted secret store lands in a later contract version.

## Known limits

The Postgres connection is currently plain TCP (no TLS). Run it over a private network or
WireGuard until TLS support lands.
