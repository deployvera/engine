# Security review before the gate opens

Status, 2026-12-20: **the review is not closed.** A first pass (a read-only static review by an
agent, findings below, not yet read by a human) is done; the independent human review is still
needed. This file is the plan and the list of gaps known from reading the code. The gate in [migration.md](migration.md) stays closed until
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
| Admin UI (planned, 3h) | Can anyone off the VPN reach it? Can a page in the operator's browser act on it? | Listener bound to the tailnet address only, no route in the public edge (test: the edge's route table and Caddy config never mention it); requests with a foreign `Host` or `Origin` refused; token in a header, no cookies | **Design only.** Risks to close when it exists: DNS rebinding and cross-site requests from a browser on the VPN, a token in the page, UI actions missing from the audit log |
| Shadow builds (planned, 3g) | What does a build of a customer's repository read and keep? Can it start anything? | Build only, never run; build-time variables only, no runtime environment; copies of build variables cleaned after the report; builds on the limited builder | **Design only.** Needs the build-time variables and git access of real projects on the server: scope per project, retention of the copies, and a switch that turns the hook off |
| Scale to zero (planned, 3i) | Can a stranger wake or hold apps, or exhaust memory with held requests? | Wake and splash tests: held-body cap, concurrent wake limit, wake-rate cap, unknown host never wakes | **Design only** ([migration.md](migration.md)); the wake listener is one more unauthenticated surface of the edge |
| Coolify import (planned, 3j) | Do the key and the data stay on the server and out of logs? | Import runs on the server against a restored copy in a throwaway local Postgres; the key is read in place; dry run by default; counts and hashes only in output | **Design only.** Nothing secret in a repository, CI, the operator's laptop or a log |

## First pass, 2026-12-20 (static read, nothing was run)

Done by the `security-reviewer` agent over the API, controller, builder, edge and scripts. Items 1 to
3 were re-read in the code by the author and confirmed; the rest are the reviewer's claims and stay
**unverified** until reproduced by a test. The API is meant to have one client (the panel), so the
tenant-reachable findings below depend on what the panel passes through; they are still defects
of the engine, which must not rely on that.

