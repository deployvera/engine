// SPDX-License-Identifier: FSL-1.1-ALv2
//! `git` over ssh with a deploy key: every setting comes from a configuration file this module
//! writes (`ssh -F` ignores the user's and the system's), into a directory only this process may
//! enter. The key is a file there for as long as git runs; no command line or variable holds it.

use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use tempfile::TempDir;
use tokio::process::Command;

const CONFIG_ENV: &str = "ENGINE_SSH_CONFIG";
/// The name the pinned host keys are stored under, whatever the server is called.
const ALIAS: &str = "engine-git-host";
/// Followed by the id of the process that made the directory.
const DIR_PREFIX: &str = "engine-ssh-";

/// Removes the key directories that a killed engine process left behind. Call it at start.
pub fn sweep_leftovers() {
    sweep(&std::env::temp_dir());
}

/// A directory goes when it is ours by name and owner and its process is gone. Another daemon may
/// share the temporary directory, and the key it uses right now must stay. Our own process id can
/// only be a leftover: nothing was made yet.
fn sweep(dir: &Path) {
    let Ok(me) = std::fs::metadata("/proc/self") else { return }; // not Linux: cannot tell
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|name| name.strip_prefix(DIR_PREFIX)?.split('-').next());
        let Some(pid) = pid.and_then(|pid| pid.parse::<u32>().ok()) else { continue };
        // Not followed when it is a link.
        let ours = entry.metadata().is_ok_and(|found| found.is_dir() && found.uid() == me.uid());
        let alive = pid != std::process::id() && Path::new(&format!("/proc/{pid}")).exists();
        if ours
            && !alive
            && let Err(error) = std::fs::remove_dir_all(entry.path())
        {
            eprintln!("cannot remove the leftover {}: {error}", entry.path().display());
        }
    }
}

/// Splits `ssh://user@host[:port]/path` and refuses everything that ssh, git or the remote shell
/// could read as something else. The host itself is checked by `guard::host_and_port`.
pub(crate) fn check_url(url: &str) -> Result<(), String> {
    let refuse = || {
        "an ssh repository must look like ssh://git@host/owner/repository.git, without a password"
            .to_owned()
    };
    let rest = url.strip_prefix("ssh://").ok_or_else(refuse)?;
    let (authority, path) = rest.split_once('/').ok_or_else(refuse)?;
    let (user, host) = authority.split_once('@').ok_or_else(refuse)?;
    let word = |text: &str, extra: &str| {
        !text.is_empty()
            && !text.starts_with('-')
            && text.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    let path_ok = word(path, "._-/~+") && path.split('/').all(|part| part != "..");
    if word(user, "._-") && !host.contains('@') && path_ok { Ok(()) } else { Err(refuse()) }
}

/// `git@host:owner/repo.git` as git's documentation calls the short form, rewritten to `ssh://`.
/// Anything else comes back as it is.
pub fn normalize_git_url(url: &str) -> String {
    if url.contains("://") {
        return url.to_owned();
    }
    match url.split_once(':') {
        Some((login, path)) if login.contains('@') && !login.contains('/') => {
            format!("ssh://{login}/{}", path.trim_start_matches('/'))
        }
        _ => url.to_owned(),
    }
}

pub(crate) struct Session {
    dir: TempDir,
}

/// What ssh may do. `None` for the key: only read the server's host key and stop.
pub(crate) enum Purpose<'a> {
    Fetch { private_key: &'a str, host_keys: &'a [String] },
    ReadHostKey,
}

