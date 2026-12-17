# Contributing

Thanks for helping. The project is early and its license is not chosen yet, so for now we
accept contributions only from people we know; open an issue first to discuss anything larger
than a small fix.

## Ground rules

- Code, comments, commit-independent docs and the README are in English. Turkish documents live in `docs/tr/`.
- No secret, real domain name, IP address or customer data in code, tests, docs or examples.
  Configuration comes from the environment; examples use `example.com` and RFC 5737 addresses.
- The engine does not poll. Follow events; if you must read state periodically, say why in the PR.
- Provider-specific behavior goes behind an interface (see [docs/providers.md](docs/providers.md)).
- Schema changes are new numbered files in `crates/contract/schema/` and must be additive
  ([docs/schema.md](docs/schema.md)).

## Before you open a pull request

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny check
```

New logic comes with a test. Tests that need Docker, Postgres or Caddy skip themselves unless
their environment variables are set (see the README); CI sets all of them.

Dependencies must have a license allowed by `deny.toml`. Adding a dependency needs a reason in the PR.

## Commits

Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:` ...). Say what was wrong or missing and
why this approach was chosen, not only what changed.
