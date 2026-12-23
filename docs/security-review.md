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
| Tenant isolation: network | Can container A open a connection to container B, to the host or to the engine's Postgres? | A test starts two workloads and tries it from inside; firewall and network rules reviewed | **Fixed in 3c, to be re-verified in the review.** Containers join the `engine` bridge with `enable_icc=false`, so one cannot open a connection to another (tested in CI: `containers_start_locked_down_and_cannot_reach_each_other`). One shared network, not one per workload: Docker's default address pools hold only a few hundred networks. **Listeners audited 2026-12-21** ([operations.md](operations.md) section 12): `engine-api` (`ENGINE_API_LISTEN`) and the admin UI refuse `0.0.0.0`, `::` and public addresses at start-up; the permission endpoint (`ENGINE_EDGE_ASK_LISTEN`) and the waker accept loopback only; the edge refuses a non-loopback `ENGINE_CADDY_ADMIN_URL`. Tests: `contract::bind::tests::*`, `unspecified_and_incomplete_listen_addresses_are_refused`. **Still open:** a container can reach the host through the bridge gateway, so the host firewall rule that drops bridge-to-host traffic is not checked by the engine, and Caddy's own admin binding and Postgres's listen address are the operator's configuration (documented, not enforced); a customer's own services (an app and its database) cannot talk to each other until networks per project exist |
| Tenant isolation: disk | Can a container read another's data, the host's files or the Docker socket? | Mounts of every created container inspected; test tries host paths | Engine mounts nothing and never mounts the Docker socket; there are no volumes yet. Re-check when volumes arrive |
| Tenant isolation: process and privilege | What can code in a container do to the host? | Created containers inspected for capabilities, user, PID limit, `no-new-privileges`, read-only root, seccomp profile | **Fixed in 3c.** Seven capabilities kept, `no-new-privileges`, default seccomp, not privileged, process and memory limits always set; optional read-only root and numeric `user` per workload. Tested by reading the process's own `/proc/self/status`. **Open:** containers still run as the image's user (often root, now with few capabilities); no user namespace remapping |
| Tenant isolation: resources | Can one app starve the others (memory, CPU, disk, processes, log volume)? | Limits inspected; stress test | **Fixed in 3c:** default memory limit (512 MiB), process limit, log caps, image and build-cache cleanup. **Admission added 2026-12-21** (see finding 5). **Shared limit per customer service** (`spec.cgroup_parent`): the engine checks the form of the name and that the slice has limits; that it is the slice of the right customer is up to the platform API, the only holder of a token that can set it. **Open:** CPU has no default per workload (a workload without a CPU limit counts as zero in admission), no disk quota (no volumes yet) |
| Build sandbox | Can a repository's build code reach the engine host, other builds or runtime containers? | Hostile sample repositories: a Dockerfile that scans the network, one that reads `/proc`, one that tries `--network=host` and `--privileged` | Builds run on the same Docker daemon as runtime containers and share its default bridge. Build tools no longer inherit the controller's environment (allow list, tested; fixed in 3c). Build steps cannot reach runtime containers' addresses (different bridge) but can reach the host through the gateway and the internet. **Open:** `docker build` runs on the same daemon as customers' containers, so a build that escapes its sandbox is a host compromise; a dedicated build host before untrusted customers (founder question) |
| Build secrets | Can a build variable leak through the log, the image, the process list or the cache? | Tests exist: log masking, `docker history`, no command-line values | Covered by tests in `crates/builder/tests`; short values (under four characters) are not masked, accepted and documented |
| Runtime secrets | Where do environment values live and who can read them? | Code and database read | **Encrypted when `ENGINE_SECRET_KEY_FILE` is set** (AES-256-GCM, `contract::secret`; the key is a file outside the database). Workload and variable name are authenticated, so a copied row does not open; a wrong or missing key is an error, never the stored text. The same key covers `releases.compose.file`, the files of stored Compose texts and the repository tokens. Never returned by the API, never in the audit log. **Without the key values are still clear text**: set it and run `engine-migrate encrypt-secrets` before the first customer database ([prod-install.md](prod-install.md) step 21). **Open:** root on the host, the `engine` user and the `docker` group can read the key or a container's environment; someone who can write to the database can put back an older value of the same variable or a clear one; no key rotation yet (the key id is stored for it); not reviewed by a human |
| Tokens and scopes | Can a token do more than its scopes? Are tokens stored safely? | Scope table test (done), review of the middleware, revocation test (done) | Hashed at rest, constant-time bootstrap comparison, scopes enforced from method and path with unknown paths denied. **Open:** no token expiry; one process-wide bootstrap token |
| Management API | Injection, input limits, error leaks, path handling | Fuzz the JSON bodies; review SQL (all parameterised) and the git/Docker argument handling | Git URLs and refs are validated against option injection; `file://` only behind a flag. To review: request body size limit, rate limiting |
| Transport | Is every hop encrypted? | Read the connection code | Postgres: TLS with verification (done). API: no TLS of its own, must sit behind the edge or a private network |
| Supply chain | Known-vulnerable or unmaintained dependencies, licences | `cargo audit` and `cargo deny` in CI (`audit` job added with this file), `Cargo.lock` committed | `cargo deny` already runs; `cargo audit` is added |
| Logs and audit | Can a customer read another's logs; can logs hold secrets? | The API's `read` scope can read every workload's logs by design (the panel enforces ownership); builds mask secrets | A token has no per-workload restriction yet. The panel's API must be the only holder of tokens; per-workload scopes are a possible later change |
| Certificate permission endpoint | Can a stranger make the edge request certificates for names that are not ours? Can the endpoint be abused? | Ask for registered, unregistered, wildcard-child and missing names (done, unit and CI tests) | Answers 200 only for a name with a valid route; unauthenticated by necessity (Caddy cannot send a token), reveals one bit, listens on loopback by default. **Closed 2026-12-21:** `engine-edge` refuses to start when `ENGINE_EDGE_ASK_LISTEN` is not a loopback address |
| Backups | Do backups leak the environment variables? Do they restore? | Backup mode, restore rehearsal (CI) | Dumps are owner-only. With `ENGINE_SECRET_KEY_FILE` they hold the values encrypted and cannot restore them without the key file, which is backed up apart from them; without it, and in every dump made before `encrypt-secrets`, the values are clear text. The off-site copy must be encrypted by the operator's tooling (documented, **not enforced** by the script) |
| Transparent client IP (`spec.client_ip_mode`, hop) | Can a visitor or a tenant make a container see an address of their choice, or aim the hop at another tenant's container, the host or the database? Does a missing host rule ever serve traffic in the weaker mode? | `hop.rs` and `caddy.rs` unit tests (token over the exact target set, constant-time verify, a changed port or replica set fails; only IPv4 addresses of the `engine` subnet other than the gateway are targets; the HAProxy file has fixed servers and never reads a target from a request; Caddy document has no `trusted_proxies` unless `ENGINE_TRUSTED_PROXIES` is set (header mode only: strict CIDR parsing, `/0` never, private ranges only, refused together with `ENGINE_HOP`; real-Caddy test `tests/trusted_proxies.rs`); no usable hop renders 503, never the header-mode upstream); `ops/transparent-ip/tests/e2e.sh` against real HAProxy, ip rule, mangle chain and a namespace (spoofed `X-Forwarded-For` and chains, missing, unknown and doubled tokens, 24 parallel visitors, rules removed) | Caddy is the first hop and, with no trusted proxies, replaces `X-Forwarded-For` with the peer address; the hop reads the last value. Caddy sets `X-DV-Hop-Sig` (replacing a client's), an HMAC-SHA256 of the route's sorted container addresses keyed by `ENGINE_HOP_KEY` (edge only, never logged, absent from Caddy's JSON and from HAProxy's files); HAProxy maps token to a backend with fixed servers, so even a leaked token reaches only that route's containers, and the hop listens on loopback only (tenant containers cannot reach the host's loopback). Routes come from `engine.routes` (written by the controller, not by a tenant). Host rules are verified by a root timer, the edge ignores a state file older than five minutes and waits until the hop reports the generation it just wrote. **Open:** the mode is only as trustworthy as "Caddy is the first hop" (do not enable it behind another proxy); `ENGINE_HOP_KEY` rotation means a restart of the edge; HAProxy runs as root inside its container with `NET_ADMIN` and `DAC_READ_SEARCH`; any local root or `NET_ADMIN` process can still forge sources; a tenant's own app can of course log whatever it likes; the tokens in `targets.map` are readable by root and the engine user only (mode 0640), not secrets against them; IPv6 and private-network visitors are served through the host's address; the systemd units and the path-triggered reload are not rehearsed here |
| Admin UI (planned, 3h) | Can anyone off the VPN reach it? Can a page in the operator's browser act on it? | Listener bound to the tailnet address only, no route in the public edge (test: the edge's route table and Caddy config never mention it); requests with a foreign `Host` or `Origin` refused; token in a header, no cookies | **Design only.** Risks to close when it exists: DNS rebinding and cross-site requests from a browser on the VPN, a token in the page, UI actions missing from the audit log |
| Shadow builds (3f engine side done, 3g planned) | What does a build of a customer's repository read and keep? Can it start anything? | Build only, never run; build-time variables only, no runtime environment; copies of build variables cleaned after the report; builds on the limited builder | **Engine side built (3f), unreviewed.** Private repositories: a per-release read token (https only, at most one hour) is kept in `engine.release_credentials`, encrypted like `workload_env` when a key is configured (it is the one place, never on a release row, never returned, deleted when the release ends or is skipped, expired rows never read); git receives it only through a credential helper that reads `$ENGINE_GIT_TOKEN` (no URL, no argument, no file), it is masked in git's output, and tests assert it is in no release field, log or error. Still open: the platform must mint tokens scoped read-only to one repository; Needs the build-time variables and git access of real projects on the server: scope per project, retention of the copies, and a switch that turns the hook off |
| Runtime token (`read`/`deploy`/`write`, private listener) | What can the token the DeployVera API uses to run customer apps do if it leaks? Can it touch platform workloads? | `runtime_scope.rs`: admin and bootstrap tokens get 403 on the private listener; a write token works on `dv-*` and gets 403 on `demo-*`, `shadow-*`, `cf-*` for every route that names a workload (existing or not) and for creating a non-`dv-` id; the list is filtered to `dv-*`; tokens, audit and the shadow report are 403; the loopback listener is unchanged | Blast radius: deploy, change, env and delete of `dv-*` workloads (all customer apps, not one tenant: the API is the tenant boundary) and creating new `dv-*` workloads (bounded by node admission). Platform workloads are unreachable from a container. **Open:** the marker is the name prefix, so `dv-*` is reserved for the API; the token has no per-customer scope, so a leak exposes every customer app's environment variables (`GET .../env` returns keys only, `PUT` replaces them); the loopback listener still accepts the same token for every workload, so keep it off the API container's reach (firewall) |
| Platform shadow token (`shadow` scope, private listener) | What can the token the platform API holds do if it leaks? Can a leaked admin token be used from a container? | `shadow_scope.rs`: valid shadow create and build; refused for replicas > 0, hosts, http or image source, a name without `shadow-`, env, logs, deploy, start, restart, rollback, tokens, audit, the workload list and every non-shadow workload; admin and read tokens get 403 on the private listener | Blast radius of the token: create, change and delete workloads named `shadow-*` that never run and have no route (so nothing it makes can serve traffic or use memory), queue shadow builds on them (bounded by `ENGINE_SHADOW_MAX_QUEUED`, lower priority than customer builds), read their releases and build logs, and read `GET /v1/shadow/report` (every shadow build engine-wide: workload ids, statuses, timings, error text cut to 300 characters; no variables). It can make the engine clone any https URL (any https URL `validate_git_url` accepts) and spend builder time. **Open:** no per-token rate limit or workload count cap; marker is the name prefix plus state, not a column, so `shadow-*` names are reserved; the private listener is protected by the host firewall as well as the scope check (section 12 of operations.md) |
| Admin UI operator console (hand-triggered writes on the tailnet listener) | Can a read session, a missing CSRF token, a typo or the page itself cause a change? Can an admin session touch `shadow-*`? Can an environment value come back out? | `crates/api/tests/ops.rs`: read session POSTs get 403 with audit rows; missing or wrong CSRF 403 with nothing changed; `shadow-*` refused for an admin session on every action; stop/rollback/delete/env-remove/host-change refused (400) without the typed id; an environment value is stored but absent from every response body and every audit path | Every action goes through `admin/ops.rs::check` (shadow, scope, typed id) and then the same internal function as the `/v1` endpoint; paths and audit rows name the variable, never its value; the form type has no `Debug`. **Open:** the log stream is authorised at connect time only; variable set/remove is read-modify-write (one operator); no per-session rate limit on actions |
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
| 1 | high | `edge/src/caddy.rs` (routes sorted by host string), `contract/src/model.rs` `valid_host`, `api/src/workloads.rs` `ensure_hosts_free` | A wildcard host (`*.example.com`, even `*.com`) is accepted for any workload; `*` sorts before letters, so the wildcard route is matched before exact routes and takes other workloads' traffic. Exact-string host ownership does not see the overlap. The certificate permission endpoint then also approves every name under the wildcard | Exact hosts before wildcards; refuse a wildcard that overlaps an existing host or whose parent is a public suffix or outside an operator allow-list | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: exact hosts render before wildcards (longest parent first), `*.com` and `*.localhost` are refused (API and edge), a wildcard conflicts (409) with another owner's exact name one label below it and the other way round, the certificate endpoint ignores an empty label. **Public suffix list:** `contract::model::is_public_suffix` uses the Mozilla Public Suffix List (ICANN and private sections) compiled into the binary by the `psl` crate (MIT/Apache-2.0, `default-features = false`, no runtime fetch, no heap for the list, case-insensitive); `valid_host` refuses a wildcard whose parent is a public suffix (`*.com`, `*.co.uk`, `*.github.io`, `*.vercel.app`) and an exact host that is one (`co.uk`), and the edge calls the same function. Names under a suffix (`example.co.uk`, `foo.github.io`) and TLDs the list does not know (`example.test`) stay valid (only explicitly listed suffixes count, the list's implicit `*` rule is ignored). The list is frozen at build time: refresh it with `cargo update -p psl` (the crate is republished on every upstream change). Release binaries of `engine-api` and `engine-edge` grow by about 1 MB each (local macOS build, unstripped; `engine-controller` unchanged). **Not done:** no operator allow-list. Tests: `hosts_under_a_public_suffix_are_fine_and_the_suffix_itself_is_not`, `public_suffixes_come_from_both_sections_of_the_list`, `exact_hosts_come_before_wildcards_whatever_the_input_order`, `accepts_wildcards_and_ipv6_upstreams`, `wildcard_hosts_need_a_parent_with_a_dot`, `allows_registered_names_and_one_label_below_a_wildcard`, `overlap_keys_pair_wildcards_with_the_names_they_cover`, `wildcard_hosts_cannot_take_over_names_of_other_workloads` |
| 2 | high | `api/src/workloads.rs` `check_source`, `controller/src/runtime.rs` `ensure_image` | An image source accepts `engine/<other-workload>:<n>`, the tag the builder gives another workload's build, and `ensure_image` runs any image already in the local Docker: one workload can run another's built image (its source and baked-in files) | Refuse `engine/` and `sha256:` references on image sources | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: create, PATCH and the deploy `image` override answer 400 for the `engine/` repository (also behind a registry prefix), `sha256:` ids and bare hex ids of 12 to 64 characters. Tests: `built_and_local_images_are_recognised`, `image_sources_must_come_from_a_registry`, `image_sources_and_limits_are_checked` |
| 3 | medium | `controller/src/runtime.rs` `ensure_image` | Rollback or restart to a release whose `engine/<id>:<n>` image was cleaned up pulls that name from Docker Hub | Never pull `engine/*`; fail the release | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: a missing `engine/` image or local id fails the release with "was cleaned up; rebuild the release" instead of pulling. Test: `built_images_are_never_pulled` (the decision is a pure function; the Docker call itself is not exercised) |
| 4 | medium | `builder/src/lib.rs` clone | `git clone` of a tenant-chosen http(s) URL runs on the host network (loopback, link-local, metadata); errors reach the release log | Resolve and refuse private ranges, or clone in a throwaway container | **fixed in "fix: yapı kaynağı koruması"**: `builder/src/guard.rs` resolves the host of an http(s) or ssh repository URL and refuses it when any address is loopback, private, link-local, shared (100.64/10, the tailnet among it), reserved or documentation; hosts written as `2130706433`, `0x7f.1`, `127.1`, with `%` or `\` are refused; git is told to connect only to the checked addresses (`http.curloptResolve`), redirects are off (`http.followRedirects=false`, so a repository must be given by its final URL) and only the https, http and ssh transports are allowed. Not covered: ssh cannot be pinned, so a DNS answer that changes between our check and ssh's own lookup is not stopped; the release log still carries git's error text. Tests: `guard::tests::*`, `cloning_from_a_private_address_is_refused_and_a_public_repository_still_clones` |
| 5 | medium | `contract/src/model.rs` `Spec::validate` | Memory and CPU limits accepted up to 1 TiB and 256 CPUs with no node cap or admission check | Node maximum, sum of limits per node | **partly fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: fixed upper bounds of 65536 MiB and 64 CPUs per workload (`MAX_MEMORY_MB`, `MAX_CPUS`). **fixed in "feat: düğüm başına kabul denetimi, sınırlar toplamı düğümü aşarsa 409 (güvenlik 5)"**: `api/src/admission.rs`: create, PATCH (spec or replicas), start, deploy, restart and rollback of a stopped workload answer 409 when the memory limits of the node's running workloads would exceed `ENGINE_NODE_MEMORY_MB` (default: host memory from `/proc/meminfo` minus `ENGINE_NODE_MEMORY_RESERVE_MB`, 1024; no check where it cannot be read) or the CPU limits exceed `ENGINE_NODE_CPUS` x `ENGINE_NODE_CPU_OVERCOMMIT` (default: the machine's CPUs x 4). A workload without a memory limit counts as `ENGINE_DEFAULT_MEMORY_MB`, without a CPU limit as 0; only `replicas > 0` counts; a change that shrinks or keeps a workload is never refused. Tests: `admission::tests::*`, `limits_beyond_the_node_are_refused_with_409_and_shrinking_is_not` (needs Postgres, runs in the gate), earlier `spec_limits_have_upper_bounds`, `image_sources_and_limits_are_checked`. **Not done / open:** the lock that makes check and write atomic is inside one API process (a second API process would need a database lock); the controller does not re-check at start, so a row written straight into the database bypasses it; memory of the daemons and the OS is only the reserve, not measured; the node is the host the API runs on (workloads with another `node_id` are summed against the same capacity numbers) |
| 6 | medium | controller build slot | No per-tenant build quota; the timeout is per step, not per build; no cap on clone or build output size | Per-tenant quota, wall-clock limit per build, size caps | **partly fixed in "fix: yapı kaynağı koruması"**: a whole build (Railpack prepare plus image build) has its own deadline, `ENGINE_BUILD_TOTAL_TIMEOUT_SECONDS` (default 1800; dropping the build kills the docker client and BuildKit stops its step, see the cancel test), and each program may print at most `ENGINE_BUILD_OUTPUT_MB` (default 64) before it is killed; a line is cut at 64 KiB while it is read. Tests: `a_program_that_prints_too_much_is_stopped_and_long_lines_are_cut`, `the_whole_build_has_its_own_deadline`. **Still open:** the engine has no tenant concept, so a per-tenant build quota belongs to the API that creates the releases (it can rate-limit `queued` releases per account); the engine only bounds one build. A clone has no size cap of its own (the step timeout and the disk guard bound it) |
| 7 | medium | `builder/src/lib.rs`, `model.rs` | Build variable names such as `LD_AUDIT`, `HTTPS_PROXY`, `SSL_CERT_FILE` reach the host-side `railpack prepare` process | Pass `prepare` only `RAILPACK_*` names or an allow-list | **fixed in "fix: yapı kaynağı koruması"**: a build variable whose name changes how a host process behaves (loader, TLS, proxy, Docker, git, ssh, Go runtime, PATH, HOME, shell start-up, see `guard::host_sensitive`) is still a secret of the plan but `railpack prepare` receives it with an empty value; the build step gets the real value through BuildKit. Tests: `the_host_side_prepare_never_sees_the_value_of_a_sensitive_name`, `a_build_variable_named_like_a_host_setting_still_reaches_the_build_step` |
| 8 | medium | `builder/src/lib.rs` `detect` | `is_file()` follows symlinks in a cloned tree; a symlinked `package.json` could expose host file content in a parse error | Refuse symlinks before `prepare` | **fixed in "fix: yapı kaynağı koruması"**: before `detect` and `railpack prepare`, `build` walks the cloned tree without following links and refuses a symbolic link whose target is absolute, climbs above the source, or has a `..` after a name (a name may itself be a link, which would make the path lie) (`.git` skipped, at most 200000 entries); the error names the link, never file content. Tests: `only_links_that_leave_the_tree_are_refused`, `a_symlink_out_of_the_source_stops_the_build_before_anything_reads_it` |
| 9 | medium | `controller/src/runtime.rs` loopback publish | Whether a container can reach other workloads' loopback-published ports through the bridge gateway depends on Docker's `route_localnet` handling; CI tests only container-to-container by IP | Docker 28.3.3 or later and a test from inside a container to the gateway and to `127.0.0.1` | **tested in "test: yayımlanan loopback portları köprü geçidinden erişilemez"**: `containers_start_locked_down_and_cannot_reach_each_other` now requests a neighbour's published port from inside a container through the engine network's gateway address and through the default bridge gateway, and expects failure (measured on Docker 29.7.2, arm64, Docker Desktop VM; **not measured on the server's Docker or on x86_64**). The minimum Docker version for the server is not asserted anywhere: run this test on the server's Docker before cutover |
| 10 | low | `api/src/releases.rs` | The `deploy` scope may override the image of an image source | Require `write` | **fixed in "fix: joker host, imaj kaynağı, sınır ve kapsam açıkları kapatıldı (güvenlik 1, 2, 3, 5, 10)"**: a deploy that names an image needs `write` as well as `deploy` (403 otherwise); a plain deploy stays on `deploy`. Test: `scoped_tokens_are_enforced_revocable_and_audited` |
| 11 | low | `builder/src/lib.rs` | A plain sha256 of the secrets is passed as a build argument and lands in image history (brute-forceable for weak secrets) | HMAC with an engine key | **fixed in "fix: yapı gizli değerleri özeti HMAC-SHA256 ile üretilsin (güvenlik 11)"**: the `secrets-hash` build argument is HMAC-SHA256 under an engine key: `ENGINE_BUILD_SECRET_KEY` (16+ characters) or, when unset, 32 random bytes generated once into `<ENGINE_WORK_DIR>/secrets-hmac.key` (mode 0600, created with `create_new`). Chosen over a database row (needs a schema change) for the fewest moving parts; the `hmac` crate was already in `Cargo.lock` through tokio-postgres. Cache behaviour is unchanged (same inputs give the same value, order is irrelevant, a changed value changes the hash); only the value differs, so the first build after the upgrade misses the cache once. Tests: `the_secrets_hash_follows_values_not_order`, `the_secrets_hash_is_keyed_and_is_not_a_plain_sha256`, `the_secret_key_is_generated_once_and_kept_private`. **Open:** the hash still appears in image history (now not checkable without the key); if the key file is lost or the key changes, builds with secrets miss the cache once; rotating the key is manual; the default work directory is under the system temp dir, so set `ENGINE_WORK_DIR` or `ENGINE_BUILD_SECRET_KEY` on the server |
| 12 | low | `builder/src/lib.rs` | `ssh://` sources run with the controller's `HOME` | https only | **fixed in "feat: gölge derleme için özel depo okuma ve atlanan derleme"**: `validate_git_url` refuses `ssh://` (the API answers 400 for a new workload), `git_fetch` allows only the `https` and `http` transports, so no ssh process runs for a clone. A workload already stored with an `ssh://` URL fails at its next build with the validation message; the `ssh` arms of `guard.rs` (host check) are now unreachable and stay as a second wall. Test: `git_urls_are_restricted_to_network_protocols`; the token path is https only (`a_git_token_is_refused_for_anything_but_https`). **Changed in contract 28:** ssh is allowed again, without the controller's `HOME`; see [Repository access](#repository-access-and-deploy-on-push) |
| 13 | low | builder, `api/src/logs.rs` | Unbounded output lines and channels; follow-mode SSE buffers without limit | Line cap, bounded channels | **fixed in "fix: canlı log akışı sınırlı kuyrukla yavaş istemciyi keser (güvenlik 13)"**: builder side was already bounded and was re-checked (a line is cut at 64 KiB, a program may print `ENGINE_BUILD_OUTPUT_MB`; test `a_program_that_prints_too_much_is_stopped_and_long_lines_are_cut`). `api/src/logs.rs` now uses a bounded queue of 256 chunks, each cut at 64 KiB (at most about 16 MiB per request); when following and the queue is full the stream is closed (the client reconnects), a plain read waits. Tests: `a_follower_that_does_not_read_is_cut_off_with_bounded_memory`, `a_plain_read_waits_for_the_reader_instead_of_dropping`, `a_huge_line_is_cut_on_a_character_boundary`. **Open:** no limit on concurrent follow connections per token; the cut-off is silent apart from the stream ending |
| 14 | low | `scripts/engine-up.sh` | Fixed admin token on loopback with local sources on, in CI and dev use | Random token | **fixed in this slice** |

Checked and found clean by the reviewer: API authentication and scope mapping (raw path, no method
override), every SQL statement parameterised, token hashing and constant-time comparison, variable
name validation, git option injection, container creation options (not privileged, all capabilities
dropped then seven kept, no mounts, limits, log caps), work directory paths, build environment
scrubbing, secrets off command lines, error bodies, Caddy JSON generation, the backup scripts.
Not checked: Docker, Postgres and Caddy runtime behaviour, dependency CVEs, the agent and scheduler
crates. The earlier line "request body size limit: to review" is covered: axum's default JSON limit
of 2 MB applies.

## Compose workloads

A repository's Compose file is the most powerful input the engine takes (Coolify applies no deny
list: `privileged`, the Docker socket or host mounts run as written). The engine never runs the
file it was given.

