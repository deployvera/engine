// SPDX-License-Identifier: AGPL-3.0-only
//! Builder: fetches a workload's source and turns it into an image on the local Docker.
//!
//! Two strategies: a Dockerfile in the repository is built with `docker build`; without one,
//! Railpack plans the build (`railpack prepare`) and BuildKit runs the plan through the Railpack
//! frontend image. Both external programs are driven as processes; their output streams into the
//! caller's log channel line by line.
//!
//! Source code is built by Docker, not by this process, but a repository can still run any
//! command in its build. Run builds on a machine that is allowed to do that.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

/// Receives the output of the programs the builder runs, one line at a time.
pub type Log = UnboundedSender<String>;

/// Railpack's BuildKit frontend. Pin it to the version of the `railpack` binary.
pub const DEFAULT_RAILPACK_FRONTEND: &str = "ghcr.io/railwayapp/railpack-frontend:v0.46.1";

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
    /// Name of the `docker buildx` builder to build on. Unset uses Docker's own BuildKit. A
    /// builder of the `docker-container` driver runs BuildKit in its own container, which can be
    /// given CPU and memory limits and a low CPU weight, so builds cannot starve running apps
    /// ([docs/operations.md](../../docs/operations.md)). The seam to a separate build host.
    pub builder: Option<String>,
    /// Accept `file://` repositories; for tests and local trials only.
    pub allow_local_sources: bool,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            railpack_bin: "railpack".into(),
            railpack_frontend: DEFAULT_RAILPACK_FRONTEND.into(),
            timeout: Duration::from_secs(20 * 60),
            builder: None,
            allow_local_sources: false,
        }
    }
}

/// Keeps the build cache of the Docker host under `limit_mb`, removing the least recently used
/// records first. Unused records only: a build in progress keeps its own.
pub async fn prune_cache(limit_mb: u64, tools: &Tools) -> Result<(), String> {
    let (log, _unused) = tokio::sync::mpsc::unbounded_channel();
    let mut docker = Command::new("docker");
    docker.args(["buildx", "prune", "--force", "--keep-storage", &format!("{limit_mb}MB")]);
    if let Some(builder) = &tools.builder {
        docker.args(["--builder", builder]);
    }
    run(docker, "docker buildx prune", &log, tools.timeout).await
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
    let allowed = url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("ssh://")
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

async fn pump(reader: impl AsyncRead + Unpin, log: Log, masks: Vec<String>) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let _ = log.send(mask(line, &masks));
    }
}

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