impl Session {
    /// `address` is the checked address of the host; `None` lets ssh resolve the name (local
    /// trials only).
    pub(crate) fn new(purpose: &Purpose<'_>, address: Option<IpAddr>) -> Result<Self, String> {
        let text = |error: std::io::Error| format!("cannot prepare the ssh key: {error}");
        let dir = tempfile::Builder::new()
            .prefix(&format!("{DIR_PREFIX}{}-", std::process::id()))
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(text)?;
        let write = |name: &str, content: &str| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.path().join(name))
                .and_then(|mut file| file.write_all(content.as_bytes()))
                .map_err(text)
        };
        let known = match purpose {
            Purpose::Fetch { private_key, host_keys } => {
                write("key", private_key)?;
                host_keys.iter().map(|key| format!("{ALIAS} {key}\n")).collect()
            }
            Purpose::ReadHostKey => String::new(),
        };
        write("known_hosts", &known)?;
        let path = dir.path().to_str().ok_or("the temporary directory is not valid UTF-8")?;
        write("config", &config(purpose, path, address))?;
        Ok(Self { dir })
    }

    /// Makes `git` use this session. The path travels in a variable, so nothing needs quoting.
    pub(crate) fn apply(&self, command: &mut Command) {
        command
            .env(CONFIG_ENV, self.dir.path().join("config"))
            .env("GIT_SSH_COMMAND", format!("ssh -F \"${CONFIG_ENV}\""))
            .env("GIT_SSH_VARIANT", "ssh");
    }

    /// An `ssh` that only reads the host key: no key is offered, so the login fails.
    pub(crate) fn probe(&self, login: &str, port: u16) -> Command {
        let mut command = Command::new("ssh");
        command.arg("-F").arg(self.dir.path().join("config")).args([
            "-p",
            &port.to_string(),
            "-T",
            "--",
            login,
            "true",
        ]);
        command
    }

    /// The key the server showed to [`Session::probe`], as `type base64`.
    pub(crate) fn seen_host_key(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.dir.path().join("known_hosts")).ok()?;
        text.lines().find_map(|line| line.strip_prefix(ALIAS)).map(|key| key.trim().to_owned())
    }
}

