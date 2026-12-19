// SPDX-License-Identifier: AGPL-3.0-only
//! Needs `git`; the image builds need Docker (`DOCKER_TESTS=1`) and, for Railpack, the
//! `railpack` binary (`RAILPACK_TESTS=1`). CI sets all of them.

use builder::{Build, Strategy, Tools, build, fetch_git};
use std::path::Path;
use std::process::Command;
use tokio::sync::mpsc::unbounded_channel;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// A repository with the given files, committed on branch `main`.
fn repository(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in files {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "initial"]);
    dir
}

fn local_tools() -> Tools {
    Tools { allow_local_sources: true, ..Tools::default() }
}

async fn fetch(repo: &Path, git_ref: Option<&str>, dest: &Path) -> Result<String, String> {
    let (log, _lines) = unbounded_channel();
    let url = format!("file://{}", repo.display());
    fetch_git(&url, git_ref, dest, &local_tools(), &log).await
}

fn enabled(variable: &str) -> bool {
    let on = std::env::var(variable).is_ok();
    if !on {
        eprintln!("{variable} not set, skipped");
    }
    on
}

fn remove_image(tag: &str) {
    let _ = Command::new("docker").args(["rmi", "--force", tag]).status();
}

#[tokio::test]
async fn fetches_the_default_branch_and_a_named_branch() {
    let repo = repository(&[("Dockerfile", "FROM scratch\n")]);
    let default = tempfile::tempdir().unwrap();
    let commit = fetch(repo.path(), None, default.path()).await.unwrap();
    assert_eq!(commit.len(), 40);
    assert!(default.path().join("Dockerfile").is_file());

    let named = tempfile::tempdir().unwrap();
    assert_eq!(fetch(repo.path(), Some("main"), named.path()).await.unwrap(), commit);
}

#[tokio::test]
async fn a_missing_branch_is_an_error_and_remote_urls_need_a_network_protocol() {
    let repo = repository(&[("a.txt", "a")]);
    let dest = tempfile::tempdir().unwrap();
    assert!(fetch(repo.path(), Some("nope"), dest.path()).await.is_err());

    let (log, _lines) = unbounded_channel();
    let refused = fetch_git("file:///etc", None, dest.path(), &Tools::default(), &log).await;
    assert!(refused.unwrap_err().contains("must start with"));
}

#[tokio::test]
async fn builds_a_dockerfile_into_a_local_image() {
    if !enabled("DOCKER_TESTS") {
        return;
    }
    let repo = repository(&[("Dockerfile", "FROM busybox\nCMD [\"true\"]\n")]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/dockerfile-build:1";
    let (log, mut lines) = unbounded_channel();
    let request = Build { context: source.path(), tag, strategy: None, scratch: scratch.path() };
    let used = build(&request, &Tools::default(), &log).await.unwrap();
    assert_eq!(used, Strategy::Dockerfile);

    let inspect = Command::new("docker").args(["image", "inspect", tag]).output().unwrap();
    assert!(inspect.status.success());
    remove_image(tag);
    assert_eq!(lines.recv().await.unwrap(), "build strategy: dockerfile");
}

#[tokio::test]
async fn a_failing_dockerfile_build_reports_an_error() {
    if !enabled("DOCKER_TESTS") {
        return;
    }
    let repo = repository(&[("Dockerfile", "FROM busybox\nRUN exit 3\n")]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let (log, _lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag: "engine-test/failing-build:1",
        strategy: None,
        scratch: scratch.path(),
    };
    let error = build(&request, &Tools::default(), &log).await.unwrap_err();
    assert!(error.contains("docker build failed"), "{error}");
}

#[tokio::test]
async fn builds_a_node_app_without_a_dockerfile_through_railpack() {
    if !enabled("RAILPACK_TESTS") {
        return;
    }
    let server = "require('http').createServer((_, res) => res.end('ok')).listen(process.env.PORT || 3000);\n";
    let package =
        "{\"name\":\"app\",\"version\":\"1.0.0\",\"scripts\":{\"start\":\"node server.js\"}}\n";
    let repo = repository(&[("package.json", package), ("server.js", server)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/railpack-build:1";
    let (log, _lines) = unbounded_channel();
    let request = Build { context: source.path(), tag, strategy: None, scratch: scratch.path() };
    let used = build(&request, &Tools::default(), &log).await.unwrap();
    assert_eq!(used, Strategy::Railpack);

    let inspect = Command::new("docker").args(["image", "inspect", tag]).output().unwrap();
    assert!(inspect.status.success());
    remove_image(tag);
}
