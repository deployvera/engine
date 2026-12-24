# Security policy

This engine runs customer workloads, so security reports are taken seriously.

## Reporting a vulnerability

Please do not open a public issue. Use GitHub's private vulnerability reporting on this
repository (Security tab, "Report a vulnerability").

Include what you found, how to reproduce it and what you think the impact is. We aim to
acknowledge a report within three working days.

## Scope notes

- The management API needs a token on every `/v1` call (scopes `read`, `deploy`, `write`, `admin`); the admin UI
  has its own sign-in. Keep both on a private network anyway.
- Access to the engine's Postgres database is access to the engine. Keep it on a private network and,
  for a remote host, use `sslmode=require`.
- The agent needs access to the Docker socket, which is root-equivalent on the node.
- Environment values are stored encrypted only when `ENGINE_SECRET_KEY_FILE` is set
  ([docs/prod-install.md](docs/prod-install.md), step 21); without it they are clear text in Postgres.
- Known open points are listed in [docs/security-review.md](docs/security-review.md).