1. **Resolve in a sandbox.** `docker compose config --format json` runs in a throwaway
   `docker:29-cli` container: no network, all capabilities dropped, `no-new-privileges`, non-root,
   read-only root, memory and PID limits, and it sees only a copy of the checkout streamed in as a
   tar (without `.git`). `include`, `extends` and `env_file` can therefore read the repository and
   nothing else on the host (for example the controller's database password). Interpolation
   variables are the workload's runtime variables, passed through a private env file (mode 0600,
   deleted afterwards), never a command line. Symbolic links that leave the tree are refused first.
2. **Validate the resolved model against an allowlist** (`controller/src/compose_policy.rs`),
   because anchors, `extends` and `${VAR}` can turn a safe-looking field unsafe. Every problem is
   reported, naming the service and the key; unknown keys are refused.
3. **Run only the engine's file** (`engine.compose.json`, mode 0600, project `dv-<id>`).

*Accepted:* top level `name`, `services`, `networks` (the project's own plain bridge only),
`volumes` (named, prefixed by the project, no driver or driver options) and `x-*`; per service
`image` (a registry reference, never `engine/*` or a local id), `build` (`context` inside the
checkout, `dockerfile`, `args`, `target`, `network` none or default), `command`, `entrypoint`,
`working_dir`, `user`, `hostname`, `domainname`, `tty`, `stdin_open`, `read_only`, `stop_signal`,
`stop_grace_period`, `platform`, `environment`, `expose`, `healthcheck`, `depends_on`, `volumes`
(relative bind mounts inside the checkout, project named volumes, tmpfs up to 256 MiB), `tmpfs`,
`labels` (not `com.docker.compose.*` or `engine.*`), `networks` (aliases only), `network_mode`
(`none`, or `service:<sibling>`), `security_opt` (only `no-new-privileges`), `mem_limit`,
`mem_reservation`, `shm_size`, `cpu_shares`, `cpus`, `pids_limit`, `scale` (1) and
`deploy.resources.limits|reservations` (`cpus`, `memory`) with `replicas` 1.

*Refused unless empty or false:* `privileged`, `cap_add`, `devices`, `device_cgroup_rules`,
`gpus` and device reservations, `pid`/`uts`/`userns_mode`, `ipc`/`cgroup` other than private or
shareable, `network_mode` of the host or another container, `sysctls`, `cgroup_parent`, `runtime`,
`storage_opt`, `container_name`, `links`, `external_links`, `extends`, `env_file` (already inlined by
Compose), `provider`, `post_start`, `pre_stop`, `use_api_socket`, `secrets`, `configs`,
`volumes_from`, `extra_hosts`, `dns`, `ulimits`, `group_add`, `oom_kill_disable`, `oom_score_adj`,
`mac_address`; published ports (`published`, `host_ip`); the Docker socket or any bind mount
outside the checkout (and `.git`); `bind.propagation`, image and other mount types; external
networks, volumes, secrets and configs; volume drivers; remote or outside build contexts,
`additional_contexts`, build `secrets` and `ssh`; top-level `include`, `secrets`, `configs`,
`models`.

*Injected on every service (overriding the file):* `cap_drop: [ALL]` with `CHOWN`, `DAC_OVERRIDE`,
`FOWNER`, `SETGID`, `SETUID`, `NET_BIND_SERVICE` added back, `no-new-privileges`, `init`, a PID
limit, the workload's `cgroup_parent` when it has one, a memory limit (the workload's limit split between the services, else the engine default;
a service may ask for less, never more; no swap), CPU limit, `restart: unless-stopped`,
`json-file` logging 10 MB x 3, and the labels `engine.compose`, `engine.workload`,
`engine.release`. Compose containers carry no `engine.managed` label, so the single-container
logic never touches them.

