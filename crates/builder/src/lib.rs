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
    /// Accept `file://` repositories; for tests and local trials only.
    pub allow_local_sources: bool,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            railpack_bin: "railpack".into(),
            railpack_frontend: DEFAULT_RAILPACK_FRONTEND.into(),
            timeout: Duration::from_secs(20 * 60),
            allow_local_sources: false,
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

async fn pump(reader: impl AsyncRead + Unpin, log: Log) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let _ = log.send(line);
    }
}

/// Runs a program to completion, streaming its output to `log`.
async fn run(
    mut command: Command,
    program: &str,
    log: &Log,
    timeout: Duration,
) -> Result<(), String> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| format!("cannot start {program}: {error}"))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let finished = tokio::time::timeout(timeout, async {
        let (_, _, status) =
            tokio::join!(pump(stdout, log.clone()), pump(stderr, log.clone()), child.wait());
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
}

/// Builds the image and returns the strategy that was used.
pub async fn build(request: &Build<'_>, tools: &Tools, log: &Log) -> Result<Strategy, String> {
    let strategy = request.strategy.unwrap_or_else(|| detect(request.context));
    let _ = log.send(format!("build strategy: {}", strategy.name()));
    let context = request.context.to_str().ok_or("source directory is not valid UTF-8")?;
    match strategy {
        Strategy::Dockerfile => {
            let mut docker = Command::new("docker");
            docker
                .args(["build", "--progress=plain", "-t", request.tag, context])
                .env("DOCKER_BUILDKIT", "1");
            run(docker, "docker build", log, tools.timeout).await?;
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
    run(prepare, "railpack prepare", log, tools.timeout).await?;

    // The plan names the secrets its steps may mount; build-time secrets are not supported yet,
    // so each one is mounted empty (Railpack's own integration tests do the same).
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
    buildx
        .args(["buildx", "build", "--progress=plain", "--load", "-t", request.tag, "-f", plan_arg])
        .arg("--build-arg")
        .arg(format!("BUILDKIT_SYNTAX={}", tools.railpack_frontend));
    for id in
        secret_ids.iter().filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        buildx.arg("--secret").arg(format!("id={id},src={secret_src}"));
    }
    buildx.arg(context);
    run(buildx, "docker buildx build", log, tools.timeout).await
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
    fn strategies_parse_by_name() {
        assert_eq!(Strategy::parse("railpack"), Some(Strategy::Railpack));
        assert_eq!(Strategy::parse("nixpacks"), None);
        assert_eq!(Strategy::Dockerfile.name(), "dockerfile");
    }
}
