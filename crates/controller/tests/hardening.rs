// SPDX-License-Identifier: FSL-1.1-ALv2
//! What a managed container is allowed to do (`DOCKER_TESTS` set; CI sets it): dropped
//! capabilities, no new privileges, the default seccomp filter, memory and process limits, bounded
//! logs, no traffic between containers, a read-only root, and image cleanup.

use controller::runtime::{ContainerSpec, DockerRuntime, Runtime};
use std::collections::HashSet;
use std::io::Write;
use std::process::{Command, Stdio};

const IMAGE: &str = "engine-test/harden:1";
const DOCKERFILE: &str = "FROM busybox\nRUN mkdir /www && echo hello > /www/index.html\n\
    CMD [\"sh\", \"-c\", \"exec httpd -f -p $PORT -h /www\"]\n";

fn docker(args: &[&str]) -> (bool, String) {
    let output = Command::new("docker").args(args).output().unwrap();
    (output.status.success(), String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn build_image() {
    let mut child = Command::new("docker")
        .args(["build", "-q", "-t", IMAGE, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(DOCKERFILE.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
}

fn spec(name: &str, read_only: bool, user: Option<&str>) -> ContainerSpec {
    ContainerSpec {
        name: format!("engine-{name}-r1"),
        image: IMAGE.into(),
        workload: name.into(),
        uid: name.into(),
        release: 1,
        container_port: 8080,
        env: vec![("PORT".into(), "8080".into())],
        memory_bytes: None,
        nano_cpus: None,
        read_only,
        user: user.map(str::to_owned),
        volumes: vec![],
        command: None,
        entrypoint: None,
        shm_bytes: None,
        publish: true,
        publish_at: None,
        networks: Vec::new(),
        cgroup_parent: None,
    }
}

fn inspect(id: &str, template: &str) -> String {
    docker(&["inspect", "-f", template, id]).1
}

/// `spec.start_command`: the image's entrypoint and command are both replaced.
#[tokio::test]
async fn an_entrypoint_replaces_the_images_command() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    build_image();
    let runtime = DockerRuntime::connect().unwrap();
    let mut wanted = spec("harden-start", false, None);
    let command = "echo 'a  b' \"$(echo c)\"; exec sleep 60";
    wanted.entrypoint = Some(vec!["/bin/sh".into(), "-c".into(), command.into()]);
    let instance = runtime.start(&wanted).await.unwrap();
    let cmd = inspect(&instance.id, "{{len .Config.Cmd}}");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let (_, logs) = docker(&["logs", &instance.id]);
    runtime.stop(&instance.id, std::time::Duration::ZERO).await.unwrap();
    assert_eq!(cmd, "0");
    assert!(logs.contains("a  b c"), "{logs}");
}

#[tokio::test]
async fn containers_start_locked_down_and_cannot_reach_each_other() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    build_image();
    let runtime = DockerRuntime::connect().unwrap();
    let a = runtime.start(&spec("harden-a", false, None)).await.unwrap();
    let b = runtime.start(&spec("harden-b", false, None)).await.unwrap();
    let c = runtime.start(&spec("harden-c", true, Some("1000:1000"))).await.unwrap();

    // Settings as Docker recorded them.
    assert_eq!(inspect(&a.id, "{{.HostConfig.NetworkMode}}"), "engine");
    assert_eq!(inspect(&a.id, "{{.HostConfig.Privileged}}"), "false");
    assert_eq!(inspect(&a.id, "{{.HostConfig.CapDrop}}"), "[ALL]");
    assert_eq!(inspect(&a.id, "{{.HostConfig.SecurityOpt}}"), "[no-new-privileges]");
    assert_eq!(inspect(&a.id, "{{.HostConfig.Memory}}"), (512u64 << 20).to_string());
    assert_eq!(inspect(&a.id, "{{.HostConfig.PidsLimit}}"), "512");
    assert_eq!(inspect(&a.id, "{{.HostConfig.LogConfig.Type}}"), "json-file");
    assert_eq!(inspect(&a.id, "{{.HostConfig.LogConfig.Config}}"), "map[max-file:3 max-size:10m]");
    assert_eq!(inspect(&a.id, "{{.HostConfig.ReadonlyRootfs}}"), "false");
    assert_eq!(inspect(&c.id, "{{.HostConfig.ReadonlyRootfs}}"), "true");

    // What the process inside really has: seven capabilities (CHOWN, DAC_OVERRIDE, FOWNER, KILL,
    // SETGID, SETUID, NET_BIND_SERVICE), no new privileges, Docker's seccomp filter.
    let (_, status) = docker(&["exec", &a.id, "cat", "/proc/self/status"]);
    let field = |name: &str| {
        status.lines().find_map(|line| line.strip_prefix(name)).map(|rest| rest.trim().to_owned())
    };
    assert_eq!(field("CapEff:").as_deref(), Some("00000000000004eb"), "{status}");
    assert_eq!(field("NoNewPrivs:").as_deref(), Some("1"));
    assert_eq!(field("Seccomp:").as_deref(), Some("2"));

    // The edge's path still works: the published loopback port answers.
    assert!(runtime.probe(a.host_port.unwrap(), "/").await);
    // Inside a container, its own port answers (the check that the next one can fail for the
    // right reason) but a neighbour's does not.
    let b_ip = inspect(&b.id, "{{(index .NetworkSettings.Networks \"engine\").IPAddress}}");
    assert!(!b_ip.is_empty());
    // The address a transparent route points at: the container's own, on the engine network.
    assert_eq!(b.address.as_deref(), Some(format!("{b_ip}:8080").as_str()));
    let listed = runtime.list().await.unwrap();
    assert_eq!(listed.iter().find(|i| i.id == b.id).unwrap().address, b.address);
    assert!(
        docker(&[
            "exec",
            &a.id,
            "wget",
            "-q",
            "-T",
            "3",
            "-O",
            "/dev/null",
            "http://127.0.0.1:8080/"
        ])
        .0
    );
    let reach = format!("http://{b_ip}:8080/");
    assert!(
        !docker(&["exec", &a.id, "wget", "-q", "-T", "3", "-O", "/dev/null", &reach]).0,
        "a container reached a neighbour"
    );

    // Finding 9: the neighbour's port is published on the host's loopback address only. From
    // inside a container it must not be reachable through the bridge gateway (the host's address
    // on the engine network), which depends on how Docker treats `route_localnet`.
    let gateway = inspect(&a.id, "{{(index .NetworkSettings.Networks \"engine\").Gateway}}");
    assert!(!gateway.is_empty());
    let published = b.host_port.unwrap();
    for address in [gateway.as_str(), "172.17.0.1"] {
        let url = format!("http://{address}:{published}/");
        assert!(
            !docker(&["exec", &a.id, "wget", "-q", "-T", "3", "-O", "/dev/null", &url]).0,
            "a container reached a published loopback port through {address}"
        );
    }
    // The same request from the host's own loopback still works.
    assert!(runtime.probe(published, "/").await);

    // Read-only root with a small /tmp, running as the requested user.
    assert!(!docker(&["exec", &c.id, "sh", "-c", "touch /x"]).0);
    assert!(docker(&["exec", &c.id, "sh", "-c", "touch /tmp/x"]).0);
    assert_eq!(docker(&["exec", &c.id, "id", "-u"]).1, "1000");

    for container in [&a, &b, &c] {
        runtime.stop(&container.id, std::time::Duration::ZERO).await.unwrap();
    }
}

/// `spec.cgroup_parent`: refused while the limits cannot be read back, and otherwise what Docker
/// gets. The limits are files of the test's own; the slice Docker then makes on the host has none.
#[tokio::test]
async fn a_container_starts_only_in_a_pool_that_has_limits() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    build_image();
    let root = tempfile::tempdir().unwrap();
    let runtime = DockerRuntime::connect().unwrap().with_cgroup_root(root.path());
    let slice = "deployvera-dv0123456789abcdef0123456789abcdef.slice";
    let mut wanted = spec("harden-pool", false, None);
    let outside = runtime.start(&wanted).await.unwrap();
    let init = inspect(&outside.id, "{{.HostConfig.Init}}");
    runtime.stop(&outside.id, std::time::Duration::ZERO).await.unwrap();
    assert_eq!(init, "true");

    wanted.cgroup_parent = Some(slice.into());
    assert!(runtime.start(&wanted).await.is_err(), "started without a pool");
    let filter = format!("name={}", wanted.name);
    assert_eq!(docker(&["ps", "-aq", "--filter", &filter]).1, "");

    let dir = root.path().join("deployvera.slice").join(slice);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("memory.max"), "1073741824\n").unwrap();
    std::fs::write(dir.join("cpu.max"), "100000 100000\n").unwrap();
    if docker(&["info", "-f", "{{.CgroupDriver}}"]).1 != "systemd" {
        let error = runtime.start(&wanted).await.unwrap_err();
        assert!(error.contains("systemd"), "{error}");
        return;
    }
    let inside = runtime.start(&wanted).await.unwrap();
    let parent = inspect(&inside.id, "{{.HostConfig.CgroupParent}}");
    // Kept, then started again: its pool is looked at again.
    runtime.halt(&inside.id, std::time::Duration::ZERO).await.unwrap();
    std::fs::write(dir.join("memory.max"), "max\n").unwrap();
    let refused = runtime.resume(&inside).await;
    std::fs::write(dir.join("memory.max"), "1073741824\n").unwrap();
    let resumed = runtime.resume(&inside).await;
    runtime.stop(&inside.id, std::time::Duration::ZERO).await.unwrap();
    assert_eq!(parent, slice);
    assert!(refused.unwrap_err().contains("no memory limit"));
    resumed.unwrap();
}

#[tokio::test]
async fn image_cleanup_removes_only_unlisted_engine_tags() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    build_image();
    docker(&["tag", IMAGE, "engine/prune-test:1"]);
    docker(&["tag", IMAGE, "engine/prune-test:2"]);
    let runtime = DockerRuntime::connect().unwrap();
    let keep = HashSet::from(["engine/prune-test:2".to_owned(), IMAGE.to_owned()]);
    let removed = runtime.prune_images(&keep).await.unwrap();
    assert!(removed.iter().any(|tag| tag == "engine/prune-test:1"));
    assert!(!docker(&["image", "inspect", "engine/prune-test:1"]).0, "the unlisted tag stays");
    assert!(docker(&["image", "inspect", "engine/prune-test:2"]).0, "the listed tag is gone");
    docker(&["rmi", "engine/prune-test:2"]);
}

