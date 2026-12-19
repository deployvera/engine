# Security review before the gate opens

Status, 2026-12-20: **the review has not been done.** This file is its plan and the list of gaps
already known from reading the code. The gate in [migration.md](migration.md) stays closed until
every row below is closed (fixed and tested) or accepted in writing by the founder with the risk
named. The review is done by someone who did not write the code under review, with the
`security-reviewer` agent as a first pass and a human reading the result.

## Threat model in one paragraph

Customers run code the engine does not trust. The engine builds their repositories and runs their
containers on shared machines, holds their environment values, and exposes a management API to the
panel. A customer must not be able to read or affect another customer's containers, networks, disk,
logs or secrets, reach the engine's own database or the host, exhaust the machine for others, or
learn secrets from build output.

## Review areas

| Area | Question | How it is checked | Known state (from the code) |
|---|---|---|---|
| Tenant isolation: network | Can container A open a connection to container B, to the host or to the engine's Postgres? | A test starts two workloads and tries it from inside; firewall and network rules reviewed | **Open.** All containers share Docker's default bridge, so they can reach each other. Fix in 3c: a network per workload (or per customer), no inter-container traffic, only the edge reaches published ports |
| Tenant isolation: disk | Can a container read another's data, the host's files or the Docker socket? | Mounts of every created container inspected; test tries host paths | Engine mounts nothing and never mounts the Docker socket; there are no volumes yet. Re-check when volumes arrive |
| Tenant isolation: process and privilege | What can code in a container do to the host? | Created containers inspected for capabilities, user, PID limit, `no-new-privileges`, read-only root, seccomp profile | **Open.** Containers use Docker's defaults. Fix in 3c: drop all capabilities except a short list, `no-new-privileges`, PID and memory limits always set, non-root where the image allows |
| Tenant isolation: resources | Can one app starve the others (memory, CPU, disk, processes, log volume)? | Limits inspected; stress test | Memory and CPU limits exist when the spec sets them; no default. **Open:** defaults, PID limit, log caps |
| Build sandbox | Can a repository's build code reach the engine host, other builds or runtime containers? | Hostile sample repositories: a Dockerfile that scans the network, one that reads `/proc`, one that tries `--network=host` and `--privileged` | Builds run on the same Docker daemon as runtime containers and share its default bridge. Build tools inherit the controller's whole environment (database URL, API token). **Open.** Fix in 3c: an allow-listed environment for child processes; builds on a separate build network; a dedicated build host before untrusted customers (founder question) |
| Build secrets | Can a build variable leak through the log, the image, the process list or the cache? | Tests exist: log masking, `docker history`, no command-line values | Covered by tests in `crates/builder/tests`; short values (under four characters) are not masked, accepted and documented |
| Runtime secrets | Where do environment values live and who can read them? | Code and database read | Clear text in `workload_env` (documented exception), never returned by the API, never in the audit log. Accepting this needs a decision; an encrypted store with a key outside the database is the alternative |
| Tokens and scopes | Can a token do more than its scopes? Are tokens stored safely? | Scope table test (done), review of the middleware, revocation test (done) | Hashed at rest, constant-time bootstrap comparison, scopes enforced from method and path with unknown paths denied. **Open:** no token expiry; one process-wide bootstrap token |
| Management API | Injection, input limits, error leaks, path handling | Fuzz the JSON bodies; review SQL (all parameterised) and the git/Docker argument handling | Git URLs and refs are validated against option injection; `file://` only behind a flag. To review: request body size limit, rate limiting |
| Transport | Is every hop encrypted? | Read the connection code | Postgres: TLS with verification (done). API: no TLS of its own, must sit behind the edge or a private network |
| Supply chain | Known-vulnerable or unmaintained dependencies, licences | `cargo audit` and `cargo deny` in CI (`audit` job added with this file), `Cargo.lock` committed | `cargo deny` already runs; `cargo audit` is added |
| Logs and audit | Can a customer read another's logs; can logs hold secrets? | The API's `read` scope can read every workload's logs by design (the panel enforces ownership); builds mask secrets | A token has no per-workload restriction yet. The panel's API must be the only holder of tokens; per-workload scopes are a possible later change |

## How the review closes

1. Write the missing tests first (isolation, hostile builds) so each finding is reproducible.
2. Fix, rerun, record in this file: row, finding, fix commit, test name.
3. List what stays open as an explicit acceptance, with the founder's name and date, or the gate stays closed.
4. Rerun the review after any change to networking, the builder or the token model.
