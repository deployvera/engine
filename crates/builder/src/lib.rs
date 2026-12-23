// SPDX-License-Identifier: FSL-1.1-ALv2
//! Builder: fetches a workload's source and turns it into an image on the local Docker.
//!
//! Two strategies: a Dockerfile in the repository is built with `docker build`; without one,
//! Railpack plans the build (`railpack prepare`) and BuildKit runs the plan through the Railpack
//! frontend image. Both external programs are driven as processes; their output streams into the
//! caller's log channel line by line.
//!
//! Source code is built by Docker, not by this process, but a repository can still run any
//! command in its build. Run builds on a machine that is allowed to do that.

mod dockerfile;
mod guard;
mod prune;
mod remote;
mod ssh;
mod static_site;

pub use prune::{BUILDER_PREFIX, PREVIEW_BUILDER_PREFIX, prune_cache};
pub use remote::{Branches, RemoteError, host_key, ls_remote, repository_host};
pub use ssh::{normalize_git_url, sweep_leftovers};

pub mod compose;
pub mod s3;

use contract::git::Credential;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

/// Receives the output of the programs the builder runs, one line at a time.
pub type Log = UnboundedSender<String>;

/// Railpack's BuildKit frontend. Pin it to the version of the `railpack` binary.
pub const DEFAULT_RAILPACK_FRONTEND: &str = "ghcr.io/railwayapp/railpack-frontend:v0.46.1";

/// The Docker CLI image with the Compose plugin, used only to read Compose files.
pub const DEFAULT_COMPOSE_IMAGE: &str = "docker:29-cli";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Dockerfile,
    Railpack,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Strategy::Dockerfile => "dockerfile",
            Strategy::Railpack => "railpack",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "dockerfile" => Some(Strategy::Dockerfile),
            "railpack" => Some(Strategy::Railpack),
            _ => None,
        }
    }
}

/// Programs and limits of a build host.
#[derive(Debug, Clone)]
pub struct Tools {
    pub railpack_bin: String,
    pub railpack_frontend: String,
    pub timeout: Duration,
    /// Limit for a whole [`build`] (Railpack prepare plus the image build); `timeout` limits each
    /// program on its own.
    pub build_timeout: Duration,
    /// Most output one program may print (stdout and stderr together). A build that prints more is
    /// killed: the output goes into the release log in the database.
    pub output_limit: u64,
    /// Name of the `docker buildx` builder to build on. Unset uses Docker's own BuildKit. A
    /// builder of the `docker-container` driver runs BuildKit in its own container, which can be
    /// given CPU and memory limits and a low CPU weight, so builds cannot starve running apps
    /// ([docs/operations.md](../../docs/operations.md)). The seam to a separate build host.
    pub builder: Option<String>,
    /// Memory (MiB) and CPUs of a build when the workload sets none (`ENGINE_BUILD_MEMORY_MB`,
    /// `ENGINE_BUILD_CPUS`). Both unset: builds run on `builder` as it is.
    pub default_memory_mb: Option<u64>,
    pub default_cpus: Option<f64>,
    /// Image whose `docker compose` reads a repository's Compose file in a sandbox (needs no
    /// network after it is pulled). Pin it by digest in production.
    pub compose_image: String,
    /// Accept `file://` repositories; for tests and local trials only.
    pub allow_local_sources: bool,
    /// Key of the HMAC that turns the build secrets into the `secrets-hash` build argument. The
    /// argument lands in image history, so a plain hash of a weak secret could be brute-forced.
    pub secrets_key: Vec<u8>,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            railpack_bin: "railpack".into(),
            railpack_frontend: DEFAULT_RAILPACK_FRONTEND.into(),
            timeout: Duration::from_secs(20 * 60),
            build_timeout: Duration::from_secs(30 * 60),
            output_limit: 64 * 1024 * 1024,
            builder: None,
            default_memory_mb: None,
            default_cpus: None,
            compose_image: DEFAULT_COMPOSE_IMAGE.into(),
            allow_local_sources: false,
            secrets_key: Vec::new(),
        }
    }
}

/// A Dockerfile (or Containerfile) in the source selects the Dockerfile strategy.
pub fn detect(dir: &Path) -> Strategy {
    let has = |name: &str| dir.join(name).is_file();
    if has("Dockerfile") || has("Containerfile") {
        Strategy::Dockerfile
    } else {
        Strategy::Railpack
    }
}

/// Only network protocols (and `file://` when allowed); a leading `-` would be read as an option.
pub fn validate_git_url(url: &str, allow_local: bool) -> Result<(), String> {
    if url.is_empty()
        || url.len() > 2048
        || url.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return Err("repository URL is empty, too long or contains whitespace".into());
    }
    if url.starts_with("ssh://") {
        // Only with a deploy key of the workload, never the controller's own keys (`ssh.rs`).
        ssh::check_url(url)?;
        return guard::host_and_port(url)
            .map(|_| ())
            .ok_or_else(|| "the repository host is not written in a form we can check".into());
    }
    let allowed = url.starts_with("https://")
        || url.starts_with("http://")
        || (allow_local && url.starts_with("file://"));
    if allowed {
        Ok(())
    } else {
        Err("repository URL must start with https://, http:// or ssh://".into())
    }
}

/// Branch, tag or commit: no leading `-`, no `..`, a conservative character set.
pub fn validate_ref(git_ref: &str) -> Result<(), String> {
    let plain = git_ref.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
    if git_ref.is_empty()
        || git_ref.len() > 200
        || !plain
        || git_ref.starts_with('-')
        || git_ref.contains("..")
    {
        return Err("git ref contains characters that are not allowed".into());
    }
    Ok(())
}

/// A path inside the repository (or inside the base directory) as a client writes it, Coolify
/// style: `/` or empty is the root, a leading `/` means "from the root" and never the host's root.
/// Returns the path without leading or trailing slash, `None` for the root. Refused: `..` and `.`
/// segments, empty segments (`a//b`), backslashes, anything but letters, digits and `._@+-/`, and
/// more than 255 bytes. Symbolic links are judged later, on the checked-out tree.
pub fn clean_relative_path(path: &str) -> Result<Option<String>, String> {
    let refuse =
        || Err("path must be relative to the repository, without .. or special characters".into());
    if path.len() > 255 || !path.chars().all(|c| c.is_ascii_alphanumeric() || "._@+-/".contains(c))
    {
        return refuse();
    }
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.split('/').any(|part| matches!(part, "" | "." | ".." | ".git")) {
        return refuse();
    }
    Ok(Some(trimmed.to_owned()))
}

fn looks_like_commit(git_ref: &str) -> bool {
    (7..=40).contains(&git_ref.len()) && git_ref.chars().all(|c| c.is_ascii_hexdigit())
}

/// Replaces every secret value (and each line of a multi-line one) in a log line.
fn mask(mut line: String, masks: &[String]) -> String {
    for secret in masks {
        if line.contains(secret.as_str()) {
            line = line.replace(secret.as_str(), "***");
        }
    }
    line
}