/// `spec.pre_deploy`: the command runs in a throwaway container of the image with its variables,
/// its failure fails the release, and the container is gone either way.
#[tokio::test]
async fn a_pre_deploy_command_runs_in_a_one_off_container() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    build_image();
    let runtime = DockerRuntime::connect().unwrap();
    let plan = |command: &str| controller::swap::Plan {
        spec: spec("harden-pre", false, None),
        probe: controller::swap::Probe::Http("/".into()),
        secrets: Vec::new(),
        timeout: std::time::Duration::from_secs(10),
        interval: std::time::Duration::from_millis(100),
        retries: 0,
        start_period: std::time::Duration::ZERO,
        pre_deploy: Some(contract::model::DeployStep {
            command: command.into(),
            timeout_seconds: 20,
        }),
        post_deploy: None,
    };
    let (log, mut lines) = tokio::sync::mpsc::unbounded_channel();
    controller::swap::pre_deploy(&runtime, &plan("echo port=$PORT"), &log).await.unwrap();
    let failed = controller::swap::pre_deploy(&runtime, &plan("exit 7"), &log).await;
    assert!(failed.unwrap_err().contains("exited with code 7"));
    drop(log);
    let mut text = String::new();
    while let Some(line) = lines.recv().await {
        text.push_str(&line);
    }
    assert!(text.contains("port=8080"), "{text}");
    assert!(!docker(&["inspect", "engine-harden-pre-r1-pre"]).0, "removed");
}