/// `dir` is quoted: a temporary directory may hold a space, and never a quote we would write.
fn config(purpose: &Purpose<'_>, dir: &str, address: Option<IpAddr>) -> String {
    let pinned = address.map(|address| format!("HostName {address}\n")).unwrap_or_default();
    let (identity, check) = match purpose {
        Purpose::Fetch { .. } => {
            (format!("IdentityFile \"{dir}/key\"\nPreferredAuthentications publickey\n"), "yes")
        }
        Purpose::ReadHostKey => {
            ("IdentityFile none\nPreferredAuthentications none\n".to_owned(), "accept-new")
        }
    };
    format!(
        "Host *\n{pinned}{identity}HostKeyAlias {ALIAS}\nStrictHostKeyChecking {check}\n\
         UserKnownHostsFile \"{dir}/known_hosts\"\nGlobalKnownHostsFile /dev/null\n\
         HashKnownHosts no\nUpdateHostKeys no\nIdentitiesOnly yes\nIdentityAgent none\n\
         BatchMode yes\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n\
         ProxyCommand none\nProxyJump none\nControlMaster no\nControlPath none\n\
         ForwardAgent no\nForwardX11 no\nClearAllForwardings yes\nPermitLocalCommand no\n\
         ConnectTimeout 15\nLogLevel ERROR\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn key_directories_of_dead_processes_are_removed_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let mut running = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let make = |name: String| {
            std::fs::create_dir(dir.path().join(&name)).unwrap();
            std::fs::write(dir.path().join(&name).join("key"), "KEY").unwrap();
            name
        };
        let dead = make(format!("engine-ssh-{}-a1", gone.id()));
        let own = make(format!("engine-ssh-{}-a2", std::process::id()));
        let live = make(format!("engine-ssh-{}-a3", running.id()));
        let other = make(format!("other-ssh-{}-a4", gone.id()));
        let odd = make("engine-ssh-notes".into());
        let foreign = make(format!("engine-ssh-{}-a5", gone.id()));
        // Only root can give a directory away; elsewhere it is one more leftover.
        let given = std::os::unix::fs::chown(dir.path().join(&foreign), Some(12345), None).is_ok();
        let link = format!("engine-ssh-{}-a6", gone.id());
        std::os::unix::fs::symlink(dir.path().join(&other), dir.path().join(&link)).unwrap();

        sweep(dir.path());
        running.kill().unwrap();
        running.wait().unwrap();
        let there = |name: &str| dir.path().join(name).join("key").exists();
        assert!(!there(&dead) && !there(&own));
        assert!(there(&live) && there(&other) && there(&odd) && there(&link));
        assert_eq!(there(&foreign), given);
        // What the sweep looks for is what a session makes.
        let session = Session::new(&Purpose::ReadHostKey, None).unwrap();
        let name = session.dir.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(&format!("engine-ssh-{}-", std::process::id())));
    }

    #[test]
    fn only_plain_ssh_addresses_pass() {
        for good in [
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@git.example.com:2222/~user/repo-1.git",
            "ssh://deploy_1@10.0.0.1/srv/repo",
        ] {
            assert_eq!(check_url(good), Ok(()), "{good}");
        }
        for bad in [
            "ssh://github.com/owner/repo.git",
            "ssh://git:pw@github.com/owner/repo.git",
            "ssh://-oProxyCommand=id@github.com/a",
            "ssh://git@-oProxyCommand=id/a@b",
            "ssh://git@x@github.com/a",
            "ssh://git@github.com",
            "ssh://git@github.com/",
            "ssh://git@github.com/-a",
            "ssh://git@github.com/a/../b",
            "ssh://git@github.com/a;id",
            "ssh://git@github.com/a'b",
            "ssh://git@github.com/a b",
            "ssh://git@github.com/a\nHostName evil",
            "ssh://git@github.com/$(id)",
            "ssh://git%0a@github.com/a",
        ] {
            assert!(check_url(bad).is_err() || crate::guard::host_and_port(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_short_form_becomes_an_ssh_address() {
        assert_eq!(normalize_git_url("git@github.com:o/r.git"), "ssh://git@github.com/o/r.git");
        assert_eq!(normalize_git_url("git@h.example:/srv/r"), "ssh://git@h.example/srv/r");
        for same in
            ["https://github.com/o/r.git", "/srv/git@x:y", "github.com:o/r", "ext::sh -c id"]
        {
            assert_eq!(normalize_git_url(same), same);
        }
    }

    #[test]
    fn the_configuration_allows_one_key_one_server_and_no_command() {
        let host_keys = ["ssh-ed25519 AAAA".to_owned()];
        let fetch = Purpose::Fetch { private_key: "KEY-MATERIAL", host_keys: &host_keys };
        let session = Session::new(&fetch, Some("192.0.2.7".parse().unwrap())).unwrap();
        let read = |name: &str| std::fs::read_to_string(session.dir.path().join(name)).unwrap();
        let text = read("config");
        for line in [
            "HostName 192.0.2.7",
            "StrictHostKeyChecking yes",
            "GlobalKnownHostsFile /dev/null",
            "IdentitiesOnly yes",
            "IdentityAgent none",
            "BatchMode yes",
            "ProxyCommand none",
            "ProxyJump none",
            "PermitLocalCommand no",
            "ForwardAgent no",
            "UpdateHostKeys no",
        ] {
            assert!(text.lines().any(|found| found == line), "{line} in {text}");
        }
        assert!(!text.contains("KEY-MATERIAL"));
        assert_eq!(read("known_hosts"), format!("{ALIAS} ssh-ed25519 AAAA\n"));
        assert_eq!(read("key"), "KEY-MATERIAL");
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(session.dir.path()), 0o700);
        assert_eq!(mode(&session.dir.path().join("key")), 0o600);

        let mut command = Command::new("git");
        session.apply(&mut command);
        let shown = format!("{command:?}");
        assert!(!shown.contains("KEY-MATERIAL") && shown.contains("GIT_SSH_COMMAND"), "{shown}");
        let path = session.dir.path().to_owned();
        drop(session);
        assert!(!path.exists(), "the key is gone with the session");
    }
}
