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
| `engine.routes` | Routing: host to ready upstreams (`address:port`) | scheduler, or a client for static setups | edge |

One writer per table keeps reasoning simple. `instances` has no foreign key to `nodes` on
purpose: an agent may report before its node is registered.

## Notifications

Every change of `engine.routes` runs `NOTIFY engine_routes` (statement-level trigger). The edge
`LISTEN`s, then reads the table, so a change can never fall between the two. Consumers coalesce
bursts into one reload.

## Writing a client

Insert or update the desired tables in your own transaction; bump `workloads.generation` when
you change a workload's spec. For a static setup, write `engine.routes` directly:
[examples/routes.example.sql](../examples/routes.example.sql).

## Compatibility rules

- A change is a new numbered SQL file; released files are never edited.
- Within version 1, changes are additive. Removing or repurposing a column needs a new major
  version of the contract and a migration period where both are supported.
- Secrets never go into these tables in clear text: `spec` carries references, not values.

## Known limits

The Postgres connection is currently plain TCP (no TLS). Run it over a private network or
WireGuard until TLS support lands.
