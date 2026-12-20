# Admin UI (slice 3h)

Design, 2026-12-20. Nothing here is built. The operator wants the operational views of Coolify,
reproduced for the engine: servers, applications, deployments, logs. It is for the operator
only and is **never reachable from the public internet**.

## Reachability

- A separate listener of the `api` daemon, bound to the VPN (tailnet) address only; the address is a
  configuration value, never written in the repository.
- No route to it exists in the public edge: the edge's routing table and the Caddy configuration
  never mention it, and a test says so.
- Requests whose `Host` or `Origin` is not the admin listener's own are refused (DNS rebinding and
  cross-site requests from a browser on the VPN). Authentication is the existing bearer token in a
  header, never a cookie.
- Every action goes through the management API and lands in the audit log with the token's name.

## Shape

- Server-rendered HTML in the `api` daemon, assets embedded in the binary: no Node toolchain, no
  extra process, nothing resident beyond the listener. Its memory is measured against
  [bench.md](bench.md) in the change that adds it.
- Views, in the order of the operator's daily work: servers and daemon health (the
  `/v1/status` data), applications with their state, one application (releases, variables by name only,
  hosts, limits), a release with its build log, live logs, the shadow report ([migration.md](migration.md)
  section 4), and the import verification report.

## Licence note

Coolify is Apache-2.0 (checked against its `LICENSE` file on 2026-12-20; it has no `NOTICE` file). Apache-2.0
may be combined into this AGPL-3.0 project. The views are **reimplemented** from how Coolify's
screens are organised and what an operator needs from them; its Blade and Livewire files are of a
different stack and are not copied. Should any file or text be adapted, it carries the header
comment and gets a `NOTICE` entry in the form [CONTRIBUTING](../CONTRIBUTING.md) describes.