| # | Severity | Where | Finding | Fix | State |
|---|---|---|---|---|---|
| 1 | high | `edge/src/caddy.rs` (routes sorted by host string), `contract/src/model.rs` `valid_host`, `api/src/workloads.rs` `ensure_hosts_free` | A wildcard host (`*.example.com`, even `*.com`) is accepted for any workload; `*` sorts before letters, so the wildcard route is matched before exact routes and takes other workloads' traffic. Exact-string host ownership does not see the overlap. The certificate permission endpoint then also approves every name under the wildcard | Exact hosts before wildcards; refuse a wildcard that overlaps an existing host or whose parent is a public suffix or outside an operator allow-list | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: exact hosts render before wildcards (longest parent first), `*.com` and `*.localhost` are refused (API and edge), a wildcard conflicts (409) with another owner's exact name one label below it and the other way round, the certificate endpoint ignores an empty label. **Not done:** multi-label public suffixes such as `*.co.uk` are not recognised (no suffix list bundled) and there is no operator allow-list. Tests: `exact_hosts_come_before_wildcards_whatever_the_input_order`, `accepts_wildcards_and_ipv6_upstreams`, `wildcard_hosts_need_a_parent_with_a_dot`, `allows_registered_names_and_one_label_below_a_wildcard`, `overlap_keys_pair_wildcards_with_the_names_they_cover`, `wildcard_hosts_cannot_take_over_names_of_other_workloads` |
| 2 | high | `api/src/workloads.rs` `check_source`, `controller/src/runtime.rs` `ensure_image` | An image source accepts `engine/<other-workload>:<n>`, the tag the builder gives another workload's build, and `ensure_image` runs any image already in the local Docker: one workload can run another's built image (its source and baked-in files) | Refuse `engine/` and `sha256:` references on image sources | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: create, PATCH and the deploy `image` override answer 400 for the `engine/` repository (also behind a registry prefix), `sha256:` ids and bare hex ids of 12 to 64 characters. Tests: `built_and_local_images_are_recognised`, `image_sources_must_come_from_a_registry`, `image_sources_and_limits_are_checked` |
| 3 | medium | `controller/src/runtime.rs` `ensure_image` | Rollback or restart to a release whose `engine/<id>:<n>` image was cleaned up pulls that name from Docker Hub | Never pull `engine/*`; fail the release | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: a missing `engine/` image or local id fails the release with "was cleaned up; rebuild the release" instead of pulling. Test: `built_images_are_never_pulled` (the decision is a pure function; the Docker call itself is not exercised) |
| 4 | medium | `builder/src/lib.rs` clone | `git clone` of a tenant-chosen http(s) URL runs on the host network (loopback, link-local, metadata); errors reach the release log | Resolve and refuse private ranges, or clone in a throwaway container | open, unverified |
| 5 | medium | `contract/src/model.rs` `Spec::validate` | Memory and CPU limits accepted up to 1 TiB and 256 CPUs with no node cap or admission check | Node maximum, sum of limits per node | **partly fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: fixed upper bounds of 65536 MiB and 64 CPUs per workload (`MAX_MEMORY_MB`, `MAX_CPUS`). **Open:** no per-node maximum and no sum of limits per node (admission check). Tests: `spec_limits_have_upper_bounds`, `image_sources_and_limits_are_checked` |
| 6 | medium | controller build slot | No per-tenant build quota; the timeout is per step, not per build; no cap on clone or build output size | Per-tenant quota, wall-clock limit per build, size caps | open, unverified |
| 7 | medium | `builder/src/lib.rs`, `model.rs` | Build variable names such as `LD_AUDIT`, `HTTPS_PROXY`, `SSL_CERT_FILE` reach the host-side `railpack prepare` process | Pass `prepare` only `RAILPACK_*` names or an allow-list | open, unverified |
| 8 | medium | `builder/src/lib.rs` `detect` | `is_file()` follows symlinks in a cloned tree; a symlinked `package.json` could expose host file content in a parse error | Refuse symlinks before `prepare` | open, unverified |
| 9 | medium | `controller/src/runtime.rs` loopback publish | Whether a container can reach other workloads' loopback-published ports through the bridge gateway depends on Docker's `route_localnet` handling; CI tests only container-to-container by IP | Docker 28.3.3 or later and a test from inside a container to the gateway and to `127.0.0.1` | open, unverified |
| 10 | low | `api/src/releases.rs` | The `deploy` scope may override the image of an image source | Require `write` | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: a deploy that names an image needs `write` as well as `deploy` (403 otherwise); a plain deploy stays on `deploy`. Test: `scoped_tokens_are_enforced_revocable_and_audited` |
| 11 | low | `builder/src/lib.rs` | A plain sha256 of the secrets is passed as a build argument and lands in image history (brute-forceable for weak secrets) | HMAC with an engine key | open |
| 12 | low | `builder/src/lib.rs` | `ssh://` sources run with the controller's `HOME` | https only | open, unverified |
| 13 | low | builder, `api/src/logs.rs` | Unbounded output lines and channels; follow-mode SSE buffers without limit | Line cap, bounded channels | open |
| 14 | low | `scripts/engine-up.sh` | Fixed admin token on loopback with local sources on, in CI and dev use | Random token | **fixed in this slice** |

Checked and found clean by the reviewer: API authentication and scope mapping (raw path, no method
override), every SQL statement parameterised, token hashing and constant-time comparison, variable
name validation, git option injection, container creation options (not privileged, all capabilities
dropped then seven kept, no mounts, limits, log caps), work directory paths, build environment
scrubbing, secrets off command lines, error bodies, Caddy JSON generation, the backup scripts.
Not checked: Docker, Postgres and Caddy runtime behaviour, dependency CVEs, the agent and scheduler
crates. The earlier line "request body size limit: to review" is covered: axum's default JSON limit
of 2 MB applies.

## How the review closes

1. Write the missing tests first (isolation, hostile builds) so each finding is reproducible.
2. Fix, rerun, record in this file: row, finding, fix commit, test name.
3. List what stays open as an explicit acceptance, with the founder's name and date, or the gate stays closed.
4. Rerun the review after any change to networking, the builder or the token model.
