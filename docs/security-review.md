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
| Tenant isolation: network | Can container A open a connection to container B, to the host or to the engine's Postgres? | A test starts two workloads and tries it from inside; firewall and network rules reviewed | **Fixed in 3c, to be re-verified in the review.** Containers join the `engine` bridge with `enable_icc=false`, so one cannot open a connection to another (tested in CI: `containers_start_locked_down_and_cannot_reach_each_other`). One shared network, not one per workload: Docker's default address pools hold only a few hundred networks. **Still open:** a container can reach the host through the bridge gateway, so every engine service on the host (API, Postgres, Caddy admin) must listen on loopback or a private interface behind a host firewall rule; a customer's own services (an app and its database) cannot talk to each other until networks per project exist |
| Tenant isolation: disk | Can a container read another's data, the host's files or the Docker socket? | Mounts of every created container inspected; test tries host paths | Engine mounts nothing and never mounts the Docker socket; there are no volumes yet. Re-check when volumes arrive |
| Tenant isolation: process and privilege | What can code in a container do to the host? | Created containers inspected for capabilities, user, PID limit, `no-new-privileges`, read-only root, seccomp profile | **Fixed in 3c.** Seven capabilities kept, `no-new-privileges`, default seccomp, not privileged, process and memory limits always set; optional read-only root and numeric `user` per workload. Tested by reading the process's own `/proc/self/status`. **Open:** containers still run as the image's user (often root, now with few capabilities); no user namespace remapping |
| Tenant isolation: resources | Can one app starve the others (memory, CPU, disk, processes, log volume)? | Limits inspected; stress test | **Fixed in 3c:** default memory limit (512 MiB), process limit, log caps, image and build-cache cleanup. **Open:** CPU has no default, no disk quota (no volumes yet) |
| Build sandbox | Can a repository's build code reach the engine host, other builds or runtime containers? | Hostile sample repositories: a Dockerfile that scans the network, one that reads `/proc`, one that tries `--network=host` and `--privileged` | Builds run on the same Docker daemon as runtime containers and share its default bridge. Build tools no longer inherit the controller's environment (allow list, tested; fixed in 3c). Build steps cannot reach runtime containers' addresses (different bridge) but can reach the host through the gateway and the internet. **Open:** `docker build` runs on the same daemon as customers' containers, so a build that escapes its sandbox is a host compromise; a dedicated build host before untrusted customers (founder question) |
| Build secrets | Can a build variable leak through the log, the image, the process list or the cache? | Tests exist: log masking, `docker history`, no command-line values | Covered by tests in `crates/builder/tests`; short values (under four characters) are not masked, accepted and documented |
| Runtime secrets | Where do environment values live and who can read them? | Code and database read | Clear text in `workload_env` (documented exception), never returned by the API, never in the audit log. Accepting this needs a decision; an encrypted store with a key outside the database is the alternative |
| Tokens and scopes | Can a token do more than its scopes? Are tokens stored safely? | Scope table test (done), review of the middleware, revocation test (done) | Hashed at rest, constant-time bootstrap comparison, scopes enforced from method and path with unknown paths denied. **Open:** no token expiry; one process-wide bootstrap token |
| Management API | Injection, input limits, error leaks, path handling | Fuzz the JSON bodies; review SQL (all parameterised) and the git/Docker argument handling | Git URLs and refs are validated against option injection; `file://` only behind a flag. To review: request body size limit, rate limiting |
| Transport | Is every hop encrypted? | Read the connection code | Postgres: TLS with verification (done). API: no TLS of its own, must sit behind the edge or a private network |
| Supply chain | Known-vulnerable or unmaintained dependencies, licences | `cargo audit` and `cargo deny` in CI (`audit` job added with this file), `Cargo.lock` committed | `cargo deny` already runs; `cargo audit` is added |
| Logs and audit | Can a customer read another's logs; can logs hold secrets? | The API's `read` scope can read every workload's logs by design (the panel enforces ownership); builds mask secrets | A token has no per-workload restriction yet. The panel's API must be the only holder of tokens; per-workload scopes are a possible later change |
| Certificate permission endpoint | Can a stranger make the edge request certificates for names that are not ours? Can the endpoint be abused? | Ask for registered, unregistered, wildcard-child and missing names (done, unit and CI tests) | Answers 200 only for a name with a valid route; unauthenticated by necessity (Caddy cannot send a token), reveals one bit, listens on loopback by default. **Open:** a deployer who binds `ENGINE_EDGE_ASK_LISTEN` to a public address exposes which names are hosted |
| Backups | Do backups leak the environment variables? Do they restore? | Backup mode, restore rehearsal (CI) | Dumps are owner-only, contain `workload_env` in clear text; the off-site copy must be encrypted by the operator's tooling (documented, **not enforced** by the script) |

## How the review closes

1. Write the missing tests first (isolation, hostile builds) so each finding is reproducible.
2. Fix, rerun, record in this file: row, finding, fix commit, test name.
3. List what stays open as an explicit acceptance, with the founder's name and date, or the gate stays closed.
4. Rerun the review after any change to networking, the builder or the token model.