/// Hash of all secret names and values: changing a value changes the build cache key (Railpack's
/// `secrets-hash`), so a stale layer that used the old value is not reused.
fn secrets_hash(secrets: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut sorted: Vec<&(String, String)> = secrets.iter().collect();
    sorted.sort();
    let mut hasher = Sha256::new();
    for (key, value) in sorted {
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Process variable that carries a secret to `docker build`: prefixed so a build variable can
/// never shadow `PATH`, `DOCKER_HOST` or the like for the Docker client itself.
fn secret_env_name(key: &str) -> String {
    format!("ENGINE_BUILD_SECRET_{key}")
}

/// Runs a program to completion, streaming its output to `log`.
async fn run(command: Command, program: &str, log: &Log, timeout: Duration) -> Result<(), String> {
    run_masked(command, program, log, timeout, &[]).await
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
    mut command: Command,
    program: &str,
    log: &Log,
    timeout: Duration,
    masks: &[String],
) -> Result<(), String> {
    scrub_env(&mut command);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| format!("cannot start {program}: {error}"))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let finished = tokio::time::timeout(timeout, async {
        let (_, _, status) = tokio::join!(
            pump(stdout, log.clone(), masks.to_vec()),
            pump(stderr, log.clone(), masks.to_vec()),
            child.wait()
        );
        status
    })
    .await;
    match finished {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{program} failed: {status}")),
        Ok(Err(error)) => Err(format!("{program}: {error}")),
        Err(_) => {
            let _ = child.kill().await;
            Err(format!("{program} timed out after {} s", timeout.as_secs()))
        }
    }
}

fn git(args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command.args(args).env("GIT_TERMINAL_PROMPT", "0");
    command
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
    validate_git_url(url, tools.allow_local_sources)?;
    if let Some(git_ref) = git_ref {
        validate_ref(git_ref)?;
    }
    let dest_arg = dest.to_str().ok_or("source directory is not valid UTF-8")?;
    let timeout = tools.timeout;
    match git_ref {
        Some(commit) if looks_like_commit(commit) => {
            run(git(&["init", "--quiet", dest_arg]), "git init", log, timeout).await?;
            let fetch =
                git(&["-C", dest_arg, "fetch", "--quiet", "--depth", "1", "--", url, commit]);
            run(fetch, "git fetch", log, timeout).await?;
            let checkout = git(&["-C", dest_arg, "checkout", "--quiet", "FETCH_HEAD"]);
            run(checkout, "git checkout", log, timeout).await?;
        }
        Some(branch) => {
            let clone =
                git(&["clone", "--quiet", "--depth", "1", "--branch", branch, "--", url, dest_arg]);
            run(clone, "git clone", log, timeout).await?;
        }
        None => {
            let clone = git(&["clone", "--quiet", "--depth", "1", "--", url, dest_arg]);
            run(clone, "git clone", log, timeout).await?;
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
    /// Variables available only while building, as BuildKit secrets: a Dockerfile reads one with
    /// `RUN --mount=type=secret,id=NAME`, Railpack exposes them to its build steps. They are never
    /// build arguments or image environment, never appear on a command line, and are masked in the
    /// build output.
    pub secrets: &'a [(String, String)],
}

/// Builds the image and returns the strategy that was used.
pub async fn build(request: &Build<'_>, tools: &Tools, log: &Log) -> Result<Strategy, String> {
    let strategy = request.strategy.unwrap_or_else(|| detect(request.context));
    let _ = log.send(format!("build strategy: {}", strategy.name()));
    let context = request.context.to_str().ok_or("source directory is not valid UTF-8")?;
    match strategy {
        Strategy::Dockerfile => {
            let mut docker = Command::new("docker");
            docker.args(["buildx", "build", "--progress=plain", "--load", "-t", request.tag]);
            if let Some(builder) = &tools.builder {
                docker.args(["--builder", builder]);
            }
            for (key, value) in request.secrets {
                let carrier = secret_env_name(key);
                docker.arg("--secret").arg(format!("id={key},env={carrier}")).env(carrier, value);
            }
            docker.arg(context);
            let masks = masks_for(request.secrets);
            run_masked(docker, "docker buildx build", log, tools.timeout, &masks).await?;
        }
        Strategy::Railpack => railpack_build(request, context, tools, log).await?,
    }
    Ok(strategy)
}

async fn railpack_build(
    request: &Build<'_>,
    context: &str,
    tools: &Tools,
    log: &Log,
) -> Result<(), String> {
    let plan = request.scratch.join("railpack-plan.json");
    let info = request.scratch.join("railpack-info.json");
    let (plan_arg, info_arg) = (
        plan.to_str().ok_or("scratch path is not valid UTF-8")?,
        info.to_str().ok_or("scratch path is not valid UTF-8")?,
    );
    let mut prepare = Command::new(&tools.railpack_bin);
    prepare.args(["prepare", context, "--plan-out", plan_arg, "--info-out", info_arg]);
    // `--env NAME` without a value makes Railpack read the value from its process environment, so
    // no secret appears on a command line; every such name becomes a secret of the plan.
    for (key, value) in request.secrets {
        prepare.arg("--env").arg(key).env(key, value);
    }
    let masks = masks_for(request.secrets);
    run_masked(prepare, "railpack prepare", log, tools.timeout, &masks).await?;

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
    if let Some(builder) = &tools.builder {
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
    if !request.secrets.is_empty() {
        buildx.arg("--build-arg").arg(format!("secrets-hash={}", secrets_hash(request.secrets)));
    }
    buildx.arg(context);
    run_masked(buildx, "docker buildx build", log, tools.timeout, &masks).await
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
        assert!(validate_git_url("file:///srv/repo", false).is_err());
        assert!(validate_git_url("file:///srv/repo", true).is_ok());
        assert!(validate_git_url("--upload-pack=touch /tmp/x", false).is_err());
        assert!(validate_git_url("https://example.com/a b", false).is_err());
        assert!(validate_git_url("ext::sh -c id", true).is_err());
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
        run(command, "sh", &log, Duration::from_secs(10)).await.unwrap();
        drop(log);
        assert_eq!(lines.recv().await.unwrap(), "leaked=no explicit=yes path=yes");
    }

    #[test]
    fn the_secrets_hash_follows_values_not_order() {
        let a = vec![("A".to_owned(), "1".to_owned()), ("B".to_owned(), "2".to_owned())];
        let b = vec![("B".to_owned(), "2".to_owned()), ("A".to_owned(), "1".to_owned())];
        let c = vec![("A".to_owned(), "1".to_owned()), ("B".to_owned(), "3".to_owned())];
        assert_eq!(secrets_hash(&a), secrets_hash(&b));
        assert_ne!(secrets_hash(&a), secrets_hash(&c));
        assert_eq!(secret_env_name("TOKEN"), "ENGINE_BUILD_SECRET_TOKEN");
    }

    #[test]
    fn strategies_parse_by_name() {
        assert_eq!(Strategy::parse("railpack"), Some(Strategy::Railpack));
        assert_eq!(Strategy::parse("nixpacks"), None);
        assert_eq!(Strategy::Dockerfile.name(), "dockerfile");
    }
}
