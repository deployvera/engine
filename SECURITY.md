# Security policy

This engine runs customer workloads, so security reports are taken seriously.

## Reporting a vulnerability

Please do not open a public issue. Use GitHub's private vulnerability reporting on this
repository (Security tab, "Report a vulnerability"). A dedicated security contact address will be
published here before the project goes public.

Include what you found, how to reproduce it and what you think the impact is. We aim to
acknowledge a report within three working days.

## Scope notes

- The engine has no authentication layer of its own: access to its Postgres database is access
  to the engine. Keep the database on a private network or WireGuard and use a dedicated role per
  component (the agent needs write access to `engine.instances` only; the edge only reads
  `engine.routes`).
- The database connection currently has no TLS; do not expose it to untrusted networks.
- The agent needs access to the Docker socket, which is root-equivalent on the node.
- Secrets must not be stored in the schema tables; workloads reference them.