*Stored texts and files (contract 25).* `spec.compose.text` takes the same three steps; the sandbox
sees only that one file. `build` and every bind mount are refused on top of the list above. Writing
the text or a file needs the `admin` scope, which runtime tokens never have. A file's content is
sealed in `service_files`, and the API, the UI and the release log show only its service, path and
size. While it builds the release, the controller writes the content to
`<work dir>/compose/<workload>/<release>/files/<n>` and adds the mount to the accepted file itself:
the host side is a path the controller made up, the operator chooses only the path in the container.
The directory is next to the checkout, not in it, so nothing in the text can name it. It has mode
0700; the files have mode 0444 because containers run as any user. It lives as long as the release's
checkout, so a restart, a recovery and a rollback find the files (Compose workloads are never put to
sleep), and it is deleted with the checkout. Copying into the container was not chosen: a recreated
container would lose the file, a `read_only` root refuses it, and the container could change it.

Open risks: the in-place deploy is not health-gated blue/green; the pinned file holds interpolated
values in `releases.compose` (encrypted like `workload_env`; its `hash` is a plain SHA-256 of that
file and stays readable) and, in clear text, in `engine.compose.json` in the work directory (the
operator's files are there in clear text too); a stored text is not a secret and every `read` token sees it; the sandbox image is pulled by
tag unless `ENGINE_COMPOSE_IMAGE` pins a digest; admission counts a Compose workload once, not per
service; bind-mounted data lives in per-release checkouts (use named volumes); the Docker socket
is still the controller's, so a Docker or Compose parsing bug is not covered by the allowlist.

## Volumes (single-container workloads)

Only Docker named volumes: no host paths, bind mounts, drivers or driver options, and no mount
over `/`, `/proc`, `/sys`, `/dev`, `/etc`, `/run` or `/var/run`. The name is derived from the
workload id (`engine_<workload>_<name>`), so a client cannot name another workload's volume, and
the controller also checks the `engine.workload` and `engine.uid` labels before mounting; `uid`
is new for every workload, so a reused id cannot reach a deleted workload's data. Every start and resume
refuses when another container that is not stopped mounts the volume. Container hardening is the
same as without volumes.

Open risks: no size limit (one workload can fill the disk of all); kept volumes of deleted
workloads are only removed by an operator.

## Managed databases ([databases.md](databases.md))

The password is a row of `workload_env` in clear text and an environment variable of the database
container, and of a linked application's inside the connection URL (readable by root on the host).
**This is accepted only until the first customer database:** engine dumps contain it, so it must be
encrypted with a key outside the database before then. It is in no process argument of the
database, release log or API or admin answer (`crates/api/tests/databases.rs`,
`crates/controller/tests/databases.rs`). No port is published. A database is reached over one
internal network per declared link; an application without a link does not reach it by name or
address (same test). The engine has no owner concept: the platform must check that both sides of a
link belong to one customer. Open: no size limit on the volume, and
a transparent application's route with a link is not tested with the host step in place (only that
its default route stays on `engine`).

