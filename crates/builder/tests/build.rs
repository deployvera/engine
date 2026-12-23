// SPDX-License-Identifier: FSL-1.1-ALv2
//! Needs `git`; the image builds need Docker (`DOCKER_TESTS=1`) and, for Railpack, the
//! `railpack` binary (`RAILPACK_TESTS=1`). CI sets all of them.

use builder::{Build, BuildOptions, Strategy, Tools, build, fetch_git};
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
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions::default(),
    };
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
        secrets: &[],
        options: BuildOptions::default(),
    };
    let error = build(&request, &Tools::default(), &log).await.unwrap_err();
    assert!(error.contains("docker buildx build failed"), "{error}");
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
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions::default(),
    };
    let used = build(&request, &Tools::default(), &log).await.unwrap();
    assert_eq!(used, Strategy::Railpack);

    let inspect = Command::new("docker").args(["image", "inspect", tag]).output().unwrap();
    assert!(inspect.status.success());
    remove_image(tag);
}

/// The whole path of a static site: Railpack plans it, the image's web server answers.
#[tokio::test]
async fn a_static_site_serves_its_publish_directory_and_hides_dotfiles() {
    if !enabled("RAILPACK_TESTS") {
        return;
    }
    let package = "{\"name\":\"site\",\"version\":\"1.0.0\",\"scripts\":{\"build\":\"mkdir dist && cp page.html dist/index.html && cp env dist/.env\"}}\n";
    let repo = repository(&[("package.json", package), ("page.html", "home"), ("env", "SECRET=1")]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/static-site:1";
    let (log, _lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions {
            publish_directory: Some("/dist"),
            spa: true,
            ..BuildOptions::default()
        },
    };
    build(&request, &Tools::default(), &log).await.unwrap();

    // Asked from inside the container: the test may itself run in one, without its ports.
    let docker = |args: &[&str]| Command::new("docker").args(args).output().unwrap();
    let name = "engine-test-static-site";
    docker(&["rm", "-f", name]);
    assert!(docker(&["run", "-d", "--name", name, "-e", "PORT=8080", tag]).status.success());
    // Railpack's runtime image has no HTTP client, so one shares its network.
    let network = format!("container:{name}");
    let get = |path: &str| {
        let url = format!("http://127.0.0.1:8080{path}");
        let script = format!(
            "for i in 1 2 3 4 5; do nc -z 127.0.0.1 8080 && break; sleep 1; done; wget -S -O - {url} 2>&1"
        );
        let out = docker(&["run", "--rm", "--network", &network, "busybox", "sh", "-c", &script]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let (home, route, hidden) = (get("/"), get("/a/route"), get("/.env"));
    docker(&["rm", "-f", name]);
    remove_image(tag);
    assert!(home.contains("200 OK") && home.contains("text/html"), "{home}");
    assert!(home.contains("home") && route.contains("200 OK"), "{home}{route}");
    assert!(hidden.contains("404") && !hidden.contains("SECRET"), "{hidden}");
}

/// The custom commands through the real Railpack and BuildKit: quotes, `$()`, `;` and commas
/// arrive unchanged, and the image's start command is the given one.
#[tokio::test]
async fn custom_commands_run_as_written_in_a_railpack_build() {
    if !enabled("RAILPACK_TESTS") {
        return;
    }
    let package = "{\"name\":\"cmd\",\"version\":\"1.0.0\"}\n";
    let repo = repository(&[("package.json", package)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/custom-commands:1";
    let (log, _lines) = unbounded_channel();
    let start = "cat install.txt build.txt; echo 'start  ok'";
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions {
            // Railpack copies node_modules into the image and fails without the directory.
            install_command: Some(
                "echo 'in  stall' \"$(echo a,b)\" > install.txt; mkdir -p node_modules",
            ),
            build_command: Some("printf '%s\\n' \"it's built\" > build.txt"),
            start_command: Some(start),
            ..BuildOptions::default()
        },
    };
    build(&request, &Tools::default(), &log).await.unwrap();

    let docker = |args: &[&str]| Command::new("docker").args(args).output().unwrap();
    let cmd = docker(&["image", "inspect", "-f", "{{index .Config.Cmd 0}}", tag]);
    let ran = docker(&["run", "--rm", tag]);
    remove_image(tag);
    assert_eq!(String::from_utf8_lossy(&cmd.stdout).trim(), start);
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "in  stall a,b\nit's built\nstart  ok\n");
}

#[tokio::test]
async fn a_dockerfile_build_receives_secrets_and_the_log_never_shows_them() {
    if !enabled("DOCKER_TESTS") {
        return;
    }
    let value = "s3cr3t-build-value-123";
    let dockerfile = "FROM busybox\n\
        RUN --mount=type=secret,id=SECRET_TOKEN sh -c 'grep -q build-value-123 /run/secrets/SECRET_TOKEN && echo secret-received && echo leak-check:$(cat /run/secrets/SECRET_TOKEN)'\n";
    let repo = repository(&[("Dockerfile", dockerfile)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/secret-build:1";
    let secrets = vec![("SECRET_TOKEN".to_owned(), value.to_owned())];
    let (log, mut lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &secrets,
        options: BuildOptions::default(),
    };
    build(&request, &Tools::default(), &log).await.unwrap();
    drop(log);
    let mut output = String::new();
    while let Some(line) = lines.recv().await {
        output.push_str(&line);
        output.push('\n');
    }
    assert!(output.contains("secret-received"), "{output}");
    assert!(output.contains("leak-check:***"), "{output}");
    assert!(!output.contains(value), "the secret value reached the log");

    // The value is not in the image either: a secret mount leaves no layer content behind.
    let history = Command::new("docker").args(["history", "--no-trunc", tag]).output().unwrap();
    assert!(!String::from_utf8_lossy(&history.stdout).contains(value));
    remove_image(tag);
}

/// A Dockerfile that mounts no secret still sees the variables, as it does on Coolify.
#[tokio::test]
async fn a_plain_dockerfile_sees_the_build_variables() {
    if !enabled("DOCKER_TESTS") {
        return;
    }
    // A line that differs on every run: nothing may come from an earlier run's cache.
    let salt =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    // `PLAIN` is only used in RUN; `PUBLIC` is declared, the way Next.js projects do it.
    let dockerfile = format!(
        "FROM busybox\nRUN echo {salt}\nRUN echo plain=$PLAIN | tr a-y b-z\n\
         ARG PUBLIC\nENV PUBLIC=$PUBLIC\n"
    );
    let plain = format!("FROM busybox\nRUN echo {salt} && test \"$PLAIN\" = first-value\n");
    let repo = repository(&[
        ("Dockerfile", &dockerfile),
        ("plain.Dockerfile", &plain),
        ("plain.Dockerfile.dockerignore", "secret.txt\n"),
        ("secret.txt", "x"),
    ]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    let tag = "engine-test/plain-variables:1";

    let run = async |variables: &[(&str, &str)], options: BuildOptions<'static>| {
        let secrets: Vec<(String, String)> =
            variables.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let scratch = tempfile::tempdir().unwrap();
        let (log, mut lines) = unbounded_channel();
        let request = Build {
            context: source.path(),
            tag,
            strategy: None,
            scratch: scratch.path(),
            secrets: &secrets,
            options,
        };
        let result = build(&request, &Tools::default(), &log).await;
        drop(log);
        let mut output = String::new();
        while let Some(line) = lines.recv().await {
            output.push_str(&line);
            output.push('\n');
        }
        result.unwrap_or_else(|error| panic!("{error}\n{output}"));
        output
    };
    let docker = |args: &[&str]| {
        let out = Command::new("docker").args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // `tr` shifts the letters, so the value the step saw is not hidden by the log masking.
    let first = [("PLAIN", "first-value"), ("PUBLIC", "public-value")];
    let output = run(&first, BuildOptions::default()).await;
    assert!(output.contains("qmbjo=gjstu-wbmvf"), "{output}");
    let env = docker(&["image", "inspect", "--format", "{{.Config.Env}}", tag]);
    assert!(env.contains("PUBLIC=public-value") && !env.contains("first-value"), "{env}");
    let history = docker(&["history", "--no-trunc", tag]);
    assert!(!history.contains("first-value"), "{history}");

    let again = run(&first, BuildOptions::default()).await;
    assert!(!again.contains("qmbjo=") && again.contains("CACHED"), "{again}");

    let changed = [("PLAIN", "second-value"), ("PUBLIC", "public-value")];
    let output = run(&changed, BuildOptions::default()).await;
    assert!(output.contains("qmbjo=tfdpoe-wbmvf"), "{output}");

    // A Dockerfile under its own name keeps its own ignore file.
    let own = BuildOptions { dockerfile: Some("plain.Dockerfile"), ..BuildOptions::default() };
    let output = run(&first, own).await;
    assert!(!output.contains("not added"), "{output}");
    remove_image(tag);
}

#[tokio::test]
async fn a_railpack_build_step_sees_the_build_variables() {
    if !enabled("RAILPACK_TESTS") {
        return;
    }
    // `npm run build` runs during the build and fails unless the variable reached it.
    let package = "{\"name\":\"app\",\"version\":\"1.0.0\",\"scripts\":{\"build\":\"node -e \\\"process.exit(process.env.BUILD_FLAG === 'on-s3cr3t' ? 0 : 1)\\\"\",\"start\":\"node server.js\"}}\n";
    let server = "require('http').createServer((_, res) => res.end('ok')).listen(process.env.PORT || 3000);\n";
    let repo = repository(&[("package.json", package), ("server.js", server)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    let tag = "engine-test/railpack-secret:1";

    // Without the variable the build step fails...
    let scratch = tempfile::tempdir().unwrap();
    let (log, _lines) = unbounded_channel();
    let without = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions::default(),
    };
    assert!(build(&without, &Tools::default(), &log).await.is_err());

    // ...with it, the build passes.
    let secrets = vec![("BUILD_FLAG".to_owned(), "on-s3cr3t".to_owned())];
    let scratch = tempfile::tempdir().unwrap();
    let with = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &secrets,
        options: BuildOptions::default(),
    };
    build(&with, &Tools::default(), &log).await.unwrap();
    remove_image(tag);
}

#[tokio::test]
async fn a_build_on_a_resource_limited_builder_loads_the_image_and_keeps_secrets_out_of_the_log() {
    let (Ok(name), true) = (std::env::var("ENGINE_TEST_BUILDER"), enabled("DOCKER_TESTS")) else {
        eprintln!("ENGINE_TEST_BUILDER not set, skipped");
        return;
    };
    // The builder was created with `--driver-opt memory=2g,cpu-shares=128`: BuildKit runs in a
    // container that Docker confines with those cgroup settings.
    let container = format!("buildx_buildkit_{name}0");
    let limits = Command::new("docker")
        .args(["inspect", "-f", "{{.HostConfig.Memory}} {{.HostConfig.CpuShares}}", &container])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&limits.stdout).trim(), "2147483648 128");

    // A line that differs on every run: BuildKit answers a step it has built before from its cache
    // without running it, and then the log holds no output of the secret check below.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let dockerfile = format!(
        "FROM busybox\n\
        RUN echo run-{nonce}\n\
        RUN --mount=type=secret,id=SECRET_TOKEN sh -c 'grep -q build-value-456 /run/secrets/SECRET_TOKEN && echo secret-received && echo leak-check:$(cat /run/secrets/SECRET_TOKEN)'\n"
    );
    let repo = repository(&[("Dockerfile", &dockerfile)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/limited-builder:1";
    let secrets = vec![("SECRET_TOKEN".to_owned(), "s3cr3t-build-value-456".to_owned())];
    let (log, mut lines) = unbounded_channel();
    let tools = Tools { builder: Some(name), ..Tools::default() };
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &secrets,
        options: BuildOptions::default(),
    };
    build(&request, &tools, &log).await.unwrap();
    drop(log);
    let mut output = String::new();
    while let Some(line) = lines.recv().await {
        output.push_str(&line);
        output.push('\n');
    }
    assert!(output.contains("secret-received") && output.contains("leak-check:***"), "{output}");
    assert!(!output.contains("s3cr3t-build-value-456"));
    let inspect = Command::new("docker").args(["image", "inspect", tag]).output().unwrap();
    assert!(inspect.status.success(), "the image was not loaded into Docker");
    remove_image(tag);
}

/// What the BuildKit container is running, one line per process: its own `ps` (the steps run in
/// nested containers, which the parent pid namespace sees) and Docker's `top`.
fn buildkit_processes(container: &str) -> String {
    let mut seen = String::new();
    for args in [vec!["exec", container, "ps", "-o", "args"], vec!["top", container]] {
        let output = Command::new("docker").args(&args).output().unwrap();
        seen.push_str(&String::from_utf8_lossy(&output.stdout));
    }
    seen
}

/// A shadow build is stopped by dropping the future that runs `build` (the controller does that
/// when a customer build is queued). Dropping kills the `docker buildx build` client; this proves
/// that BuildKit then also stops the step it was running, instead of finishing a build nobody
/// waits for on the shared server (a `RUN sleep` that outlives its client would hold CPU, memory
/// and the cache lock against the customer build that took its place).
#[tokio::test]
async fn dropping_a_build_stops_the_running_step_in_buildkit() {
    let (Ok(name), true) = (std::env::var("ENGINE_TEST_BUILDER"), enabled("DOCKER_TESTS")) else {
        eprintln!("ENGINE_TEST_BUILDER not set, skipped");
        return;
    };
    let container = format!("buildx_buildkit_{name}0");
    // A step no other test runs, long enough to outlive the whole test if it were not stopped.
    let marker = format!("sleep {}", 3000 + std::process::id() % 1000);
    let dockerfile = format!("FROM busybox\nRUN {marker} && echo finished\n");
    let repo = repository(&[("Dockerfile", &dockerfile)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/dropped-build:1";
    let (log, _lines) = unbounded_channel();
    let tools = Tools { builder: Some(name), ..Tools::default() };
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions::default(),
    };

    let began = std::time::Instant::now();
    let running = async {
        loop {
            if buildkit_processes(&container).contains(&marker) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    };
    tokio::select! {
        result = build(&request, &tools, &log) => panic!("the build ended on its own: {result:?}"),
        found = tokio::time::timeout(std::time::Duration::from_secs(120), running) => {
            found.expect("BuildKit never started the step");
        }
    }
    // The build future is dropped here, as the controller does.
    println!("step running in BuildKit after {:?}; build dropped", began.elapsed());

    let dropped = std::time::Instant::now();
    let stopped = loop {
        if !buildkit_processes(&container).contains(&marker) {
            break dropped.elapsed();
        }
        assert!(
            dropped.elapsed() < std::time::Duration::from_secs(30),
            "BuildKit still runs `{marker}` 30 s after its client was killed:\n{}",
            buildkit_processes(&container)
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    println!("BuildKit stopped the step {stopped:?} after the client was killed");
    let inspect = Command::new("docker").args(["image", "inspect", tag]).output().unwrap();
    assert!(!inspect.status.success(), "a dropped build must not leave an image");
}

#[tokio::test]
async fn a_build_variable_named_like_a_host_setting_still_reaches_the_build_step() {
    if !enabled("RAILPACK_TESTS") {
        return;
    }
    // The name is a secret of the plan although `railpack prepare` gets it with an empty value
    // (a Go runtime setting; a proxy name would break npm inside the build); the build step must still see the real value.
    let package = "{\"name\":\"app\",\"version\":\"1.0.0\",\"scripts\":{\"build\":\"node -e \\\"process.exit(process.env.GODEBUG === 'on-s3cr3t' ? 0 : 1)\\\"\",\"start\":\"node server.js\"}}\n";
    let server = "require('http').createServer((_, res) => res.end('ok')).listen(process.env.PORT || 3000);\n";
    let repo = repository(&[("package.json", package), ("server.js", server)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    let tag = "engine-test/railpack-host-name:1";
    let secrets = vec![("GODEBUG".to_owned(), "on-s3cr3t".to_owned())];
    let scratch = tempfile::tempdir().unwrap();
    let (log, _lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &secrets,
        options: BuildOptions::default(),
    };
    build(&request, &Tools::default(), &log).await.unwrap();
    remove_image(tag);
}

#[tokio::test]
async fn a_symlink_out_of_the_source_stops_the_build_before_anything_reads_it() {
    let repo = repository(&[("Dockerfile", "FROM scratch\n")]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    std::os::unix::fs::symlink("/etc/passwd", source.path().join("package.json")).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let (log, _lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag: "engine-test/never-built:1",
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions::default(),
    };
    let error = build(&request, &Tools::default(), &log).await.unwrap_err();
    assert!(error.contains("package.json") && error.contains("outside the source"), "{error}");
    assert!(!error.contains("root:"), "file content must never reach the error: {error}");
}

#[tokio::test]
async fn cloning_from_a_private_address_is_refused_and_a_public_repository_still_clones() {
    for url in
        ["http://127.0.0.1:9/x.git", "https://169.254.169.254/x.git", "https://localhost/x.git"]
    {
        let dest = tempfile::tempdir().unwrap();
        let (log, _lines) = unbounded_channel();
        let error = fetch_git(url, None, dest.path(), &Tools::default(), &log).await.unwrap_err();
        assert!(
            error.contains("private or reserved") || error.contains("does not resolve"),
            "{url}: {error}"
        );
        assert!(std::fs::read_dir(dest.path()).unwrap().next().is_none(), "git ran for {url}");
    }
    // Needs the network: our own public sample repository, through the pinned connection.
    if !enabled("NETWORK_TESTS") {
        return;
    }
    let dest = tempfile::tempdir().unwrap();
    let (log, _lines) = unbounded_channel();
    let commit = fetch_git(
        "https://github.com/deployvera/hello-deployvera",
        None,
        dest.path(),
        &Tools::default(),
        &log,
    )
    .await
    .unwrap();
    assert_eq!(commit.len(), 40);
    assert!(dest.path().join("package.json").is_file());
}

#[tokio::test]
async fn a_dockerfile_target_builds_that_stage_only() {
    if !enabled("DOCKER_TESTS") {
        return;
    }
    // The last stage would fail: only the named one is built.
    let file = "FROM busybox AS good\nCMD [\"true\"]\nFROM busybox\nRUN exit 9\n";
    let repo = repository(&[("Dockerfile", file)]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/target-build:1";
    let (log, _lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions { target: Some("good"), ..BuildOptions::default() },
    };
    build(&request, &Tools::default(), &log).await.unwrap();
    remove_image(tag);
}

#[tokio::test]
async fn builds_a_subdirectory_with_a_named_dockerfile() {
    if !enabled("DOCKER_TESTS") {
        return;
    }
    // The root has a Dockerfile that would fail; only the base directory's one is right.
    let repo = repository(&[("Dockerfile", "FROM busybox\nRUN exit 9\n")]);
    std::fs::create_dir_all(repo.path().join("apps/web")).unwrap();
    std::fs::write(repo.path().join("apps/web/prod.Dockerfile"), "FROM busybox\nCOPY marker /m\n")
        .unwrap();
    std::fs::write(repo.path().join("apps/web/marker"), "inside").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "--quiet", "-m", "subdir"]);
    let source = tempfile::tempdir().unwrap();
    fetch(repo.path(), None, source.path()).await.unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let tag = "engine-test/subdir-build:1";
    let (log, _lines) = unbounded_channel();
    let request = Build {
        context: source.path(),
        tag,
        strategy: None,
        scratch: scratch.path(),
        secrets: &[],
        options: BuildOptions {
            base_directory: Some("/apps/web"),
            dockerfile: Some("/prod.Dockerfile"),
            ..BuildOptions::default()
        },
    };
    let used = build(&request, &Tools::default(), &log).await.unwrap();
    assert_eq!(used, Strategy::Dockerfile);
    remove_image(tag);
}
