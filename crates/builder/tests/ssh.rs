// SPDX-License-Identifier: FSL-1.1-ALv2
//! A clone over ssh with a deploy key against a real `sshd` on a free loopback port. Skipped where
//! `git`'s host has no `sshd`.

use builder::{RemoteError, Tools, fetch_git_with_access, host_key, ls_remote};
use contract::git::Credential;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use tokio::sync::mpsc::unbounded_channel;

struct Server {
    dir: tempfile::TempDir,
    child: Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run(program: &str, args: &[&str], dir: &Path) -> String {
    let output = Command::new(program).args(args).current_dir(dir).output().unwrap();
    assert!(output.status.success(), "{program}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn public_key(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    text.split(' ').take(2).collect::<Vec<_>>().join(" ").trim().to_owned()
}

fn start() -> Option<Server> {
    let sshd = ["/usr/sbin/sshd", "/usr/local/sbin/sshd"].map(PathBuf::from);
    let Some(sshd) = sshd.into_iter().find(|path| path.is_file()) else {
        eprintln!("no sshd, skipped");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    for name in ["host", "client", "stranger"] {
        run("ssh-keygen", &["-q", "-t", "ed25519", "-N", "", "-f", name], path);
    }
    std::fs::copy(path.join("client.pub"), path.join("authorized")).unwrap();
    std::fs::create_dir(path.join("repo")).unwrap();
    let repo = path.join("repo");
    std::fs::write(repo.join("a.txt"), "a").unwrap();
    run("git", &["init", "--quiet", "-b", "main"], &repo);
    run("git", &["add", "."], &repo);
    let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    run("git", &[&me[..], &["commit", "--quiet", "-m", "one"]].concat(), &repo);
    run("git", &["branch", "feat/x"], &repo);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(
        path.join("sshd_config"),
        format!(
            "ListenAddress 127.0.0.1:{port}\nHostKey {0}/host\nAuthorizedKeysFile {0}/authorized\n\
             StrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n\
             PidFile none\n",
            path.display()
        ),
    )
    .unwrap();
    let child = Command::new(sshd)
        .args(["-D", "-e", "-f"])
        .arg(path.join("sshd_config"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..50 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let user = run("id", &["-un"], path);
    let url = format!("ssh://{user}@127.0.0.1:{port}{}", repo.display());
    Some(Server { dir, child, url })
}

#[tokio::test]
async fn a_deploy_key_clones_from_the_confirmed_server_and_nothing_else() {
    let Some(server) = start() else { return };
    let path = server.dir.path();
    let tools = Tools { allow_local_sources: true, ..Tools::default() };
    let shown = host_key(&server.url, &tools).await.unwrap();
    assert_eq!(shown, public_key(&path.join("host.pub")));

    let access = |key: &str, host: &str| Credential::Ssh {
        private_key: std::fs::read_to_string(path.join(key)).unwrap(),
        host_keys: vec![host.to_owned()],
    };
    let good = access("client", &shown);
    let found = ls_remote(&server.url, Some(&good), &tools).await.unwrap();
    assert_eq!(found.default.as_deref(), Some("main"));
    assert_eq!(found.names, ["feat/x", "main"]);

    let (log, mut lines) = unbounded_channel();
    let commit = run("git", &["rev-parse", "HEAD"], &path.join("repo"));
    for git_ref in [None, Some("feat/x"), Some(commit.as_str())] {
        let dest = tempfile::tempdir().unwrap();
        let cloned =
            fetch_git_with_access(&server.url, git_ref, dest.path(), Some(&good), &tools, &log)
                .await
                .unwrap();
        assert_eq!(cloned, commit);
        assert!(dest.path().join("a.txt").is_file());
        let config = std::fs::read_to_string(dest.path().join(".git/config")).unwrap();
        assert!(!config.contains("PRIVATE") && !config.contains("ssh -F"), "{config}");
    }
    drop(log);
    while let Some(line) = lines.recv().await {
        assert!(!line.contains("PRIVATE KEY"), "{line}");
    }

    let stranger = access("stranger", &shown);
    assert_eq!(ls_remote(&server.url, Some(&stranger), &tools).await, Err(RemoteError::Denied));
    let impostor = access("client", &public_key(&path.join("stranger.pub")));
    assert_eq!(ls_remote(&server.url, Some(&impostor), &tools).await, Err(RemoteError::HostKey));
}