/// Forwards the lines of one stream. Every byte is counted in `printed`; when the shared total
/// passes `limit` it stops and returns `true`. A line is cut at [`MAX_LINE`] bytes and the rest of
/// it is dropped as it is read, so memory stays bounded whatever the program prints.
async fn pump(
    reader: impl AsyncRead + Unpin,
    log: Log,
    masks: Vec<String>,
    printed: &AtomicU64,
    limit: u64,
) -> bool {
    let mut reader = BufReader::new(reader);
    let mut line: Vec<u8> = Vec::new();
    loop {
        let Ok(chunk) = reader.fill_buf().await else { return false };
        if chunk.is_empty() {
            break;
        }
        let end = chunk.iter().position(|byte| *byte == b'\n');
        let used = end.map_or(chunk.len(), |at| at + 1);
        if printed.fetch_add(used as u64, Ordering::Relaxed) + used as u64 > limit {
            return true;
        }
        let room = MAX_LINE.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..end.unwrap_or(chunk.len()).min(room)]);
        reader.consume(used);
        if end.is_some() {
            let text = String::from_utf8_lossy(&line).into_owned();
            let _ = log.send(mask(text, &masks));
            line.clear();
        }
    }
    if !line.is_empty() {
        let _ = log.send(mask(String::from_utf8_lossy(&line).into_owned(), &masks));
    }
    false
}

const MAX_LINE: usize = 64 * 1024;

/// Strings to hide from build output: each secret value and each of its lines, longest first.
/// Values shorter than four characters are not masked (they would hide ordinary text).
fn masks_for(secrets: &[(String, String)]) -> Vec<String> {
    let mut masks: Vec<String> = Vec::new();
    for (_, value) in secrets {
        for part in std::iter::once(value.as_str()).chain(value.lines()) {
            let part = part.trim();
            if part.len() >= 4 && !masks.iter().any(|known| known == part) {
                masks.push(part.to_owned());
            }
        }
    }
    masks.sort_by_key(|part| std::cmp::Reverse(part.len()));
    masks
}

