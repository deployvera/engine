// SPDX-License-Identifier: AGPL-3.0-only
//! Docker Compose, driven as a process.
//!
//! A repository's Compose file is never run as it is. [`resolve`] has Compose read it **inside a
//! throwaway container** that has no network, no capabilities, no Docker socket and sees nothing
//! but a copy of the checkout, so `include`, `extends`, `env_file` and every other file reference
//! can read the repository and nothing else on this host (not the controller's files, not another
//! tenant's checkout). What comes out is the resolved model as JSON; the caller validates it
//! (`controller::compose_policy`) and writes its own file, which the functions below then run.

use crate::{Log, Tools, guard, run, run_io};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;
use tokio::sync::mpsc::unbounded_channel;

/// Where the sandbox sees the checkout.
pub const SANDBOX_ROOT: &str = "/p";

/// Compose's own project directory is the file's folder; the script runs from the checkout root.
const RESOLVE_SCRIPT: &str = r#"cd /p && tar -xf - && \
docker compose -p "$1" --env-file /dev/null -f "$2" config --format json >/tmp/out.json 2>/tmp/err.txt; \
code=$?; cat /tmp/err.txt >&2; [ "$code" -eq 0 ] || exit "$code"; cat /tmp/out.json"#;

/// Reads the Compose file of the checkout and returns the model Compose resolves from it.
/// `variables` are the values `${NAME}` may use (names already vetted by the caller); they reach
/// the sandbox through a private file, never a command line. The repository's own `.env` is not
/// read.
pub async fn resolve(
    checkout: &Path,
    file: &str,
    project: &str,
    variables: &[(String, String)],
    scratch: &Path,
    tools: &Tools,
    log: &Log,
) -> Result<Value, String> {
    let file = crate::clean_relative_path(file)?.ok_or("the Compose file path is empty")?;
    let tree = checkout.to_path_buf();
    tokio::task::spawn_blocking(move || guard::refuse_escaping_symlinks(&tree))
        .await
        .map_err(|error| error.to_string())??;
    guard::resolve_inside(checkout, &file, true)?;

    let env_file = scratch.join("interpolation.env");
    write_private(&env_file, &env_file_text(variables, log)).await?;

    let mut tar = Command::new("tar");
    tar.arg("-C")
        .arg(checkout)
        .args(["--exclude=./.git", "-cf", "-", "."])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut tar = tar.spawn().map_err(|error| format!("cannot start tar: {error}"))?;
    let stdin: Stdio = tar
        .stdout
        .take()
        .ok_or("no tar output")?
        .try_into()
        .map_err(|error| format!("tar output: {error}"))?;

    let mut docker = Command::new("docker");
    docker
        .args(["run", "--rm", "-i", "--network", "none", "--read-only", "--cap-drop", "ALL"])
        .args(["--security-opt", "no-new-privileges", "--pids-limit", "128", "--memory", "512m"])
        .args(["--user", "65534:65534", "-e", "HOME=/tmp"])
        .args(["--tmpfs", &format!("{SANDBOX_ROOT}:rw,size=256m,mode=1777")])
        .args(["--tmpfs", "/tmp:rw,size=64m,mode=1777"])
        .arg("--env-file")
        .arg(&env_file)
        .args(["--entrypoint", "sh", &tools.compose_image, "-c", RESOLVE_SCRIPT, "sh"])
        .args([project, &file]);
    let (out_tx, mut out_rx) = unbounded_channel::<String>();
    let ran = run_io(docker, "docker compose config", log, tools, &[], stdin, Some(&out_tx)).await;
    let archived = tar.wait().await;
    let _ = tokio::fs::remove_file(&env_file).await;
    drop(out_tx);
    ran?;
    if !archived.is_ok_and(|status| status.success()) {
        return Err("packing the checkout for the Compose sandbox failed".into());
    }
    let mut text = String::new();
    while let Ok(line) = out_rx.try_recv() {
        text.push_str(&line);
        text.push('\n');
    }
    serde_json::from_str(&text)
        .map_err(|error| format!("Compose printed an invalid model: {error}"))
}

/// Hash of a model, as hex. `serde_json` keeps object keys sorted, so equal models hash equally.
pub fn model_hash(model: &Value) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(model.to_string().as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `NAME=value` lines for `docker run --env-file`. A value with a line break cannot be expressed
/// there and is left out (and said so).
fn env_file_text(variables: &[(String, String)], log: &Log) -> String {
    let mut text = String::new();
    for (name, value) in variables {
        if value.contains(['\n', '\r', '\0']) {
            let _ = log.send(format!("{name} has a line break and is not used for ${{{name}}}"));
            continue;
        }
        text.push_str(&format!("{name}={value}\n"));
    }
    text
}

async fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let (path, text) = (path.to_path_buf(), text.to_owned());
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(text.as_bytes())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("cannot write the interpolation file: {error}"))
}

/// `docker compose -p <project> [-f <file>] <args>`. Without a file Compose finds the project's
/// containers by their labels, which is how a project whose release is gone is stopped and removed.
async fn compose(
    project: &str,
    file: Option<&Path>,
    args: &[&str],
    tools: &Tools,
    log: &Log,
) -> Result<(), String> {
    let mut command = Command::new("docker");
    command.args(["compose", "-p", project]);
    if let Some(file) = file {
        command.arg("-f").arg(file);
    }
    command.args(args);
    run(command, &format!("docker compose {}", args[0]), log, tools).await
}

/// Starts or updates the project in place and waits until its services are running (and healthy
/// where they define a health check), at most `wait_secs`.
pub async fn up(
    project: &str,
    file: &Path,
    wait_secs: u64,
    tools: &Tools,
    log: &Log,
) -> Result<(), String> {
    let wait = wait_secs.to_string();
    let args = ["up", "-d", "--wait", "--wait-timeout", &wait, "--remove-orphans", "--no-build"];
    compose(project, Some(file), &args, tools, log).await
}

pub async fn stop(project: &str, tools: &Tools, log: &Log) -> Result<(), String> {
    compose(project, None, &["stop"], tools, log).await
}

pub async fn start(project: &str, tools: &Tools, log: &Log) -> Result<(), String> {
    compose(project, None, &["start"], tools, log).await
}

/// Removes the project's containers and networks; its named volumes only with `volumes`.
pub async fn down(project: &str, volumes: bool, tools: &Tools, log: &Log) -> Result<(), String> {
    let mut args = vec!["down", "--remove-orphans", "--timeout", "10"];
    if volumes {
        args.push("--volumes");
    }
    compose(project, None, &args, tools, log).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_with_line_breaks_are_left_out_of_the_env_file() {
        let (log, mut lines) = unbounded_channel();
        let text = env_file_text(
            &[("A".into(), "1".into()), ("B".into(), "x\ny".into()), ("C".into(), "$z".into())],
            &log,
        );
        assert_eq!(text, "A=1\nC=$z\n");
        assert!(lines.try_recv().unwrap().starts_with("B has a line break"));
    }
}
