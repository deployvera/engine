// SPDX-License-Identifier: FSL-1.1-ALv2
//! Short questions to a git server, for the console: does the stored access work and which branches
//! are there ([`ls_remote`]), and which key does an ssh server show ([`host_key`]). What git and
//! ssh print is only sorted into a [`RemoteError`], never handed on.

use crate::{Log, Remote, Tools, guard, run_io, ssh, validate_git_url, validate_ref};
use contract::git::{Credential, Kind};
use std::process::Stdio;
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

const TIMEOUT: Duration = Duration::from_secs(20);
/// About 6000 branches. Every line is held until git ends.
const OUTPUT_LIMIT: u64 = 512 << 10;
/// What git may allocate for one question, in KiB and for each of its processes (two at most hold
/// the server's list). It runs inside the memory limit of `engine-api`, and it keeps every branch,
/// tag and pull request the server names, however many a hostile one invents. The small stack is
/// for curl's resolver thread, whose stack counts.
const LIMITS: &str = "ulimit -s 1024 && ulimit -d 16384 && exec \"$@\"";
/// Branches returned; a longer list is cut.
pub const MAX_BRANCHES: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteError {
    /// Wrong or missing access, or no such repository: the forges do not say which.
    Denied,
    /// An ssh address, and no deploy key for it.
    NoKey,
    /// The ssh server has no confirmed key, or showed another one.
    HostKey,
    /// No answer: the name, the port or the network.
    Unreachable,
    Timeout,
    /// Refused here, before anything was sent; the text says why.
    Refused(String),
    Other,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Branches {
    pub default: Option<String>,
    pub names: Vec<String>,
}

/// `host:port` of a repository address in lower case, the form stored access is bound to.
pub fn repository_host(url: &str) -> Option<String> {
    guard::host_and_port(url).map(|(host, port)| format!("{}:{port}", host.to_ascii_lowercase()))
}

fn quick(tools: &Tools) -> Tools {
    Tools { timeout: TIMEOUT, output_limit: OUTPUT_LIMIT, ..tools.clone() }
}

/// The branches of a repository, read with the access the next build will use.
pub async fn ls_remote(
    url: &str,
    access: Option<&Credential>,
    tools: &Tools,
) -> Result<Branches, RemoteError> {
    match access {
        None if Kind::of_url(url) == Kind::Ssh => return Err(RemoteError::NoKey),
        Some(Credential::Ssh { host_keys, .. }) if host_keys.is_empty() => {
            return Err(RemoteError::HostKey);
        }
        _ => {}
    }
    let remote =
        Remote::open(url, access, tools.allow_local_sources).await.map_err(RemoteError::Refused)?;
    let mut command = remote.git(&["ls-remote", "--symref", "--", url, "HEAD", "refs/heads/*"]);
    // Not in a repository: git would read the configuration of the one it starts in.
    command.env("LC_ALL", "C").current_dir("/");
    let (out, mut lines) = unbounded_channel();
    let (err, mut errors) = unbounded_channel();
    let done = run(command, "git ls-remote", tools, &err, &out).await;
    drop((out, err));
    if let Err(error) = done {
        return Err(sort_error(&error, &drain(&mut errors)));
    }
    Ok(parse(&drain(&mut lines)))
}

/// The key the ssh server of `url` shows, as `type base64`, for a person to compare and confirm.
pub async fn host_key(url: &str, tools: &Tools) -> Result<String, RemoteError> {
    validate_git_url(url, tools.allow_local_sources).map_err(RemoteError::Refused)?;
    let target = url.strip_prefix("ssh://").and_then(|rest| rest.split('/').next());
    let (Some(target), Some((host, port))) = (target, guard::host_and_port(url)) else {
        return Err(RemoteError::Refused("only ssh:// addresses have a host key".into()));
    };
    let user = target.split('@').next().unwrap_or("git");
    let addresses = guard::checked_addresses(url, tools.allow_local_sources)
        .await
        .map_err(RemoteError::Refused)?;
    let session = ssh::Session::new(&ssh::Purpose::ReadHostKey, addresses.first().copied())
        .map_err(RemoteError::Refused)?;
    let (out, _lines) = unbounded_channel();
    let (err, mut errors) = unbounded_channel();
    // It always ends in an error: no key is offered. Only the key it wrote down counts.
    let done = run(session.probe(&format!("{user}@{host}"), port), "ssh", tools, &err, &out).await;
    drop(err);
    match session.seen_host_key().filter(|key| contract::git::valid_host_key(key)) {
        Some(key) => Ok(key),
        None => Err(match sort_error(&done.err().unwrap_or_default(), &drain(&mut errors)) {
            RemoteError::Timeout => RemoteError::Timeout,
            _ => RemoteError::Unreachable,
        }),
    }
}

async fn run(
    command: tokio::process::Command,
    program: &str,
    tools: &Tools,
    err: &Log,
    out: &Log,
) -> Result<(), String> {
    let command = limited(&command);
    run_io(command, program, err, &quick(tools), &[], Stdio::null(), Some(out)).await
}

/// `command` under [`LIMITS`]. The shell gets it as arguments, so it reads none of it as a script.
fn limited(command: &tokio::process::Command) -> tokio::process::Command {
    let inner = command.as_std();
    let mut outer = tokio::process::Command::new("sh");
    outer.args(["-c", LIMITS, "sh"]).arg(inner.get_program()).args(inner.get_args());
    for (key, value) in inner.get_envs() {
        match value {
            Some(value) => outer.env(key, value),
            None => outer.env_remove(key),
        };
    }
    if let Some(dir) = inner.get_current_dir() {
        outer.current_dir(dir);
    }
    outer
}

fn drain(lines: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<String> {
    std::iter::from_fn(|| lines.try_recv().ok()).collect()
}

fn sort_error(error: &str, printed: &[String]) -> RemoteError {
    if error.contains("timed out") {
        return RemoteError::Timeout;
    }
    let said =
        |parts: &[&str]| printed.iter().any(|line| parts.iter().any(|part| line.contains(part)));
    if said(&["Host key verification failed", "host key is known"]) {
        RemoteError::HostKey
    } else if said(&["ould not resolve", "refused", "timed out", "unreachable", "onnect to"]) {
        RemoteError::Unreachable
    } else if said(&[
        "Permission denied",
        "Authentication failed",
        "could not read Username",
        "not found",
        "does not exist",
        "does not appear to be a git repository",
        "returned error: 40",
        "Could not read from remote repository",
    ]) {
        RemoteError::Denied
    } else {
        RemoteError::Other
    }
}

/// `ref: refs/heads/main<TAB>HEAD`, then `<commit><TAB>refs/heads/<name>` lines. A branch whose
/// name the engine would refuse to build is left out.
fn parse(lines: &[String]) -> Branches {
    let head = |name: &str| name.strip_prefix("refs/heads/").map(str::to_owned);
    let mut found = Branches::default();
    for (left, right) in lines.iter().filter_map(|line| line.split_once('\t')) {
        if let ("HEAD", Some(target)) = (right, left.strip_prefix("ref: ")) {
            found.default = head(target);
        } else if let Some(name) = head(right).filter(|name| validate_ref(name).is_ok()) {
            found.names.push(name);
        }
    }
    found.names.truncate(MAX_BRANCHES);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn branches_are_read_and_unusable_names_left_out() {
        let text = "ref: refs/heads/main\tHEAD\nabc\tHEAD\nabc\trefs/heads/main\n\
                    def\trefs/heads/feat/x\nabc\trefs/heads/$(id)\nabc\trefs/tags/v1";
        let found = parse(&lines(text));
        assert_eq!(found.default.as_deref(), Some("main"));
        assert_eq!(found.names, ["main", "feat/x"]);
        let many: Vec<String> = (0..600).map(|n| format!("a\trefs/heads/b{n}")).collect();
        assert_eq!(parse(&many).names.len(), MAX_BRANCHES);
    }

    /// macOS has no limit of this kind, and the engine does not run there.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn a_question_cannot_use_up_the_memory_of_the_api() {
        let ask = async |megabytes: u32| {
            let (log, mut lines) = unbounded_channel();
            let mut command = tokio::process::Command::new("perl");
            let script =
                format!("my $x = 'a' x ({megabytes} << 20); print \"$ENV{{WHO}} $ARGV[0]\\n\"");
            command.args(["-e", &script, "$(id); a b"]).env("WHO", "me");
            let done = run(command, "perl", &Tools::default(), &log, &log).await;
            (done.is_ok(), drain(&mut lines))
        };
        assert_eq!(ask(4).await, (true, vec!["me $(id); a b".to_owned()]));
        assert!(!ask(32).await.0);
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn an_ordinary_repository_fits_into_the_limits() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let done = std::process::Command::new("git")
                .args([&me[..], args].concat())
                .current_dir(dir.path())
                .status();
            assert!(done.unwrap().success());
        };
        git(&["init", "--quiet", "-b", "main"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "one"]);
        for n in 0..50 {
            git(&["branch", &format!("b{n}")]);
        }
        let tools = Tools { allow_local_sources: true, ..Tools::default() };
        let url = format!("file://{}", dir.path().display());
        let found = ls_remote(&url, None, &tools).await.unwrap();
        assert_eq!((found.default.as_deref(), found.names.len()), (Some("main"), 51));
    }

    #[test]
    fn what_git_prints_becomes_a_kind_of_error() {
        let failed = "git ls-remote failed: exit status: 128";
        for (text, expected) in [
            (
                "Host key verification failed.\nfatal: Could not read from remote repository.",
                RemoteError::HostKey,
            ),
            (
                "git@h: Permission denied (publickey).\nfatal: Could not read from remote repository.",
                RemoteError::Denied,
            ),
            ("ssh: connect to host h port 22: Connection refused", RemoteError::Unreachable),
            (
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
                RemoteError::Denied,
            ),
            ("remote: Repository not found.", RemoteError::Denied),
            ("something else", RemoteError::Other),
        ] {
            assert_eq!(sort_error(failed, &lines(text)), expected, "{text}");
        }
        assert_eq!(sort_error("ssh timed out after 20 s", &[]), RemoteError::Timeout);
    }

    #[test]
    fn a_repository_host_carries_its_port() {
        let host = |url| repository_host(url).unwrap();
        assert_eq!(host("https://GitHub.com/a/b"), "github.com:443");
        assert_eq!(host("ssh://git@git.example.com:2222/a"), "git.example.com:2222");
        assert_eq!(repository_host("file:///srv/x"), None);
    }

    #[tokio::test]
    async fn private_addresses_and_missing_access_are_refused_before_anything_is_sent() {
        let tools = Tools::default();
        let key =
            Credential::Ssh { private_key: "x".into(), host_keys: vec!["ssh-ed25519 AAAA".into()] };
        let refused = |result: Result<Branches, RemoteError>| match result {
            Err(RemoteError::Refused(why)) => why,
            other => panic!("{other:?}"),
        };
        for url in
            ["ssh://git@127.0.0.1/a.git", "ssh://git@[::1]/a.git", "ssh://git@10.0.1.1:2222/a"]
        {
            let why = refused(ls_remote(url, Some(&key), &tools).await);
            assert!(why.contains("private"), "{url}: {why}");
            assert!(matches!(host_key(url, &tools).await, Err(RemoteError::Refused(_))), "{url}");
        }
        let url = "ssh://git@1.1.1.1/a.git";
        assert_eq!(ls_remote(url, None, &tools).await, Err(RemoteError::NoKey));
        let unconfirmed = Credential::Ssh { private_key: "x".into(), host_keys: Vec::new() };
        assert_eq!(ls_remote(url, Some(&unconfirmed), &tools).await, Err(RemoteError::HostKey));
        let token = Credential::Token("t0ken-value".into());
        assert!(refused(ls_remote(url, Some(&token), &tools).await).contains("https"));
        assert!(refused(ls_remote("https://1.1.1.1/a", Some(&key), &tools).await).contains("ssh"));
    }
}