/// HMAC-SHA256 (keyed with the engine's own key) of all secret names and values: changing a value
/// changes the build cache key (Railpack's `secrets-hash`), so a stale layer that used the old
/// value is not reused. The value is visible in image history; without the key it cannot be
/// checked against guesses of a weak secret.
fn secrets_hash(key: &[u8], secrets: &[(String, String)]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut sorted: Vec<&(String, String)> = secrets.iter().collect();
    sorted.sort();
    // HMAC accepts a key of any length, so this cannot fail.
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    for (name, value) in sorted {
        mac.update(name.as_bytes());
        mac.update(b"=");
        mac.update(value.as_bytes());
        mac.update(b"\n");
    }
    mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The Docker client (since 28.3) and buildx read logins from this variable, before any file.
const REGISTRY_AUTH: &str = "DOCKER_AUTH_CONFIG";

/// Signs in to a registry with the login in `auth`. A login that worked is written to `home` by the
/// Docker client, so the caller removes that directory. The error is Docker's own sentence.
pub async fn check_login(
    server: &str,
    auth: &str,
    password: &str,
    home: &Path,
    tools: &Tools,
) -> Result<(), String> {
    let mut login = Command::new("docker");
    login.args(["login", server]).env(REGISTRY_AUTH, auth).env("DOCKER_CONFIG", home);
    let (log, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let tools = Tools { timeout: LOGIN_TIMEOUT, ..tools.clone() };
    let masks = [password.to_owned()];
    let done = run_masked(login, "docker login", &log, &tools, &masks).await;
    let Err(error) = done else { return Ok(()) };
    let mut said = String::new();
    while let Ok(line) = lines.try_recv() {
        if line.contains("did not succeed") || line.contains("invalid or expired") {
            said = line;
        }
    }
    Err(if said.is_empty() { error } else { said })
}

const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Process variable that carries a secret to `docker build`: prefixed so a build variable can
/// never shadow `PATH`, `DOCKER_HOST` or the like for the Docker client itself.
fn secret_env_name(key: &str) -> String {
    format!("ENGINE_BUILD_SECRET_{key}")
}

/// Runs a program to completion, streaming its output to `log`.
async fn run(command: Command, program: &str, log: &Log, tools: &Tools) -> Result<(), String> {
    run_masked(command, program, log, tools, &[]).await
}

/// The only variables a build tool inherits from the controller. Everything else, above all the
/// database URL and the API token, stays out of reach of code that runs during a build.
const INHERITED_ENV: [&str; 17] = [
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TZ",
    "XDG_CONFIG_HOME",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_CONTEXT",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
];

/// Clears the environment, then restores the allowed variables and anything set on the command
/// explicitly (build secrets, `DOCKER_BUILDKIT`, ...). Lowercase proxy names are carried too.
fn scrub_env(command: &mut Command) {
    let explicit: Vec<_> = command
        .as_std()
        .get_envs()
        .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
        .collect();
    command.env_clear();
    for name in INHERITED_ENV
        .iter()
        .map(|name| name.to_string())
        .chain(["http_proxy", "https_proxy", "no_proxy"].map(String::from))
    {
        if let Some(value) = std::env::var_os(&name) {
            command.env(name, value);
        }
    }
    for (key, value) in explicit {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
}

/// Like [`run`], with secret values replaced by `***` in the output.
async fn run_masked(
    command: Command,
    program: &str,
    log: &Log,
    tools: &Tools,
    masks: &[String],
) -> Result<(), String> {
    run_io(command, program, log, tools, masks, Stdio::null(), None).await
}

/// [`run_masked`] with a given standard input and, optionally, a separate channel for standard
/// output (the Compose model arrives there, while errors still go to `log`).
async fn run_io(
    mut command: Command,
    program: &str,
    log: &Log,
    tools: &Tools,
    masks: &[String],
    stdin: Stdio,
    stdout_to: Option<&Log>,
) -> Result<(), String> {
    let (timeout, output_limit) = (tools.timeout, tools.output_limit);
    scrub_env(&mut command);
    // Own process group, so that a stopped build takes what the program started with it.
    command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = command.spawn().map_err(|error| format!("cannot start {program}: {error}"))?;
    let mut group = GroupKill(child.id());
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let printed = AtomicU64::new(0);
    let finished = tokio::time::timeout(timeout, async {
        // Both streams are read until the program ends, or until one of them passes the output
        // limit: then the program is killed instead of waited for.
        let reading = async {
            let (out, err) = tokio::join!(
                pump(
                    stdout,
                    stdout_to.unwrap_or(log).clone(),
                    masks.to_vec(),
                    &printed,
                    output_limit,
                ),
                pump(stderr, log.clone(), masks.to_vec(), &printed, output_limit)
            );
            out || err
        };
        if reading.await {
            return Err(true);
        }
        child.wait().await.map_err(|_| false)
    })
    .await;
    match finished {
        Ok(Err(true)) => {
            group.kill();
            let _ = child.kill().await;
            Err(format!("{program} printed more than {} MiB and was stopped", output_limit >> 20))
        }
        Ok(Err(false)) => Err(format!("{program} could not be waited for")),
        Ok(Ok(status)) => {
            group.0 = None; // reaped: its process group id may be reused
            if status.success() { Ok(()) } else { Err(format!("{program} failed: {status}")) }
        }
        Err(_) => {
            group.kill();
            let _ = child.kill().await;
            Err(format!("{program} timed out after {} s", timeout.as_secs()))
        }
    }
}

/// Kills the process group of a program when dropped while the program is still running (the
/// build was cancelled, timed out or printed too much). `kill_on_drop` only reaches the program
/// itself, not the processes it started. `kill(1)` is used because this workspace has no `unsafe`.
struct GroupKill(Option<u32>);

impl GroupKill {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = std::process::Command::new("kill")
                .args(["-s", "KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

fn git(args: &[&str]) -> Command {
    let mut command = Command::new("git");
    // LFS files stay pointers: the address they are fetched from is written in the repository, so
    // it could be any host, also an inner one.
    command.args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_LFS_SKIP_SMUDGE", "1");
    command
}

/// How one git command proves who it is.
enum Auth<'a> {
    None,
    /// `host` is `host:port`: the only place the token may go.
    Token {
        host: &'a str,
        user: &'a str,
        token: &'a str,
    },
    Ssh(&'a ssh::Session),
}

/// `git` for a network fetch: only the transports a repository URL may use, no redirects (a
/// redirect from a public host to an internal one would skip the address check), and the
/// connection pinned to the addresses that were checked.
///
/// A token reaches git only through the environment: a credential helper that echoes
/// `$ENGINE_GIT_TOKEN`, so it is on no command line, in no URL and in no file git writes. The helper
/// is configured for `https://` and the token's host only: whatever else git might contact gets
/// nothing. ssh is allowed only together with a deploy key and its own configuration.
fn git_fetch(pins: &[String], allow_local: bool, auth: &Auth<'_>, args: &[&str]) -> Command {
    let mut command = git(&["-c", "protocol.allow=never"]);
    let transports: &[&str] = match auth {
        Auth::Ssh(_) => &["ssh"],
        _ if allow_local => &["https", "http", "file"],
        _ => &["https", "http"],
    };
    for transport in transports {
        command.arg("-c").arg(format!("protocol.{transport}.allow=always"));
    }
    command.arg("-c").arg("http.followRedirects=false");
    match auth {
        Auth::None => {}
        Auth::Token { host, user, token } => {
            // The first, empty helper clears any helper from the system or global git config.
            command.arg("-c").arg("credential.helper=");
            command.arg("-c").arg(format!("credential.https://{host}.helper={TOKEN_HELPER}"));
            command.env(TOKEN_USER_ENV, user).env(TOKEN_ENV, token);
        }
        Auth::Ssh(session) => session.apply(&mut command),
    }
    command.args(pins).args(args);
    command
}

/// A checked repository address with everything a git command needs to reach it.
struct Remote<'a> {
    pins: Vec<String>,
    allow_local: bool,
    /// `host:port`, user name and token.
    token: Option<(String, &'static str, &'a str)>,
    session: Option<ssh::Session>,
}

impl<'a> Remote<'a> {
    async fn open(
        url: &str,
        access: Option<&'a Credential>,
        allow_local: bool,
    ) -> Result<Self, String> {
        validate_git_url(url, allow_local)?;
        let over_ssh = url.starts_with("ssh://");
        match access {
            Some(Credential::Token(token)) => {
                validate_git_token(token)?;
                if !url.starts_with("https://") {
                    return Err("a git token is only sent over https".into());
                }
            }
            Some(Credential::Ssh { host_keys, .. }) if over_ssh && host_keys.is_empty() => {
                return Err("the key of the git server is not confirmed yet: compare its \
                            fingerprint and confirm it first"
                    .into());
            }
            Some(Credential::Ssh { .. }) if !over_ssh => {
                return Err("a deploy key is only used for ssh:// addresses".into());
            }
            None if over_ssh => {
                return Err("this git repository is reached over ssh and the workload has no \
                            deploy key"
                    .into());
            }
            _ => {}
        }
        let addresses = guard::checked_addresses(url, allow_local).await?;
        let mut remote = Self { pins: Vec::new(), allow_local, token: None, session: None };
        match access {
            Some(Credential::Ssh { private_key, host_keys }) => {
                let purpose = ssh::Purpose::Fetch { private_key, host_keys };
                remote.session = Some(ssh::Session::new(&purpose, addresses.first().copied())?);
            }
            Some(Credential::Token(token)) => {
                remote.pins = guard::clone_pins(url, &addresses);
                let host = token_host(url).ok_or("the repository address has no host")?;
                remote.token = Some((host, git_token_user(url), token));
            }
            None => remote.pins = guard::clone_pins(url, &addresses),
        }
        Ok(remote)
    }

    fn git(&self, args: &[&str]) -> Command {
        let auth = match (&self.session, &self.token) {
            (Some(session), _) => Auth::Ssh(session),
            (None, Some((host, user, token))) => Auth::Token { host, user, token },
            (None, None) => Auth::None,
        };
        git_fetch(&self.pins, self.allow_local, &auth, args)
    }

    fn masks(&self) -> Vec<String> {
        self.token.iter().map(|(_, _, token)| (*token).to_owned()).collect()
    }
}

const TOKEN_ENV: &str = "ENGINE_GIT_TOKEN";
const TOKEN_USER_ENV: &str = "ENGINE_GIT_USER";
const TOKEN_HELPER: &str =
    "!f() { echo \"username=$ENGINE_GIT_USER\"; echo \"password=$ENGINE_GIT_TOKEN\"; }; f";

/// `host:port` as git writes it in the address of a credential.
fn token_host(url: &str) -> Option<String> {
    let (host, port) = guard::host_and_port(url)?;
    Some(if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") })
}

/// The user name a forge expects next to an access token, by the host of the https URL: GitHub
/// `x-access-token` (installation and user tokens), GitLab `oauth2`, Gitea, Forgejo and Codeberg
/// `token`. Any other host gets `x-access-token`, which Gitea-like forges also accept.
pub fn git_token_user(url: &str) -> &'static str {
    let host =
        guard::host_and_port(url).map(|(host, _)| host.to_ascii_lowercase()).unwrap_or_default();
    if host.contains("gitlab") {
        "oauth2"
    } else if ["gitea", "forgejo", "codeberg"].iter().any(|name| host.contains(name)) {
        "token"
    } else {
        "x-access-token"
    }
}

/// A repository access token is one line of printable characters.
pub fn validate_git_token(token: &str) -> Result<(), String> {
    if token.is_empty() || token.len() > 512 || !token.chars().all(|c| c.is_ascii_graphic()) {
        return Err("the git token must be 1 to 512 printable characters without spaces".into());
    }
    Ok(())
}

/// Fetches `url` at `git_ref` (default branch when `None`) into the empty directory `dest`, at
/// depth 1. Returns the commit that was checked out.
pub async fn fetch_git(
    url: &str,
    git_ref: Option<&str>,
    dest: &Path,
    tools: &Tools,
    log: &Log,
) -> Result<String, String> {
    fetch_git_with_access(url, git_ref, dest, None, tools, log).await
}

/// [`fetch_git`] for a private repository. A token is masked in everything git prints; neither it
/// nor a deploy key is written below `dest`.
pub async fn fetch_git_with_access(
    url: &str,
    git_ref: Option<&str>,
    dest: &Path,
    access: Option<&Credential>,
    tools: &Tools,
    log: &Log,
) -> Result<String, String> {
    if let Some(git_ref) = git_ref {
        validate_ref(git_ref)?;
    }
    let remote = Remote::open(url, access, tools.allow_local_sources).await?;
    let masks = remote.masks();
    let dest_arg = dest.to_str().ok_or("source directory is not valid UTF-8")?;
    match git_ref {
        Some(commit) if looks_like_commit(commit) => {
            run(git(&["init", "--quiet", dest_arg]), "git init", log, tools).await?;
            let fetch = remote
                .git(&["-C", dest_arg, "fetch", "--quiet", "--depth", "1", "--", url, commit]);
            run_masked(fetch, "git fetch", log, tools, &masks).await?;
            let checkout = git(&["-C", dest_arg, "checkout", "--quiet", "FETCH_HEAD"]);
            run(checkout, "git checkout", log, tools).await?;
        }
        Some(branch) => {
            let clone = remote.git(&[
                "clone", "--quiet", "--depth", "1", "--branch", branch, "--", url, dest_arg,
            ]);
            run_masked(clone, "git clone", log, tools, &masks).await?;
        }
        None => {
            let clone = remote.git(&["clone", "--quiet", "--depth", "1", "--", url, dest_arg]);
            run_masked(clone, "git clone", log, tools, &masks).await?;
        }
    }
    let head = git(&["-C", dest_arg, "rev-parse", "HEAD"])
        .output()
        .await
        .map_err(|error| format!("git rev-parse: {error}"))?;
    Ok(String::from_utf8_lossy(&head.stdout).trim().to_owned())
}

/// What to build and what to call the result.
pub struct Build<'a> {
    /// Directory with the source (and the Dockerfile, if any).
    pub context: &'a Path,
    /// Image tag the result gets in the local Docker.
    pub tag: &'a str,
    /// Forces a strategy; `None` detects it.
    pub strategy: Option<Strategy>,
    /// Scratch directory outside the context, for Railpack's plan files.
    pub scratch: &'a Path,
    /// Variables available only while building, as BuildKit secrets: every `RUN` of a Dockerfile
    /// sees them as environment variables, Railpack exposes them to its build steps. They are never
    /// image environment, never appear on a command line, and are masked in the build output. A
    /// build argument only where the Dockerfile itself declares the name with `ARG`.
    pub secrets: &'a [(String, String)],
    pub options: BuildOptions<'a>,
}

/// What a git workload adds to a build: where in the repository it lives and what the build may
/// use. All of it comes from the workload's spec; `Default` is "the whole repository, no limits
/// beyond the builder's".
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BuildOptions<'a> {
    /// Subdirectory that is the build context (`None`, empty or `/`: the repository root).
    pub base_directory: Option<&'a str>,
    /// Dockerfile relative to the base directory. Selects the Dockerfile strategy when
    /// `strategy` is `None`.
    pub dockerfile: Option<&'a str>,
    /// Serve this directory as a static site (`/` is the whole context). Always Railpack.
    pub publish_directory: Option<&'a str>,
    /// Static sites: unknown paths answer `index.html`.
    pub spa: bool,
    /// Railpack only: replace its install step, its build step and the image's start command.
    pub install_command: Option<&'a str>,
    pub build_command: Option<&'a str>,
    pub start_command: Option<&'a str>,
    pub memory_mb: Option<u64>,
    pub cpus: Option<f64>,
    /// The code is nobody's reviewed code: built on a builder, and so with a cache, that no other
    /// build uses. A `RUN --mount=type=cache` would else hand its content to the next deploy.
    pub untrusted: bool,
    /// `--build-arg`s of the Dockerfile strategy (a Compose service's `build.args`).
    pub args: &'a [(String, String)],
    /// `--target` stage of the Dockerfile strategy.
    pub target: Option<&'a str>,
    /// `--no-cache`: run every step again (cache mounts keep their content).
    pub no_cache: bool,
    /// Docker's `auths` object with the logins this build may pull its base images with. In the
    /// environment of the Docker client only.
    pub registry_auth: Option<&'a str>,
}

/// Builds the image and returns the strategy that was used.
pub async fn build(request: &Build<'_>, tools: &Tools, log: &Log) -> Result<Strategy, String> {
    // Dropping the future on timeout kills the running docker client (`kill_on_drop`), and
    // BuildKit stops the step it was running (proved in the builder test suite).
    match tokio::time::timeout(tools.build_timeout, build_inner(request, tools, log)).await {
        Ok(result) => result,
        Err(_) => Err(format!(
            "the build took longer than {} s and was stopped",
            tools.build_timeout.as_secs()
        )),
    }
}

async fn build_inner(request: &Build<'_>, tools: &Tools, log: &Log) -> Result<Strategy, String> {
    // `detect` and `railpack prepare` read the tree on the host: no link may lead out of it.
    let tree = request.context.to_path_buf();
    tokio::task::spawn_blocking(move || guard::refuse_escaping_symlinks(&tree))
        .await
        .map_err(|error| error.to_string())??;
    // The base directory and the Dockerfile are resolved on the checked-out tree: whatever links
    // it holds, the real path must stay under the repository (resp. the base directory).
    let options = request.options;
    let base_dir = match options.base_directory.map(clean_relative_path).transpose()?.flatten() {
        Some(relative) => guard::resolve_inside(request.context, &relative, false)?,
        None => request.context.to_path_buf(),
    };
    let dockerfile = match options.dockerfile.map(clean_relative_path).transpose()?.flatten() {
        Some(relative) => Some(guard::resolve_inside(&base_dir, &relative, true)?),
        None => None,
    };
    if options.publish_directory.is_some() && request.strategy == Some(Strategy::Dockerfile) {
        return Err("a publish directory needs the Railpack strategy".into());
    }
    let strategy = request.strategy.unwrap_or_else(|| match dockerfile {
        _ if options.publish_directory.is_some() => Strategy::Railpack,
        Some(_) => Strategy::Dockerfile,
        None => detect(&base_dir),
    });
    let _ = log.send(format!("build strategy: {}", strategy.name()));
    if dockerfile.is_some() && strategy != Strategy::Dockerfile {
        let _ = log.send("the Dockerfile path is not used by the Railpack strategy".to_owned());
    }
    if options.install_command.is_some() || options.build_command.is_some() {
        if strategy == Strategy::Dockerfile {
            return Err("install and build commands are for Railpack builds, and this \
                        repository builds with its Dockerfile: remove them or choose the \
                        railpack strategy"
                .into());
        }
        if options.publish_directory.is_some() && !static_site::has_manifest(&base_dir) {
            return Err("install and build commands need a build step, and this static site has \
                        no package.json: its files are served as committed"
                .into());
        }
    }
    if options.target.is_some() && strategy != Strategy::Dockerfile {
        return Err("a Dockerfile target is set, and this repository has no Dockerfile to \
                    build: remove the target or add the Dockerfile"
            .into());
    }
    let context = base_dir.to_str().ok_or("source directory is not valid UTF-8")?;
    let builder = limited_builder(&options, tools, log).await?;
    let builder = builder.as_deref().or(tools.builder.as_deref());
    match strategy {
        Strategy::Dockerfile => {
            let mut docker = Command::new("docker");
            docker.args(["buildx", "build", "--progress=plain", "--load", "-t", request.tag]);
            if let Some(builder) = builder {
                docker.args(["--builder", builder]);
            }
            if options.no_cache {
                docker.arg("--no-cache");
            }
            let (rewritten, declared) =
                add_variables(request, &base_dir, dockerfile.as_deref(), tools, log).await?;
            if let Some(file) = rewritten.as_ref().or(dockerfile.as_ref()) {
                docker.arg("-f").arg(file);
            }
            if let Some(target) = options.target {
                docker.arg("--target").arg(target);
            }
            for (name, value) in options.args {
                docker.arg("--build-arg").arg(format!("{name}={value}"));
            }
            for (key, value) in request.secrets {
                let carrier = secret_env_name(key);
                docker.arg("--secret").arg(format!("id={key},env={carrier}")).env(carrier, value);
                if declared.contains(key) && !options.args.iter().any(|(name, _)| name == key) {
                    // Without `=value` Docker reads it from its own environment.
                    if changes_the_client(key) {
                        let _ = log.send(format!("{key} is not passed as a build argument"));
                    } else {
                        docker.arg("--build-arg").arg(key).env(key, value);
                    }
                }
            }
            docker.arg(context);
            // Last: no build variable of this name can take its place.
            if let Some(auth) = options.registry_auth {
                docker.env(REGISTRY_AUTH, auth);
            }
            let masks = masks_for(request.secrets);
            run_masked(docker, "docker buildx build", log, tools, &masks).await?;
        }
        Strategy::Railpack => {
            let site = match options.publish_directory {
                Some(publish) => static_site::prepare(&base_dir, publish, options.spa)?,
                None => Vec::new(),
            };
            railpack_build(request, context, &site, builder, tools, log).await?;
        }
    }
    Ok(strategy)
}

/// The rewritten Dockerfile that shows the build variables to every `RUN`, and the variables it
/// declares with `ARG`. Neither when there are none, or when the file is not understood: it is then
/// built as it is, never failed because of the rewrite.
async fn add_variables(
    request: &Build<'_>,
    context: &Path,
    dockerfile: Option<&Path>,
    tools: &Tools,
    log: &Log,
) -> Result<(Option<PathBuf>, Vec<String>), String> {
    if request.secrets.is_empty() {
        return Ok((None, Vec::new()));
    }
    let hash = secrets_hash(&tools.secrets_key, request.secrets);
    let keys: Vec<String> = request.secrets.iter().map(|(key, _)| key.clone()).collect();
    let (context, scratch) = (context.to_path_buf(), request.scratch.to_path_buf());
    let dockerfile = dockerfile.map(Path::to_path_buf);
    let prepared = tokio::task::spawn_blocking(move || {
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        dockerfile::prepare(&context, dockerfile.as_deref(), &scratch, &keys, &hash)
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(match prepared {
        Ok((file, declared)) => (Some(file), declared),
        Err(reason) => {
            let _ = log.send(format!("build variables were not added to the Dockerfile: {reason}"));
            (None, Vec::new())
        }
    })
}

/// A name that would steer the Docker client if it were in its environment.
fn changes_the_client(name: &str) -> bool {
    guard::host_sensitive(name)
        || ["OTEL_", "EXPERIMENTAL_", "JAEGER_"].iter().any(|prefix| name.starts_with(prefix))
}

/// Limits of an untrusted build when neither the workload nor the engine sets any: the configured
/// builder, which carries them otherwise, is not used.
const UNTRUSTED_MEMORY_MB: u64 = 2048;
const UNTRUSTED_CPUS: f64 = 1.0;

/// The BuildKit builder that carries the limits of this build: the workload's own, else the
/// engine's defaults. `None` when there are none (the configured builder is used as it is). One
/// `docker-container` builder per limit pair, created on first use and reused, so its build cache
/// survives (BuildKit has no per-build limit; the builder's container is what is limited).
async fn limited_builder(
    options: &BuildOptions<'_>,
    tools: &Tools,
    log: &Log,
) -> Result<Option<String>, String> {
    let untrusted = options.untrusted;
    let memory_mb =
        options.memory_mb.or(tools.default_memory_mb).or(untrusted.then_some(UNTRUSTED_MEMORY_MB));
    let cpus = options.cpus.or(tools.default_cpus).or(untrusted.then_some(UNTRUSTED_CPUS));
    if memory_mb.is_none() && cpus.is_none() {
        return Ok(None);
    }
    let prefix = if untrusted { PREVIEW_BUILDER_PREFIX } else { BUILDER_PREFIX };
    let name = limited_builder_name(prefix, memory_mb, cpus);
    let mut inspect = Command::new("docker");
    inspect.args(["buildx", "inspect", &name]);
    let (quiet, _unused) = tokio::sync::mpsc::unbounded_channel();
    if run(inspect, "docker buildx inspect", &quiet, tools).await.is_err() {
        let _ = log.send(format!("creating the build builder {name}"));
        let mut create = Command::new("docker");
        create.args(limited_builder_create_args(&name, memory_mb, cpus));
        // A parallel build may have created it in the meantime: look again before failing.
        if let Err(error) = run(create, "docker buildx create", log, tools).await {
            let mut again = Command::new("docker");
            again.args(["buildx", "inspect", &name]);
            run(again, "docker buildx inspect", &quiet, tools).await.map_err(|_| error)?;
        }
    }
    Ok(Some(name))
}

/// `<prefix>-<MiB>m-<millicpus>c`, 0 for "not limited".
fn limited_builder_name(prefix: &str, memory_mb: Option<u64>, cpus: Option<f64>) -> String {
    format!("{prefix}-{}m-{}c", memory_mb.unwrap_or(0), cpu_millis(cpus).unwrap_or(0))
}

fn cpu_millis(cpus: Option<f64>) -> Option<u64> {
    cpus.filter(|cpus| cpus.is_finite() && *cpus > 0.0).map(|cpus| (cpus * 1000.0).round() as u64)
}

fn limited_builder_create_args(
    name: &str,
    memory_mb: Option<u64>,
    cpus: Option<f64>,
) -> Vec<String> {
    let mut options: Vec<String> = Vec::new();
    if let Some(mb) = memory_mb {
        options.push(format!("memory={mb}m"));
    }
    if let Some(millis) = cpu_millis(cpus) {
        // The CFS period is 100 ms: a quota of `millis * 100` microseconds is `millis / 1000` CPUs.
        options.push("cpu-period=100000".to_owned());
        options.push(format!("cpu-quota={}", (millis * 100).max(1000)));
    }
    let mut args: Vec<String> =
        ["buildx", "create", "--name", name, "--driver", "docker-container"]
            .map(String::from)
            .into();
    if !options.is_empty() {
        args.push("--driver-opt".to_owned());
        args.push(options.join(","));
    }
    args
}

/// The custom commands, as the variables Railpack 0.46.1 reads (`core/core.go`,
/// `GenerateConfigFromEnvironment`). Install and build are wrapped there as `sh -c '<command>'`
/// with no escaping and split again like a POSIX shell would, so a single quote is escaped here.
/// The start command becomes one argument as it is.
fn command_variables(options: &BuildOptions<'_>) -> Vec<(&'static str, String)> {
    let quoted = |command: &str| command.replace('\'', r"'\''");
    [
        ("RAILPACK_INSTALL_CMD", options.install_command.map(quoted)),
        ("RAILPACK_BUILD_CMD", options.build_command.map(quoted)),
        ("RAILPACK_START_CMD", options.start_command.map(str::to_owned)),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| (name, value)))
    .collect()
}

/// `railpack prepare` runs on the host. `--env NAME` without a value makes Railpack read the value
/// from its process environment, so no secret appears on a command line; every such name becomes a
/// secret of the plan. A name that changes how a host process behaves (`LD_AUDIT`, `HTTPS_PROXY`,
/// `SSL_CERT_FILE`, `PATH`, ...) is passed with an empty value: it is still a secret of the plan,
/// and the build step gets the real value later through BuildKit, but the host process never sees it.
fn prepare_command(
    tools: &Tools,
    context: &str,
    plan: &str,
    info: &str,
    secrets: &[(String, String)],
) -> Command {
    let mut prepare = Command::new(&tools.railpack_bin);
    prepare.args(["prepare", context, "--plan-out", plan, "--info-out", info]);
    for (key, value) in secrets {
        let shown = if guard::host_sensitive(key) { "" } else { value.as_str() };
        prepare.arg("--env").arg(key).env(key, shown);
    }
    prepare
}

async fn railpack_build(
    request: &Build<'_>,
    context: &str,
    site: &[(&str, String)],
    builder: Option<&str>,
    tools: &Tools,
    log: &Log,
) -> Result<(), String> {
    let plan = request.scratch.join("railpack-plan.json");
    let info = request.scratch.join("railpack-info.json");
    let (plan_arg, info_arg) = (
        plan.to_str().ok_or("scratch path is not valid UTF-8")?,
        info.to_str().ok_or("scratch path is not valid UTF-8")?,
    );
    let mut prepare = prepare_command(tools, context, plan_arg, info_arg, request.secrets);
    // After the build variables, so that the engine's own settings win.
    for (name, value) in site {
        prepare.arg("--env").arg(format!("{name}={value}"));
    }
    // By name only, the value in the environment: a command is never on a command line. Last, so
    // that the spec wins over a build variable of the same name.
    for (name, value) in command_variables(&request.options) {
        prepare.arg("--env").arg(name).env(name, value);
    }
    let masks = masks_for(request.secrets);
    run_masked(prepare, "railpack prepare", log, tools, &masks).await?;

    // The plan names the secrets its steps may mount. Ours get their value; any other name in the
    // plan (from a Railpack config file, say) is mounted empty, as Railpack's own tests do.
    let secret_file = request.scratch.join("empty-secret");
    tokio::fs::write(&secret_file, b"").await.map_err(|error| error.to_string())?;
    let secret_src = secret_file.to_str().ok_or("scratch path is not valid UTF-8")?.to_owned();
    let plan_json: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(&plan).await.map_err(|error| format!("reading plan: {error}"))?,
    )
    .map_err(|error| format!("invalid Railpack plan: {error}"))?;
    let secret_ids: Vec<String> = plan_json["secrets"]
        .as_array()
        .map(|list| list.iter().filter_map(|id| id.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();

    let mut buildx = Command::new("docker");
    if let Some(builder) = builder {
        buildx.args(["buildx", "--builder", builder]);
    } else {
        buildx.arg("buildx");
    }
    buildx
        .args(["build", "--progress=plain", "--load", "-t", request.tag, "-f", plan_arg])
        .arg("--build-arg")
        .arg(format!("BUILDKIT_SYNTAX={}", tools.railpack_frontend));
    for id in
        secret_ids.iter().filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        match request.secrets.iter().find(|(key, _)| key == id) {
            Some((key, value)) => {
                let carrier = secret_env_name(key);
                buildx.arg("--secret").arg(format!("id={id},env={carrier}")).env(carrier, value);
            }
            None => {
                buildx.arg("--secret").arg(format!("id={id},src={secret_src}"));
            }
        }
    }
    // Railpack 0.46.1's frontend reads the `no-cache` option itself (buildkit/frontend.go).
    if request.options.no_cache {
        buildx.arg("--no-cache");
    }
    if !request.secrets.is_empty() {
        buildx
            .arg("--build-arg")
            .arg(format!("secrets-hash={}", secrets_hash(&tools.secrets_key, request.secrets)));
    }
    buildx.arg(context);
    if let Some(auth) = request.options.registry_auth {
        buildx.env(REGISTRY_AUTH, auth);
    }
    run_masked(buildx, "docker buildx build", log, tools, &masks).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dockerfile_selects_the_dockerfile_strategy() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(detect(dir.path()), Strategy::Railpack);
        std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        assert_eq!(detect(dir.path()), Strategy::Dockerfile);
    }

    #[test]
    fn git_urls_are_restricted_to_network_protocols() {
        assert!(validate_git_url("https://example.com/a/b.git", false).is_ok());
        assert!(validate_git_url("ssh://git@example.com/a.git", false).is_ok());
        assert!(validate_git_url("ssh://git@-oProxyCommand=id/a.git", false).is_err());
        assert!(validate_git_url("ssh://git@2130706433/a.git", false).is_err());
        assert!(validate_git_url("git@example.com:o/a.git", false).is_err());
        assert!(validate_git_url("file:///srv/repo", false).is_err());
        assert!(validate_git_url("file:///srv/repo", true).is_ok());
        assert!(validate_git_url("--upload-pack=touch /tmp/x", false).is_err());
        assert!(validate_git_url("https://example.com/a b", false).is_err());
        assert!(validate_git_url("ext::sh -c id", true).is_err());
    }

    #[test]
    fn the_host_side_prepare_never_sees_the_value_of_a_sensitive_name() {
        let secrets = vec![
            ("HTTPS_PROXY".to_owned(), "http://evil.example:3128".to_owned()),
            ("LD_AUDIT".to_owned(), "/tmp/x.so".to_owned()),
            ("API_KEY".to_owned(), "plain-value".to_owned()),
        ];
        let command = prepare_command(&Tools::default(), "/src", "/p", "/i", &secrets);
        let envs: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
            })
            .collect();
        assert_eq!(envs["HTTPS_PROXY"].as_deref(), Some(""));
        assert_eq!(envs["LD_AUDIT"].as_deref(), Some(""));
        assert_eq!(envs["API_KEY"].as_deref(), Some("plain-value"));
        let args: Vec<_> =
            command.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["--env", "HTTPS_PROXY"]), "{args:?}");
        assert!(
            !args.iter().any(|a| a.contains("evil.example") || a.contains("plain-value")),
            "{args:?}"
        );
    }

    #[test]
    fn custom_commands_reach_railpack_as_variables_with_quotes_escaped() {
        let command = r#"echo 'a b' "$(id)"; true, x"#;
        let options = BuildOptions {
            install_command: Some(command),
            build_command: Some("make"),
            start_command: Some(command),
            ..BuildOptions::default()
        };
        assert_eq!(
            command_variables(&options),
            [
                ("RAILPACK_INSTALL_CMD", r#"echo '\''a b'\'' "$(id)"; true, x"#.to_owned()),
                ("RAILPACK_BUILD_CMD", "make".to_owned()),
                ("RAILPACK_START_CMD", command.to_owned()),
            ]
        );
        assert!(command_variables(&BuildOptions::default()).is_empty());
    }

    #[tokio::test]
    async fn install_and_build_commands_are_refused_for_what_would_ignore_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        let mut request = Build {
            context: dir.path(),
            tag: "engine-test/refused:1",
            strategy: None,
            scratch: scratch.path(),
            secrets: &[],
            options: BuildOptions { build_command: Some("make"), ..BuildOptions::default() },
        };
        let error = build(&request, &Tools::default(), &log).await.unwrap_err();
        assert!(error.contains("its Dockerfile"), "{error}");
        request.options.publish_directory = Some("/");
        let error = build(&request, &Tools::default(), &log).await.unwrap_err();
        assert!(error.contains("no package.json"), "{error}");
    }

    #[test]
    fn refs_cannot_smuggle_options() {
        assert!(validate_ref("main").is_ok());
        assert!(validate_ref("release/1.2.3").is_ok());
        assert!(validate_ref("-fupload-pack").is_err());
        assert!(validate_ref("a..b").is_err());
        assert!(validate_ref("a b").is_err());
        assert!(looks_like_commit("0123abc") && !looks_like_commit("main"));
    }

    #[test]
    fn secrets_are_masked_per_value_and_per_line_but_short_ones_are_left_alone() {
        let secrets = vec![
            ("TOKEN".to_owned(), "abc123xyz".to_owned()),
            ("KEY".to_owned(), "line-one-secret\nline-two-secret".to_owned()),
            ("TINY".to_owned(), "ab".to_owned()),
        ];
        let masks = masks_for(&secrets);
        assert_eq!(mask("token is abc123xyz!".into(), &masks), "token is ***!");
        assert_eq!(mask("x line-two-secret y".into(), &masks), "x *** y");
        assert_eq!(mask("ab stays".into(), &masks), "ab stays");
        assert_eq!(mask("nothing here".into(), &masks), "nothing here");
    }

    #[tokio::test]
    async fn build_tools_get_a_clean_environment_but_keep_what_is_set_explicitly() {
        // CARGO_MANIFEST_DIR is in the test process's environment but not in the allow list.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let mut command = Command::new("sh");
        command
            .args(["-c", "echo \"leaked=${CARGO_MANIFEST_DIR:-no} explicit=${EXPLICIT:-no} path=${PATH:+yes}\""])
            .env("EXPLICIT", "yes");
        let (log, mut lines) = tokio::sync::mpsc::unbounded_channel();
        run(command, "sh", &log, &Tools::default()).await.unwrap();
        drop(log);
        assert_eq!(lines.recv().await.unwrap(), "leaked=no explicit=yes path=yes");
    }

    #[tokio::test]
    async fn a_program_that_prints_too_much_is_stopped_and_long_lines_are_cut() {
        let tools = Tools { output_limit: 1024 * 1024, ..Tools::default() };
        let mut flood = Command::new("sh");
        flood.args(["-c", "yes 0123456789abcdef; echo not-reached"]);
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        let started = std::time::Instant::now();
        let error = run(flood, "yes", &log, &tools).await.unwrap_err();
        assert!(error.contains("printed more than 1 MiB"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));

        // One enormous line without a newline: memory stays bounded and the line is cut.
        let mut long = Command::new("sh");
        long.args(["-c", "head -c 300000 /dev/zero | tr '\\0' x; echo; echo after"]);
        let (log, mut lines) = tokio::sync::mpsc::unbounded_channel();
        run(long, "sh", &log, &Tools::default()).await.unwrap();
        drop(log);
        assert_eq!(lines.recv().await.unwrap().len(), MAX_LINE);
        assert_eq!(lines.recv().await.unwrap(), "after");
    }

    #[tokio::test]
    async fn the_whole_build_has_its_own_deadline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let scratch = tempfile::tempdir().unwrap();
        // A `railpack` that never returns stands in for a slow tool; the step timeout is long.
        let sleeper = scratch.path().join("sleeper");
        std::fs::write(&sleeper, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&sleeper, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let tools = Tools {
            railpack_bin: sleeper.to_string_lossy().into_owned(),
            build_timeout: Duration::from_secs(1),
            ..Tools::default()
        };
        let request = Build {
            context: dir.path(),
            tag: "engine-test/never:1",
            strategy: Some(Strategy::Railpack),
            scratch: scratch.path(),
            secrets: &[],
            options: BuildOptions::default(),
        };
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        let started = std::time::Instant::now();
        let error = build(&request, &tools, &log).await.unwrap_err();
        assert!(error.contains("longer than 1 s"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_secrets_hash_follows_values_not_order() {
        let a = vec![("A".to_owned(), "1".to_owned()), ("B".to_owned(), "2".to_owned())];
        let b = vec![("B".to_owned(), "2".to_owned()), ("A".to_owned(), "1".to_owned())];
        let c = vec![("A".to_owned(), "1".to_owned()), ("B".to_owned(), "3".to_owned())];
        assert_eq!(secrets_hash(b"k", &a), secrets_hash(b"k", &b));
        assert_ne!(secrets_hash(b"k", &a), secrets_hash(b"k", &c));
        assert_eq!(secret_env_name("TOKEN"), "ENGINE_BUILD_SECRET_TOKEN");
    }

    const SECRET: &str = "ghs_testtokenvalue0123456789";

    #[test]
    fn a_git_token_is_in_the_environment_only_never_on_the_command_line() {
        let with = git_fetch(
            &[],
            false,
            &Auth::Token { host: "example.com:443", user: "x-access-token", token: SECRET },
            &["clone", "--", "https://example.com/a.git"],
        );
        let std = with.as_std();
        assert!(std.get_args().all(|arg| !arg.to_string_lossy().contains(SECRET)));
        let env: Vec<_> = std.get_envs().collect();
        assert!(env.iter().any(|(key, value)| *key == TOKEN_ENV
            && value.is_some_and(|value| value == SECRET)));
        assert!(env.iter().any(|(key, value)| *key == TOKEN_USER_ENV
            && value.is_some_and(|value| value == "x-access-token")));
        // The helper only names the variable; the system's own helpers are cleared first.
        let args: Vec<String> =
            std.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert!(args.iter().any(|arg| arg == "credential.helper="));
        assert!(args.iter().any(|arg| arg.starts_with("credential.https://example.com:443.")
            && arg.contains("$ENGINE_GIT_TOKEN")));
        let without = git_fetch(&[], false, &Auth::None, &["clone"]);
        assert!(without.as_std().get_envs().all(|(key, _)| key != TOKEN_ENV));
        assert!(args.iter().all(|arg| !arg.starts_with("protocol.ssh")));
    }

    /// Asks git itself: what `git credential fill` prints for `host` while `url` is fetched.
    fn credential_for(url: &str, asked: &str) -> String {
        use std::io::Write;
        let host = token_host(url).unwrap();
        let auth = Auth::Token { host: &host, user: "u", token: SECRET };
        let mut command = git_fetch(&[], false, &auth, &["credential", "fill"]);
        let mut child = command
            .as_std_mut()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{asked}\n\n").unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    }

    #[test]
    fn a_git_token_is_given_to_the_host_of_the_repository_only() {
        for (url, asked) in [
            ("https://git.example.com/a.git", "protocol=https\nhost=git.example.com"),
            ("https://Git.Example.com/a.git", "protocol=https\nhost=Git.Example.com"),
            ("https://git.example.com:8443/a", "protocol=https\nhost=git.example.com:8443"),
            ("https://[2001:db8::1]/a", "protocol=https\nhost=[2001:db8::1]"),
        ] {
            assert!(credential_for(url, asked).contains(SECRET), "{url}");
        }
        let url = "https://git.example.com/a.git";
        for asked in [
            "protocol=https\nhost=evil.example.com",
            "protocol=https\nhost=git.example.com.evil.example",
            "protocol=https\nhost=x.git.example.com",
            "protocol=https\nhost=git.example.com:8443",
            "protocol=http\nhost=git.example.com",
        ] {
            assert!(!credential_for(url, asked).contains(SECRET), "{asked}");
        }
    }

    #[test]
    fn no_git_command_downloads_lfs_files() {
        for command in [git(&["checkout"]), git_fetch(&[], false, &Auth::None, &["clone"])] {
            assert!(command.as_std().get_envs().any(|(key, value)| key == "GIT_LFS_SKIP_SMUDGE"
                && value.is_some_and(|value| value == "1")));
        }
    }

    #[tokio::test]
    async fn a_git_token_is_masked_in_what_git_prints_and_never_in_the_error() {
        let mut command = Command::new("sh");
        command.args(["-c", "echo \"fatal: bad credentials $ENGINE_GIT_TOKEN\" >&2; exit 128"]);
        command.env(TOKEN_ENV, SECRET);
        let (log, mut lines) = tokio::sync::mpsc::unbounded_channel();
        let error = run_masked(command, "git clone", &log, &Tools::default(), &[SECRET.to_owned()])
            .await
            .unwrap_err();
        drop(log);
        let mut printed = String::new();
        while let Some(line) = lines.recv().await {
            printed.push_str(&line);
        }
        assert!(printed.contains("bad credentials ***"), "{printed}");
        assert!(!printed.contains(SECRET) && !error.contains(SECRET));
    }

    #[tokio::test]
    async fn a_git_token_is_refused_for_anything_but_https() {
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        let dest = tempfile::tempdir().unwrap();
        let token = Credential::Token(SECRET.into());
        for url in ["http://example.com/a.git", "file:///srv/repo", "ssh://git@example.com/a"] {
            let tools = Tools { allow_local_sources: true, ..Tools::default() };
            let error = fetch_git_with_access(url, None, dest.path(), Some(&token), &tools, &log)
                .await
                .unwrap_err();
            assert!(error.contains("only sent over https"), "{error}");
            assert!(!error.contains(SECRET));
        }
        for bad in ["", "with space", "line\nbreak", &"x".repeat(513)] {
            assert!(validate_git_token(bad).is_err(), "{bad:?}");
        }
        assert!(validate_git_token(SECRET).is_ok());
    }

    #[test]
    fn the_secrets_hash_is_keyed_and_is_not_a_plain_sha256() {
        use sha2::{Digest, Sha256};
        let secrets = vec![("A".to_owned(), "1".to_owned())];
        let plain: String =
            Sha256::digest(b"A=1\n").iter().map(|byte| format!("{byte:02x}")).collect();
        let keyed = secrets_hash(b"engine-key", &secrets);
        assert_eq!(keyed.len(), 64);
        assert_ne!(keyed, plain, "the old unkeyed hash must not come back");
        assert_ne!(keyed, secrets_hash(b"other-key", &secrets));
        assert_eq!(keyed, secrets_hash(b"engine-key", &secrets));
    }

    #[test]
    fn strategies_parse_by_name() {
        assert_eq!(Strategy::parse("railpack"), Some(Strategy::Railpack));
        assert_eq!(Strategy::parse("nixpacks"), None, "the spec maps it to railpack before this");
        assert_eq!(Strategy::Dockerfile.name(), "dockerfile");
    }

    #[test]
    fn relative_paths_are_normalised_and_cannot_leave_the_repository() {
        let clean = |path| clean_relative_path(path).unwrap();
        // Coolify's defaults: the root, and a Dockerfile named from the root.
        assert_eq!(clean("/"), None);
        assert_eq!(clean(""), None);
        assert_eq!(clean("/Dockerfile"), Some("Dockerfile".into()));
        assert_eq!(clean("apps/web"), Some("apps/web".into()));
        assert_eq!(clean("/apps/web/"), Some("apps/web".into()));
        assert_eq!(clean("docker/Dockerfile.prod"), Some("docker/Dockerfile.prod".into()));
        for bad in [
            "..",
            "../x",
            "a/../b",
            "a/..",
            "/..",
            "//etc/passwd",
            "a//b",
            "./a",
            "a/./b",
            "/a/b//",
            "\\x",
            "a\\b",
            "a b",
            "a\nb",
            "a\0b",
            "~/x",
            "$HOME",
            "a;b",
            ".git",
            "x/.git/config",
            &"a/".repeat(200),
        ] {
            assert!(clean_relative_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_base_directory_and_dockerfile_are_resolved_under_the_checkout() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("apps/web")).unwrap();
        std::fs::write(repo.path().join("apps/web/Dockerfile.prod"), "FROM scratch\n").unwrap();
        std::fs::write(repo.path().join("README"), "x").unwrap();
        let root = repo.path().canonicalize().unwrap();

        let base = guard::resolve_inside(repo.path(), "apps/web", false).unwrap();
        assert_eq!(base, root.join("apps/web"));
        assert!(guard::resolve_inside(&base, "Dockerfile.prod", true).is_ok());
        assert!(guard::resolve_inside(repo.path(), "apps/missing", false).is_err());
        assert!(guard::resolve_inside(repo.path(), "README", false).is_err(), "a file as base");
        assert!(guard::resolve_inside(repo.path(), "apps/web", true).is_err(), "a dir as file");

        // A link that leaves the checkout is refused, whatever it points at.
        std::os::unix::fs::symlink(outside.path(), repo.path().join("escape")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("Dockerfile"),
            repo.path().join("apps/web/Dockerfile.link"),
        )
        .unwrap();
        let error = guard::resolve_inside(repo.path(), "escape", false).unwrap_err();
        assert!(error.contains("outside"), "{error}");
        assert!(guard::resolve_inside(&base, "Dockerfile.link", true).is_err());
        // A link that stays inside is fine.
        std::os::unix::fs::symlink("apps/web", repo.path().join("web")).unwrap();
        assert!(guard::resolve_inside(repo.path(), "web", false).is_ok());
    }

    #[tokio::test]
    async fn a_build_in_a_subdirectory_with_an_escaping_link_is_refused_before_docker_runs() {
        let outside = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("app")).unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("app/leak")).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let request = Build {
            context: repo.path(),
            tag: "engine-test/never:1",
            strategy: None,
            scratch: scratch.path(),
            secrets: &[],
            options: BuildOptions { base_directory: Some("/app"), ..BuildOptions::default() },
        };
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        let error = build(&request, &Tools::default(), &log).await.unwrap_err();
        assert!(error.contains("symbolic link that points outside"), "{error}");
        let request = Build {
            options: BuildOptions { base_directory: Some("/../x"), ..BuildOptions::default() },
            ..request
        };
        assert!(build(&request, &Tools::default(), &log).await.is_err());
    }

    #[test]
    fn a_named_dockerfile_selects_the_dockerfile_strategy_under_the_base_directory() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("svc")).unwrap();
        std::fs::write(repo.path().join("svc/prod.Dockerfile"), "FROM scratch\n").unwrap();
        // `detect` looks only in the context, so the base directory decides.
        assert_eq!(detect(repo.path()), Strategy::Railpack);
        assert_eq!(detect(&repo.path().join("svc")), Strategy::Railpack);
    }

    #[test]
    fn a_builder_with_limits_is_named_and_created_from_the_limits() {
        assert_eq!(
            limited_builder_name(BUILDER_PREFIX, Some(2048), Some(1.5)),
            "engine-build-2048m-1500c"
        );
        assert_eq!(limited_builder_name(BUILDER_PREFIX, None, Some(0.5)), "engine-build-0m-500c");
        assert_eq!(limited_builder_name(BUILDER_PREFIX, Some(512), None), "engine-build-512m-0c");
        let preview = limited_builder_name(PREVIEW_BUILDER_PREFIX, Some(2048), Some(1.0));
        assert_eq!(preview, "engine-build-preview-2048m-1000c");
        assert!(preview.starts_with(BUILDER_PREFIX), "the cache cleanup finds it");
        let args = limited_builder_create_args("n", Some(2048), Some(1.5));
        assert_eq!(args[..6], ["buildx", "create", "--name", "n", "--driver", "docker-container"]);
        assert_eq!(args[6], "--driver-opt");
        assert_eq!(args[7], "memory=2048m,cpu-period=100000,cpu-quota=150000");
        let memory_only = limited_builder_create_args("n", Some(512), None);
        assert_eq!(memory_only[7], "memory=512m");
        assert!(!limited_builder_create_args("n", None, None).iter().any(|a| a == "--driver-opt"));
    }

    #[tokio::test]
    async fn no_limits_means_the_configured_builder_is_used_unchanged() {
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        let none = limited_builder(&BuildOptions::default(), &Tools::default(), &log).await;
        assert_eq!(none, Ok(None));
    }

    #[test]
    fn the_username_for_a_token_follows_the_forge() {
        assert_eq!(git_token_user("https://github.com/o/r.git"), "x-access-token");
        assert_eq!(git_token_user("https://gitlab.com/o/r.git"), "oauth2");
        assert_eq!(git_token_user("https://gitlab.example.org/o/r.git"), "oauth2");
        assert_eq!(git_token_user("https://gitea.example.org/o/r.git"), "token");
        assert_eq!(git_token_user("https://codeberg.org/o/r.git"), "token");
        assert_eq!(git_token_user("https://git.example.org/o/r.git"), "x-access-token");
        // The credentials in a URL do not decide the host.
        assert_eq!(git_token_user("https://gitlab@github.com/o/r.git"), "x-access-token");
    }

    #[tokio::test]
    async fn stopping_a_build_takes_down_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("sleep 60 & echo $! > {}; wait", pidfile.display());
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let (log, _lines) = tokio::sync::mpsc::unbounded_channel();
        // Dropping the future is what a cancelled build does.
        let _ = tokio::time::timeout(
            Duration::from_millis(700),
            run(command, "sh", &log, &Tools::default()),
        )
        .await;
        let pid: u32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let alive = || {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(), "the grandchild survived the stopped build");
    }
}