**Backups** hold all of a customer's data unencrypted, in `0700` directories and `0600` files of the
controller's user. A path is built only from the recorded workload id (checked again), its uid and
the backup's number. The password is not an argument of any dump command. Error texts are the first
error line only, because the lines after it can quote rows. A restore writes only into a database
created by the same call. The files are not encrypted on this server and their number is limited only by
`keep` and the free-space floor. "Back up now" without a schedule removes nothing, so it can fill
the disk down to that floor.

**Copies in a bucket (contract 37, not reviewed).** A copy is encrypted before it leaves
([format](databases.md#the-encrypted-file)); the storage provider sees the workload's id, engine,
version, size, date and the sha256 of the content. Tests: `contract::sealed_file::tests::*` (cut,
reordered, extended, wrong key), `copies_of_backups`.

| Risk | What is done | Open |
|---|---|---|
| The secret of the bucket leaks | sealed in `backup_target.secret_key`, refused without a key, never sent back by a page or an error | it can delete: whoever has it, or root here, can delete the copies. Object lock or versioning on the bucket is the operator's |
| SSRF through the address | `https` only, resolved and checked at each connection, connected to the checked address, no redirects; `admin` only | `ENGINE_OFFSITE_ALLOW_PRIVATE=true` turns it off |
| The key is lost | a warning on the page | the copies are lost with it |
| A copy is swapped in the bucket | each file opens only with the key and is compared with the recorded sha256 before a restore | a manual `decrypt-backup` has only the manifest, which is not authenticated |
| Deleted customer data | the copy stays unless its box is ticked; the default keeps copies for ever | erasure requests must include the bucket |

## Traffic rules, domain checks and traffic figures (contract 30)

| Risk | What holds it | Test |
|---|---|---|
| Caddy expands `{env.*}` and `{file.*}` in bodies, headers, `Location` and matchers | braces refused in redirect and header fields; encoded in the maintenance message | `contract::edge` tests, `edge::rules` tests |
| Header injection or a response that sets cookies | names from a small alphabet with a deny list, values printable ASCII | `dangerous_headers_and_values_are_denied` |
| SSRF through a customer's DNS | the certificate check dials only `ENGINE_EDGE_PROBE`; DNS answers are compared only | `the_probe_goes_to_the_configured_address_only` |
| Visitor data in traffic figures | Caddy removes addresses, headers and the query before the line leaves it; paths are stored cut to 120 bytes | `upstream_errors_get_a_page_...`, `statuses_are_counted_...` |
| Forged figures | the UDP listener is loopback only; any local process can still send to it, and figures are all it can change | - |

Open: a path itself can hold a secret (a reset token as a path segment) and then appears in the
failing-path list for up to 8 days, visible to `read`. Caddy's error log, unchanged by this, still
records request details of failed requests.

## Database tools in the admin UI (contract 29, 2026-12-23, not reviewed)

- **Reveal** shows a stored database password to an `admin` session. A stolen admin session now
  reads database passwords; before, it could not.
- **VPN port:** published on one private address. An address inside a Docker network is refused.
  Other containers on the host can very likely still connect to a port bound to a private host
  address (not verified), so the database password protects it, plus the `DOCKER-USER` rule in
  [prod-install.md](prod-install.md#vpn-access-to-databases) (not run anywhere). Firewall the VPN
  interface to the operator's devices.
- **Kept passwords:** a failed rotation keeps the new password, encrypted, on its job until a later
  rotation succeeds.
- **Uploaded dumps** are loaded by the database's superuser inside its container: a crafted SQL dump
  can run whatever that user can there, `COPY ... TO PROGRAM` included. Upload only trusted files.
  The container has the usual hardening and no other customer's network.
- **Upload parsing:** the CSRF token is checked on the first part of the body before anything is
  stored; size and free disk are checked while streaming.
- **Not run:** the Docker-backed test of rotation, figures and in-place restore
  (`controller/tests/databases.rs`), and the VPN publication against Docker.

## Repository access and deploy on push

| Threat | Answer | Test |
|---|---|---|
| A stored key or token leaks through the database, an answer, a log or the image | Sealed and bound to the workload; refused while there is no encryption key. git gets a token through a credential helper that reads an environment variable of the git process, and a key as a file in a `0700` directory that exists only while git runs. Neither is in an argument, in `.git/config`, or in the build's environment. git's output is masked | `api/tests/git.rs`, `contract/tests/secrets.rs`, `builder` lib tests |
| A row copied to another workload | It does not open: the workload is part of the sealing | `access_belongs_to_one_workload_and_one_host_and_never_comes_back` |
| The source address is changed to a server of the attacker, to receive the token | A token is given only to the `host:port` it was stored for | the same test |
| git asks for the token for another address during a fetch (an LFS server named in the repository) | The credential helper is configured for the token's `https://host:port` only; LFS files are not downloaded | `a_git_token_is_given_to_the_host_of_the_repository_only`, `no_git_command_downloads_lfs_files` |
| A killed process leaves a deploy key in the temporary directory | `engine-api` and `engine-controller` remove such directories at start: own name, own user, process gone | `key_directories_of_dead_processes_are_removed_and_nothing_else` |
| A git server answers the branch list with endless names | git runs with 16 MiB of data per process, 512 KiB of output, 20 seconds, one question at a time | `a_question_cannot_use_up_the_memory_of_the_api` |
| An ssh address smuggles an option (`-oProxyCommand`) or a shell command | Strict characters for user, host, port and path; no part starts with `-`; ssh runs with the engine's own config file and none of the user's or the system's | `an_ssh_address_carries_no_option_and_the_short_form_is_accepted`, `builder` lib tests |
| ssh is used to reach inner services | The same address check as for https, and ssh connects to the address that was checked | `builder/src/guard.rs`, the same API test |
| Someone in the middle poses as the git server | The keys of github.com, gitlab.com and bitbucket.org are built in; for other hosts a person confirms the fingerprint, and a build refuses any other key | `builder/tests/ssh.rs` |
| A forged push | HMAC over the body, or GitLab's token, compared in constant time | `only_a_signed_new_push_to_the_branch_is_built` |
| Finding out which workloads exist | One answer for unknown, switched off, wrongly signed and a stored secret that does not open; the signature is computed in every case. The database query itself is not constant in time | the same test, `a_secret_that_does_not_open_answers_like_an_unknown_workload` |
| A captured push sent again | The delivery id and the body hash of a deployed push are refused for good. One that deployed nothing can be sent again and then deploys once. Only the branch's newest commit is ever built, so a repeat cannot bring an old one back. Once a delivery is older than the last 200, a repeat queues one build of the newest commit | the same test |
| Flooding | Limits on size, time, simultaneous requests, calls and accepted pushes; the listener has no other path. Bodies are kept in memory only for a workload that has deploy on push | `the_hook_listener_serves_nothing_else_and_limits_what_it_reads`, `a_body_takes_memory_only_when_it_can_be_of_use` |
| Someone uses the limits up so that real pushes are refused | Calls without a signature count nowhere; wrong ones count per address (IPv6: per `/64`); an address that signed rightly in the last day (a forge) has its own places and 6 MiB of memory, and its wrong signatures count per workload, so another customer of the same forge cannot use them up. Needs `ENGINE_TRUSTED_PROXIES` behind another proxy (prod-install.md, step 23) | `a_flood_does_not_shut_a_forge_out`, `wrong_calls_through_a_forge_stop_their_own_workload_only`, `bodies_of_unknown_addresses_leave_a_forge_its_memory`, `unfinished_calls_of_one_address_do_not_hold_up_another` |
| A signed payload that grows in memory (hundreds of thousands of empty commits) | Reading stops storing at 2048 commits and 2000 files; the file list then counts as incomplete | `a_payload_cannot_grow_in_memory` |

Accepted: root on the host can read the key while git runs. GitLab's header carries the secret itself, so
anything that ends TLS in front of the engine sees it. Whoever may push to the branch may deploy it:
that is the purpose. A deploy key made for one workload can be added to several GitLab projects by its
owner; the engine cannot see that. More than 100 addresses sending wrong signatures at full speed can
still keep out a forge's address that has not signed rightly in the last day; the forge's "Redeliver"
or a deploy by hand makes up for it. The same goes for whoever knows a workload's hook address and sends
wrong signatures to it through the same address of the same forge (30 a minute), or sends them for 300
different workloads a minute through it.

### Previews of pull requests (contract 36, not reviewed)

The code of a pull request is not trusted. Whoever can push a branch to the repository can have it built and
run on the server without a review, once the operator turned previews on.

| Threat | Answer | Test |
|---|---|---|
| A stranger opens a pull request from a fork | Built only when the head and the base repository have the same id in the signed event and the head is a branch of it. The id alone is not enough: Gitea's and Forgejo's AGit flow (`git push origin HEAD:refs/for/main`) needs read access only and names the base repository as the head's, with the ref `refs/pull/<n>/head` (Forgejo also `flow: 1`). A missing repository, a missing ref, a ref below `refs/pull/` and any other `flow` count as a fork; `closed` is always heard. A pull request whose branch is already gone counts as a fork too | `forks_wrong_signatures_and_events_without_the_switch_make_nothing`, `code_that_is_on_no_branch_of_the_repository_counts_as_a_fork` |
| A ref or title that smuggles something | Only a 40-digit hex commit id is taken, no branch name; the title is stored as text and escaped | `only_a_whole_commit_id_is_taken`, `the_title_of_a_pull_request_is_text` |
| The preview reads the application's secrets | It is a new workload built from a list of allowed settings, without variables, databases, volumes, tasks, commands or headers. Preview variables are sealed for `preview:<workload>` and entered one by one; there is no copy button | `a_preview_takes_over_how_to_build_and_nothing_private`, `a_pull_request_gets_a_copy_that_knows_nothing_of_the_application` |
| A closed one comes back, or never goes | Events older than the known state are dropped, only `reopened` revives; expiry after 7 days; a trigger deletes the workload with its row | `repeated_and_late_events_do_not_bring_a_preview_back`, `a_preview_ends_after_a_week_without_a_push_and_with_its_application` |
| Previews crowd out applications | 3 per workload, 10 in all, 512 MB and 0.5 CPU each, node admission; their builds give way to deploys | `a_preview_too_many_is_refused_with_a_reason_and_comes_with_the_next_push` |
| Somebody makes or changes a workload with such a name | The prefix is refused on create, and any changing call on it is 403, also with an escaped name | `nobody_makes_or_changes_a_preview_by_its_name` |

What a malicious branch of the same repository reaches: the preview variables (build scope during the build,
runtime scope while it runs), the internet, 512 MB and 0.5 CPU, the build limits, and the build cache of
the other previews. Previews are built on builders of their own (`engine-build-preview-...`), so a
`RUN --mount=type=cache` in one cannot change what a deploy reads later; all previews with the same limits
share one builder, those of other applications included, so one preview can poison the cache of another. It can name private images of a registry whose login is marked for customers, and
gets their content, not the login. The repository credential is used for the clone and is not in the build. It
does not reach the application's variables, databases or volumes. A preview has the same network access as any
other single-container workload.

## Parts, volumes and registry logins (contract 32)

The API still has no Docker socket. It asks the controller through rows of `engine.node_requests`, a
fixed list of questions. The controller checks each one again.

| Risk | What holds it | Test |
|---|---|---|
| A request reaches a container of another workload, of the engine or of the host | the controller looks only among containers labelled `engine.compose=true` with this workload's id | `only_the_workloads_own_parts_are_touched_...` |
| An action during a deploy fights the deploy | refused while a release is `deploying`; the whole workload's stop still wins | same test |
| Path tricks in the volume browser | `..`, absolute paths and control characters refused twice; the path reaches the shell as octal digits; the real path must equal the wanted one, so no link is followed | `a_path_cannot_leave_the_volume`, `a_path_reaches_the_shell_as_digits_only`, `a_real_volume_is_listed_...` (Docker) |
| A link swapped in during the read | the reader is a throwaway container: no network, read-only root, this one volume read-only, `DAC_READ_SEARCH` only. The link leads into that container | - |
| Stored HTML runs in the admin UI | downloads are `application/octet-stream`, `attachment`, `nosniff`; names are escaped | `parts_disks_files_commands_and_registries` |
| Reading customers' data unseen | contents need `admin`; each downloaded or opened file is an audit row with its path | same test |
| Registry password leaks | encrypted at rest or refused; pulls get it through the Docker API, builds and the login test in `DOCKER_AUTH_CONFIG`, so not in an argument or a file of ours; never returned | `contract` secrets tests, same test |
| A customer's Dockerfile pulls the operator's private images | a login serves `dv-*`, `cf-*` and `shadow-*` only with `for_customers`; without it, and after it is deleted, the registry is asked anonymously even for a local image, except the one that is live | `contract::registries` tests, `a_customer_gets_an_image_of_a_former_login_only_when_it_is_the_live_one` |

Accepted: a login may name `localhost` or a private host, so its test can probe the internal network.
Only `admin` can store or test one.

Open: directory listings are not audited, only file contents. Layers of a private base image stay in
the shared build cache. A downloaded file passes through the database, in an unlogged table, in clear
text, until the API has read it. Audit rows are written after the read; a failed write is logged and
does not stop it.

**Console, not built.** A saved command covers routine work without a shell. An interactive terminal
into a container needs all of this before it ships: off unless `ENGINE_CONSOLE=true`; `admin` only;
the same container lookup as above, never `engine-*` or a host container; a ticket for one connection,
made by a CSRF-checked POST and gone after seconds; an `Origin` check at the WebSocket; the
container's own user, no added capability; an idle limit, a session limit and a cap on open sessions; the
process killed when the browser leaves; start and end audited, not what is typed. The API has no
Docker socket, so the bytes must go through the controller. `node_requests` is made for one question
and one answer, not for a stream.

## Kolay kullanım in the admin UI (contract 33, not reviewed)

- **Values readable again.** An `admin` session can now open a workload's own variable values
  (CSRF, audited, `no-store`). Before, a stolen admin session could only replace them. Locked names
  are never rendered. A lock is a UI rule: whoever may deploy can still print the value from the
  application, and the engine can read it.
- **Preview** compares values only for `admin`; for others a written name always counts as changed,
  so it cannot be used to test guesses.
- **Tokens from a session.** An `admin` session can create a token, which outlives the session.
  Both acts are audit rows.
- **E-mail.** The SMTP server and password come from the environment, not from a page. The
  recipient is one checked address, so no header or command can be injected.
- **Report** is made to be pasted elsewhere: values the workload is given are blanked and the log
  masker runs, but a secret printed by an application that is not one of its variables and matches
  no pattern stays. Values shorter than 4 characters are not blanked.
- **Palette index** lists names, hosts and customer e-mails to any signed-in session, as `/search`
  does.
- **Script.** `kolay.js` is same-origin under the unchanged CSP; it inserts server text with
  `textContent` or by importing nodes of a parsed same-origin answer.

## Trash in the admin UI (contract 34, not reviewed)

- **Secrets live 7 days longer.** Variables, files, git access and the hook secret of a workload
  deleted in the admin UI stay in `engine.trash.snapshot`, exactly as they were stored: sealed with
  a key, in clear without one. "Kalıcı sil" removes them at once. The page never reads or shows them.
- **Nothing is taken from others.** A restore checks every domain, linked database (by `uid`, not by
  name) and VPN port again under the same lock as a create. Volumes are matched by `uid`; for Compose,
  whose volumes have none, a name used again blocks the restore.
- **Scope.** Restore and purge need `write`, like the delete; a stored Compose text needs `admin`.
  Both are audited under the workload's name. `DELETE /v1/workloads/{id}` writes nothing here.

## How the review closes

1. Write the missing tests first (isolation, hostile builds) so each finding is reproducible.
2. Fix, rerun, record in this file: row, finding, fix commit, test name.
3. List what stays open as an explicit acceptance, with the founder's name and date, or the gate stays closed.
4. Rerun the review after any change to networking, the builder or the token model.
