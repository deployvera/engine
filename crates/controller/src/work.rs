// SPDX-License-Identifier: FSL-1.1-ALv2
//! The jobs the planner asks for: building and deploying a release, and converging a workload's
//! containers and routes. Everything a job decides is recorded in `engine.releases`, so a client
//! (and the operator) can see why a deploy failed.

use crate::compose_work;
use crate::config::{Config, LOCAL_NODE};
use crate::disk;
use crate::link;
use crate::plan::{self, RouteView, WorkloadView};
use crate::runtime::{ComposeContainer, ContainerSpec, Instance, Runtime};
use crate::stateful;
use crate::swap::{Plan, Probe, pre_deploy, retire, start_and_wait};
use crate::watch::watched;
use builder::{Build, BuildOptions, Log, Strategy};
use contract::git::{self, Credential, Kind};
use contract::model::{PREVIEW_PREFIX, Source, Workload, is_preview, volume_name};
use contract::notify;
use contract::previews;
use contract::store;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::sleep;
use tokio_postgres::Client;

const LOG_FLUSH_DELAY: Duration = Duration::from_millis(300);
/// A build log can be large; keep the first part and say so.
const MAX_LOG_BYTES: usize = 2 * 1024 * 1024;
/// Of a longer log the end is stored too: that is where the error is.
const LOG_TAIL_BYTES: usize = 256 * 1024;
/// `/dev/shm` of a database: Postgres parallel queries need more than Docker's 64 MB.
const DATABASE_SHM_BYTES: i64 = 256 << 20;
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How often a shadow build looks for customer builds: while it waits to start, and while it runs.
const SHADOW_POLL: Duration = Duration::from_secs(5);
/// How often a running customer build looks for a cancel request.
const CANCEL_POLL: Duration = Duration::from_secs(1);

/// What a job needs.
pub struct Ctx<'a, R> {
    pub client: &'a Client,
    pub runtime: &'a R,
    pub config: &'a Config,
    pub builds: &'a Semaphore,
}

pub(crate) fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// A snapshot of everything the planner compares.
pub struct Snapshot {
    pub views: Vec<WorkloadView>,
    pub pending: HashSet<String>,
    pub instances: Vec<Instance>,
    pub routes: Vec<RouteView>,
    /// Containers of the Compose workloads (not in `instances`).
    pub containers: Vec<ComposeContainer>,
    pub link_networks: Vec<String>,
}

pub async fn snapshot<R: Runtime>(client: &Client, runtime: &R) -> Result<Snapshot, String> {
    let workloads = store::list_workloads(client).await.map_err(text)?;
    let latest: HashMap<String, String> = client
        .query(
            "SELECT DISTINCT ON (workload_id) workload_id, status FROM engine.releases
             WHERE kind = 'normal' ORDER BY workload_id, id DESC",
            &[],
        )
        .await
        .map_err(text)?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let pending = client
        .query(
            "SELECT DISTINCT workload_id FROM engine.releases WHERE status IN ('queued', 'built')",
            &[],
        )
        .await
        .map_err(text)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let routes = client
        .query(
            "SELECT host, workload_id, upstreams FROM engine.routes WHERE workload_id IS NOT NULL",
            &[],
        )
        .await
        .map_err(text)?
        .iter()
        .map(|row| RouteView { host: row.get(0), workload_id: row.get(1), upstreams: row.get(2) })
        .collect();
    let views = workloads.iter().map(|w| view(w, latest.get(&w.id).cloned())).collect();
    let containers = runtime.compose_containers().await?;
    let link_networks = runtime.link_networks().await?;
    let instances = runtime.list().await?;
    Ok(Snapshot { views, pending, instances, routes, containers, link_networks })
}

fn view(workload: &Workload, latest_release: Option<String>) -> WorkloadView {
    WorkloadView {
        id: workload.id.clone(),
        replicas: workload.replicas,
        hosts: workload.hosts.clone(),
        image: workload.image.clone(),
        generation: workload.generation,
        observed_generation: workload.observed_generation,
        current_release: workload.current_release,
        latest_release,
        compose: workload.spec.compose.as_ref().map(|compose| compose.routes.clone()),
        client_ip_mode: workload.spec.client_ip_mode,
        stateful: !workload.spec.volumes.is_empty(),
        database: workload.spec.database.is_some(),
        links: workload.spec.databases.iter().map(|link| link.id.clone()).collect(),
    }
}

/// Queues the "unhealthy" notification for live releases whose container is sick. A container that
/// is simply gone is redeployed instead (`converge`), which is reported from that release.
/// shortcut: Compose containers carry no release label and are only covered by that.
pub async fn report_sick<R: Runtime>(
    client: &Client,
    runtime: &R,
    views: &[WorkloadView],
) -> Result<(), String> {
    if !notify::any_enabled(client).await.map_err(text)? {
        return Ok(());
    }
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |time| time.as_secs_f64());
    for (subject, release) in runtime.sick().await? {
        if !views.iter().any(|v| v.id == subject && v.current_release == Some(release)) {
            continue; // not live yet, or not any more
        }
        let reference = format!("unhealthy:{release}:{}", (at / 3600.0).floor());
        let event =
            notify::Event { event: "unhealthy", subject, reference, release: Some(release), at };
        notify::enqueue(client, &event).await.map_err(text)?;
    }
    Ok(())
}

/// Releases that were being worked on when the controller stopped cannot be resumed safely.
pub async fn fail_interrupted(client: &Client) -> Result<u64, String> {
    client
        .execute(
            "UPDATE engine.releases SET status = 'failed', finished_at = now(),
                 error = 'interrupted by a controller restart'
             WHERE status IN ('building', 'deploying')",
            &[],
        )
        .await
        .map_err(text)
}

/// Removes build directories a crashed controller left behind.
pub async fn clean_work_dir(config: &Config) -> Result<(), String> {
    tokio::fs::create_dir_all(&config.work_dir).await.map_err(text)?;
    let mut entries = tokio::fs::read_dir(&config.work_dir).await.map_err(text)?;
    while let Some(entry) = entries.next_entry().await.map_err(text)? {
        if entry.file_name().to_string_lossy().starts_with("build-") {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
    Ok(())
}

pub async fn remove_orphan<R: Runtime>(runtime: &R, container: &str) {
    match runtime.stop(container, STOP_GRACE).await {
        Ok(()) => eprintln!("removed orphan container {container}"),
        Err(error) => eprintln!("cannot remove orphan container {container}: {error}"),
    }
}

// --- releases -------------------------------------------------------------------------------

struct Pending {
    id: i64,
    status: String,
    kind: String,
    source_ref: Option<String>,
    image: Option<String>,
}

/// Works through the workload's queued and built releases, oldest first, normal ones before
/// shadow ones. A newer queued release replaces older queued ones that have not started building
/// (shadow builds are never replaced: each one is a comparison data point).
pub async fn release_job<R: Runtime>(ctx: &Ctx<'_, R>, workload_id: &str) {
    // A crash may have left a workload with volumes down: it must not wait for a build.
    if let Err(error) = recover(ctx, workload_id).await {
        eprintln!("cannot restore the live release of {workload_id}: {error}");
    }
    loop {
        match next_release(ctx.client, workload_id).await {
            Ok(Some(pending)) => {
                if let Err(error) = process(ctx, workload_id, pending).await {
                    eprintln!("release job for {workload_id} stopped: {error}");
                    return;
                }
            }
            Ok(None) => return,
            Err(error) => {
                eprintln!("cannot read releases of {workload_id}: {error}");
                return;
            }
        }
    }
}

async fn recover<R: Runtime>(ctx: &Ctx<'_, R>, workload_id: &str) -> Result<(), String> {
    match store::get_workload(ctx.client, workload_id).await.map_err(text)? {
        Some(workload) if !workload.spec.volumes.is_empty() => {
            // A restarted container has a new port, and the job may build for minutes.
            if let Some(kept) = stateful::restore(ctx, &workload).await?
                && let Some(upstream) = kept.route_upstream(workload.spec.client_ip_mode)
            {
                sync_routes(ctx.client, workload_id, &workload.hosts, &[upstream]).await?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

async fn next_release(client: &Client, workload_id: &str) -> Result<Option<Pending>, String> {
    client
        .execute(
            "UPDATE engine.releases SET status = 'cancelled', finished_at = now(),
                 error = 'replaced by a newer queued release'
             WHERE workload_id = $1 AND status = 'queued' AND kind = 'normal'
               AND id < (SELECT max(id) FROM engine.releases
                         WHERE workload_id = $1 AND status = 'queued' AND kind = 'normal')",
            &[&workload_id],
        )
        .await
        .map_err(text)?;
    // A replaced release will never clone: its token goes now, not when it expires.
    store::drop_finished_git_tokens(client).await.map_err(text)?;
    let row = client
        .query_opt(
            "SELECT id, status, kind, source_ref, image FROM engine.releases
             WHERE workload_id = $1 AND status IN ('queued', 'built')
             ORDER BY kind = 'shadow', id LIMIT 1",
            &[&workload_id],
        )
        .await
        .map_err(text)?;
    Ok(row.map(|row| Pending {
        id: row.get(0),
        status: row.get(1),
        kind: row.get(2),
        source_ref: row.get(3),
        image: row.get(4),
    }))
}

async fn process<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload_id: &str,
    mut pending: Pending,
) -> Result<(), String> {
    let Some(workload) = store::get_workload(ctx.client, workload_id).await.map_err(text)? else {
        return Ok(()); // deleted; its releases went with it
    };
    let stuck = ctx.config.policy.stuck_after;
    let of = format!("release {} of {workload_id}", pending.id);
    if pending.kind == "shadow" && compose_work::is_compose(&workload) {
        return skip_shadow(ctx.client, pending.id, "Compose workloads are not shadow-built").await;
    }
    if pending.kind == "shadow" {
        let what = format!("{of} in state building (shadow build)");
        return watched(what, stuck, shadow_phase(ctx, &workload, &pending)).await;
    }
    // What the release is made with, for "what changed since"; a failure to note it never
    // holds a deploy back.
    let image = pending.image.as_deref();
    if let Err(error) = contract::snapshot::record(ctx.client, &workload, pending.id, image).await {
        eprintln!("cannot record the settings of release {}: {error}", pending.id);
    }
    if pending.status == "queued" {
        // This includes the wait for a free build slot.
        let what = format!("{of} in state queued/building (waiting for a build slot or building)");
        match watched(what, stuck, build_phase(ctx, &workload, &pending)).await? {
            Some(image) => pending.image = Some(image),
            None => return Ok(()),
        }
    }
    let what =
        format!("{of} in state built/deploying (starting the container and its health check)");
    watched(what, stuck, deploy_phase(ctx, &workload, &pending)).await
}

/// The end of `text`, at most `limit` bytes, from the start of a line where there is one.
pub(crate) fn log_tail(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let end = &text[text.ceil_char_boundary(text.len() - limit)..];
    end.split_once('\n').map_or(end, |(_, lines)| if lines.is_empty() { end } else { lines })
}

async fn append_log(client: &Client, release_id: i64, text: &str) {
    let appended = client
        .execute("UPDATE engine.releases SET log = log || $2 WHERE id = $1", &[&release_id, &text])
        .await;
    if let Err(error) = appended {
        eprintln!("cannot write the log of release {release_id}: {error}");
    }
}

/// Appends the lines of `rx` to the release's log, a batch at a time: the first [`MAX_LOG_BYTES`]
/// as they come, and the last [`LOG_TAIL_BYTES`] of what follows at the end.
pub(crate) async fn flush_log(client: &Client, release_id: i64, mut rx: UnboundedReceiver<String>) {
    let mut written = 0usize;
    let mut tail = String::new();
    while let Some(first) = rx.recv().await {
        let mut batch = first + "\n";
        sleep(LOG_FLUSH_DELAY).await;
        while let Ok(line) = rx.try_recv() {
            batch.push_str(&line);
            batch.push('\n');
        }
        if written >= MAX_LOG_BYTES {
            tail = log_tail(&(tail + &batch), LOG_TAIL_BYTES).to_owned();
            continue;
        }
        written += batch.len();
        append_log(client, release_id, &batch).await;
    }
    if !tail.is_empty() {
        append_log(client, release_id, &format!("[log truncated, its end follows]\n{tail}")).await;
    }
}

/// Runs `work` with a log sender and stores what it logs in the release while it runs.
pub(crate) async fn logged<T, F, Fut>(client: &Client, release_id: i64, work: F) -> T
where
    F: FnOnce(Log) -> Fut,
    Fut: Future<Output = T>,
{
    let (tx, rx) = unbounded_channel();
    let (result, ()) = tokio::join!(work(tx), flush_log(client, release_id, rx));
    result
}

pub(crate) async fn set_status(
    client: &Client,
    release_id: i64,
    status: &str,
) -> Result<(), String> {
    client
        .execute("UPDATE engine.releases SET status = $2 WHERE id = $1", &[&release_id, &status])
        .await
        .map(|_| ())
        .map_err(text)
}

/// Moves a queued release to `building` and records who claimed it and how often (no lease is
/// kept yet: `fail_interrupted` still fails what a restart interrupted). `false` when it is no
/// longer queued (cancelled while it waited for a build slot): it must not start.
pub async fn claim_build(client: &Client, release_id: i64) -> Result<bool, String> {
    let claimant = format!("controller:{LOCAL_NODE}");
    client
        .execute(
            "UPDATE engine.releases SET status = 'building', claimed_by = $2, claimed_at = now(),
                 attempts = attempts + 1
             WHERE id = $1 AND status = 'queued'",
            &[&release_id, &claimant],
        )
        .await
        .map(|changed| changed > 0)
        .map_err(text)
}

/// Resolves once the release has been cancelled through the API. A failed read counts as "not
/// yet".
async fn release_cancelled(client: &Client, release_id: i64) {
    loop {
        sleep(CANCEL_POLL).await;
        let row = client
            .query_opt("SELECT status FROM engine.releases WHERE id = $1", &[&release_id])
            .await;
        if matches!(row, Ok(Some(row)) if row.get::<_, String>(0) == "cancelled") {
            return;
        }
    }
}

/// Records a failure: the release is `failed` with the reason, the previous release keeps serving.
/// A release that was cancelled meanwhile stays cancelled. Its repository token is deleted.
pub(crate) async fn fail_release(
    client: &Client,
    release_id: i64,
    reason: &str,
) -> Result<(), String> {
    eprintln!("release {release_id} failed: {reason}");
    let line = format!("ERROR: {reason}\n");
    client
        .execute(
            "UPDATE engine.releases SET status = 'failed', error = $2, log = log || $3,
                 finished_at = now() WHERE id = $1 AND status <> 'cancelled'",
            &[&release_id, &reason, &line],
        )
        .await
        .map_err(text)?;
    store::drop_git_token(client, release_id).await.map_err(text)
}

/// Measures the Docker root and decides what a build may do. The line is the release-log text for
/// `Low` and `Refuse`. Nothing measured means nothing held back.
async fn disk_check(min: u64, warn: u64) -> (disk::Verdict, Option<String>) {
    let Some(space) = disk::measure().await else { return (disk::Verdict::Fine, None) };
    let verdict = disk::verdict(space.free, min, warn);
    (verdict, disk::message(verdict, space.free, min, warn))
}

/// The id and size of a built image, for the release record. A failed read leaves the value empty
/// and says so in the controller's log; the build stands.
async fn image_facts<R: Runtime>(runtime: &R, image: &str) -> (Option<String>, Option<i64>) {
    let id = runtime.image_id(image).await;
    let size = runtime.image_size(image).await;
    for error in [id.as_ref().err(), size.as_ref().err()].into_iter().flatten() {
        eprintln!("cannot inspect the built image {image}: {error}");
    }
    (id.ok(), size.ok().and_then(|bytes| i64::try_from(bytes).ok()))
}

/// Fetches and builds. `Ok(None)` means the build failed and was recorded; `Err` is a database
/// problem (the periodic resync retries).
async fn build_phase<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    pending: &Pending,
) -> Result<Option<String>, String> {
    let preview = is_preview(&workload.id);
    let _permit = loop {
        let permit = ctx.builds.acquire().await.map_err(text)?;
        if !preview || !real_build_queued(ctx.client).await? {
            break permit;
        }
        drop(permit); // a real deploy goes first
        sleep(SHADOW_POLL).await;
    };
    // Refused as `failed` (not kept queued): a queued release would be planned again every
    // resync and wait on a disk nobody is freeing; `failed` tells the owner now and the live
    // release keeps serving. Measured here, with the slot held, so the answer is current.
    let policy = &ctx.config.policy;
    let disk = disk_check(policy.min_free_bytes, policy.warn_free_bytes).await;
    if let (disk::Verdict::Refuse, Some(reason)) = &disk {
        fail_release(ctx.client, pending.id, reason).await?;
        return Ok(None);
    }
    if !claim_build(ctx.client, pending.id).await? {
        return Ok(None); // cancelled while it waited for a slot
    }
    // Dropping the build kills its process group; the slot (`_permit`) is free as soon as this
    // function returns.
    let built = tokio::select! {
        built = logged(
            ctx.client,
            pending.id,
            |log| async move {
                if let (disk::Verdict::Low, Some(line)) = disk {
                    let _ = log.send(line);
                }
                build(ctx, workload, pending, &log).await
            },
        ) => built,
        () = release_cancelled(ctx.client, pending.id) => {
            eprintln!("release {} was cancelled, its build was stopped", pending.id);
            return Ok(None);
        }
        // Like a shadow build; the next resync starts it again.
        () = real_build_waits(ctx), if preview => {
            let line = "stopped: a deploy is waiting; this preview is built again after it\n";
            let sql = "UPDATE engine.releases SET status = 'queued', log = log || $2
                       WHERE id = $1 AND status = 'building'";
            ctx.client.execute(sql, &[&pending.id, &line]).await.map_err(text)?;
            return Ok(None);
        }
    };
    match built.map(|(image, _)| image) {
        Ok(image) => {
            let (digest, bytes) = image_facts(ctx.runtime, &image).await;
            let warning = disk::image_warning(bytes).map(|line| line + "\n").unwrap_or_default();
            let kept = ctx
                .client
                .execute(
                    "UPDATE engine.releases SET status = 'built', image = $2, image_digest = $3,
                         image_bytes = $4, built_node_id = $5, log = log || $6
                     WHERE id = $1 AND status = 'building'",
                    &[&pending.id, &image, &digest, &bytes, &LOCAL_NODE, &warning],
                )
                .await
                .map_err(text)?;
            // Cancelled in the last moment: the finished image is left to the image cleanup.
            Ok((kept > 0).then_some(image))
        }
        Err(reason) => {
            fail_release(ctx.client, pending.id, &reason).await?;
            Ok(None)
        }
    }
}

/// What the clone of a release may use: the short-lived token sent with the deploy (then `true`),
/// else the workload's stored access for this repository host. Never logged: the builder masks a
/// token in git's output.
pub(crate) async fn git_access(
    client: &Client,
    workload: &str,
    release: i64,
    url: &str,
) -> Result<(Option<Credential>, bool), String> {
    if let Some(token) = store::git_token(client, release).await.map_err(text)? {
        return Ok((Some(Credential::Token(token)), true));
    }
    let Some(host) = builder::repository_host(url) else { return Ok((None, false)) };
    // A preview is read with its parent's access: always the same repository.
    let parent = match is_preview(workload) {
        true => previews::parent(client, workload).await.map_err(text)?,
        false => None,
    };
    let workload = parent.as_ref().map_or(workload, |(parent, _)| parent);
    let stored = git::credential(client, workload, Kind::of_url(url), &host).await;
    Ok((stored.map_err(text)?, false))
}

async fn build<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    pending: &Pending,
    log: &Log,
) -> Result<(String, Strategy), String> {
    if compose_work::is_compose(workload) {
        let image =
            compose_work::build(ctx, workload, pending.id, pending.source_ref.as_deref(), log)
                .await?;
        return Ok((image, Strategy::Dockerfile));
    }
    let Some(Source::Git { url, git_ref, base_directory, dockerfile }) = &workload.source else {
        return Err("only workloads with a git source can be built".into());
    };
    let dir = tempfile::Builder::new()
        .prefix("build-")
        .tempdir_in(&ctx.config.work_dir)
        .map_err(|error| format!("cannot create a build directory: {error}"))?;
    let source = dir.path().join("src");
    let scratch = dir.path().join("scratch");
    tokio::fs::create_dir_all(&scratch).await.map_err(text)?;

    let requested = pending.source_ref.as_deref().or(git_ref.as_deref());
    let (access, one_off) = git_access(ctx.client, &workload.id, pending.id, url).await?;
    let fetched = builder::fetch_git_with_access(
        url,
        requested,
        &source,
        access.as_ref(),
        &ctx.config.tools,
        log,
    )
    .await;
    // A customer build needs the token for the clone only. A shadow build may be stopped and
    // queued again before it ends, so its token stays until the release is over.
    if one_off && pending.kind != "shadow" {
        store::drop_git_token(ctx.client, pending.id).await.map_err(text)?;
    }
    let commit = fetched?;
    let _ = log.send(format!("commit {commit}"));
    ctx.client
        .execute(
            "UPDATE engine.releases SET source_ref = $2 WHERE id = $1",
            &[&pending.id, &commit],
        )
        .await
        .map_err(text)?;

    let tag = format!("engine/{}:{}", workload.id, pending.id);
    let strategy = workload.spec.strategy.as_deref().and_then(Strategy::parse);
    let secrets = store::build_pairs(ctx.client, &workload.id).await.map_err(text)?;
    if !secrets.is_empty() {
        let names: Vec<&str> = secrets.iter().map(|(key, _)| key.as_str()).collect();
        let _ = log.send(format!("build variables: {}", names.join(", ")));
    }
    let registry_auth = crate::registries::build_auth(ctx, &workload.id).await?;
    let build_limits = &workload.spec.build;
    let no_cache = store::no_cache(ctx.client, pending.id).await.map_err(text)?;
    let request = Build {
        context: &source,
        tag: &tag,
        strategy,
        scratch: &scratch,
        secrets: &secrets,
        options: BuildOptions {
            base_directory: base_directory.as_deref(),
            dockerfile: dockerfile.as_deref(),
            publish_directory: workload.spec.publish_directory.as_deref(),
            spa: workload.spec.spa,
            install_command: workload.spec.install_command.as_deref(),
            build_command: workload.spec.build_command.as_deref(),
            start_command: workload.spec.start_command.as_deref(),
            target: workload.spec.dockerfile_target.as_deref(),
            memory_mb: build_limits.memory_mb,
            cpus: build_limits.cpus,
            untrusted: is_preview(&workload.id),
            no_cache,
            registry_auth: registry_auth.as_deref(),
            ..BuildOptions::default()
        },
    };
    let built = builder::build(&request, &ctx.config.tools, log).await;
    // The cache grows with every build, successful or not.
    if let Err(error) =
        builder::prune_cache(ctx.config.policy.build_cache_mb, &ctx.config.tools).await
    {
        eprintln!("build cache cleanup failed: {error}");
    }
    Ok((tag, built?))
}

/// Customer builds come first. A shadow build starts only when no normal release is queued or
/// building, and gives way (is stopped and queued again) as soon as one is queued.
fn shadow_may_start(normal_queued: i64, normal_building: i64) -> bool {
    normal_queued == 0 && normal_building == 0
}

fn shadow_must_yield(normal_queued: i64) -> bool {
    normal_queued > 0
}

/// Shadow builds run one at a time engine-wide.
static ONE_SHADOW: Semaphore = Semaphore::const_new(1);

/// Why a shadow build must not start now: a customer build is queued or building, the host is
/// loaded, or the disk is below the floor. Checked when the build would start; nothing waits or polls for it to clear.
async fn shadow_skip_reason<R: Runtime>(ctx: &Ctx<'_, R>) -> Result<Option<&'static str>, String> {
    let (queued, building) = normal_builds(ctx.client).await?;
    if !shadow_may_start(queued, building) {
        return Ok(Some("customer_build"));
    }
    let load = std::fs::read_to_string("/proc/loadavg")
        .map(|text| crate::facts::parse_loadavg(&text)[0])
        .unwrap_or(0.0); // no /proc (not Linux): not busy
    if host_loaded(load, ctx.config.policy.shadow_max_load) {
        return Ok(Some("host_load"));
    }
    // A build that only measures must not eat the room a customer build needs.
    let policy = &ctx.config.policy;
    let (verdict, _) = disk_check(policy.min_free_bytes, policy.warn_free_bytes).await;
    Ok((verdict == disk::Verdict::Refuse).then_some("low_disk"))
}

fn host_loaded(load: f64, max: f64) -> bool {
    max > 0.0 && load > max
}

/// Ends a shadow release that was not started. The platform can queue it again.
pub(crate) async fn skip_shadow(
    client: &Client,
    release_id: i64,
    reason: &str,
) -> Result<(), String> {
    let stats = serde_json::json!({ "reason": reason });
    let line = format!("skipped: {reason}; nothing was built\n");
    client
        .execute(
            "UPDATE engine.releases SET status = 'skipped_busy', build_stats = $2, error = NULL,
                 log = log || $3, finished_at = now() WHERE id = $1",
            &[&release_id, &stats, &line],
        )
        .await
        .map_err(text)?;
    store::drop_git_token(client, release_id).await.map_err(text)
}

/// A short class for a failed build, for the comparison with the platform's result.
fn error_class(reason: &str) -> &'static str {
    if reason.contains("timed out") || reason.contains("took longer") {
        "timeout"
    } else if reason.contains("printed more than") {
        "output_limit"
    } else if reason.starts_with("git ") || reason.contains("repository") {
        "clone"
    } else if reason.starts_with("docker ") || reason.contains("railpack") {
        "build"
    } else {
        "other"
    }
}

/// A failed shadow build: the reason, its class and how long it ran, and the token is gone.
async fn fail_shadow(
    client: &Client,
    release_id: i64,
    reason: &str,
    seconds: f64,
) -> Result<(), String> {
    fail_release(client, release_id, reason).await?;
    let stats = serde_json::json!({ "seconds": seconds, "error_class": error_class(reason) });
    client
        .execute(
            "UPDATE engine.releases SET build_stats = $2 WHERE id = $1",
            &[&release_id, &stats],
        )
        .await
        .map_err(text)?;
    store::drop_git_token(client, release_id).await.map_err(text)
}

/// How many normal releases are queued and building.
async fn normal_builds(client: &Client) -> Result<(i64, i64), String> {
    let row = client
        .query_one(
            "SELECT count(*) FILTER (WHERE status = 'queued'),
                    count(*) FILTER (WHERE status = 'building')
             FROM engine.releases WHERE kind = 'normal' AND status IN ('queued', 'building')",
            &[],
        )
        .await
        .map_err(text)?;
    Ok((row.get(0), row.get(1)))
}

/// Resolves once a normal release is queued. A failed read counts as "not yet".
async fn normal_build_queued(client: &Client) {
    loop {
        sleep(SHADOW_POLL).await;
        if normal_builds(client).await.is_ok_and(|(queued, _)| shadow_must_yield(queued)) {
            return;
        }
    }
}

/// Whether a deploy that is not a preview waits for a build slot.
async fn real_build_queued(client: &Client) -> Result<bool, String> {
    let sql = "SELECT EXISTS (SELECT 1 FROM engine.releases WHERE kind = 'normal'
                   AND status = 'queued' AND NOT starts_with(workload_id, $1))";
    let row = client.query_one(sql, &[&PREVIEW_PREFIX]).await.map_err(text)?;
    Ok(row.get(0))
}

/// Resolves once [`real_build_queued`] and no slot is free. A failed read counts as "not yet".
async fn real_build_waits<R>(ctx: &Ctx<'_, R>) {
    loop {
        sleep(SHADOW_POLL).await;
        if ctx.builds.available_permits() == 0 && real_build_queued(ctx.client).await == Ok(true) {
            return;
        }
    }
}

/// A shadow release: built like any other (same limiter, build variables only), then measured and
/// its image removed. Nothing is started, no runtime variable is read, no route is touched.
///
/// It never slows a customer build: CPU weights cannot do that here (builds share one permit, and
/// a per-build weight needs a newer buildx and BuildKit than the engine can assume), so the shadow
/// build waits for an idle queue and is stopped and queued again when a customer build arrives.
async fn shadow_phase<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    pending: &Pending,
) -> Result<(), String> {
    // One shadow build at a time, whatever `ENGINE_BUILD_CONCURRENCY` is.
    let _only_shadow = ONE_SHADOW.acquire().await.map_err(text)?;
    if let Some(reason) = shadow_skip_reason(ctx).await? {
        return skip_shadow(ctx.client, pending.id, reason).await;
    }
    let _permit = ctx.builds.acquire().await.map_err(text)?;
    if let Some(reason) = shadow_skip_reason(ctx).await? {
        return skip_shadow(ctx.client, pending.id, reason).await; // it waited for the permit
    }
    set_status(ctx.client, pending.id, "building").await?;
    let started = Instant::now();
    let built = tokio::select! {
        built = logged(
            ctx.client,
            pending.id,
            |log| async move { build(ctx, workload, pending, &log).await },
        ) => built,
        // Dropping the build kills its client process, and BuildKit stops the build with it.
        () = normal_build_queued(ctx.client) => {
            let line = "stopped: a customer build is queued; this shadow build runs again later\n";
            ctx.client
                .execute(
                    "UPDATE engine.releases SET status = 'queued', log = log || $2 WHERE id = $1",
                    &[&pending.id, &line],
                )
                .await
                .map_err(text)?;
            return Ok(());
        }
    };
    let seconds = started.elapsed().as_secs_f64();
    let (tag, strategy) = match built {
        Ok(built) => built,
        Err(reason) => return fail_shadow(ctx.client, pending.id, &reason, seconds).await,
    };
    let image_bytes = match ctx.runtime.image_size(&tag).await {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            eprintln!("cannot read the size of {tag}: {error}");
            None
        }
    };
    if let Err(error) = ctx.runtime.remove_image(&tag).await {
        // The hourly cleanup removes it: it is in no release's image list.
        eprintln!("cannot remove the shadow image {tag}: {error}");
    }
    let stats = serde_json::json!({
        "seconds": seconds,
        "image_bytes": image_bytes,
        "strategy": strategy.name(),
    });
    ctx.client
        .execute(
            "UPDATE engine.releases SET status = 'shadowed', build_stats = $2, error = NULL,
                 finished_at = now() WHERE id = $1",
            &[&pending.id, &stats],
        )
        .await
        .map_err(text)?;
    store::drop_git_token(ctx.client, pending.id).await.map_err(text)
}

/// `spec.start_command` in place of the image's entrypoint and command (Docker drops the image's
/// command when an entrypoint is set). The command is one argument of the container's own shell.
fn start_entrypoint(command: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), command.into()]
}

/// Starts the new container, waits for it, moves the route, retires the old containers.
async fn deploy_phase<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    pending: &Pending,
) -> Result<(), String> {
    let Some(mut image) = pending.image.clone() else {
        return fail_release(ctx.client, pending.id, "the release has no image").await;
    };
    if let Some(spec) = &workload.spec.compose {
        return compose_work::deploy(ctx, workload, spec, pending.id, &image).await;
    }
    let Some(port) = workload.port.and_then(|port| u16::try_from(port).ok()) else {
        return fail_release(ctx.client, pending.id, "the workload has no port").await;
    };
    set_status(ctx.client, pending.id, "deploying").await?;

    let mut env = store::env_pairs(ctx.client, &workload.id).await.map_err(text)?;
    env.retain(|(key, _)| key != "PORT");
    env.push(("PORT".into(), port.to_string()));
    // As Coolify does: an app may show or tag its own version. A value the customer set wins.
    if !env.iter().any(|(key, _)| key == "SOURCE_COMMIT")
        && let Some(commit) =
            store::commit_of_image(ctx.client, &workload.id, &image).await.map_err(text)?
    {
        env.push(("SOURCE_COMMIT".into(), commit));
    }
    let limits = &workload.spec.limits;
    let health = &workload.spec.health;
    let memory_bytes = limits.memory_mb.and_then(|mb| i64::try_from(mb).ok()?.checked_mul(1 << 20));
    let database = workload.spec.database.as_ref();
    let mut secrets: Vec<String> =
        database.and_then(|database| link::password(database, &env)).into_iter().collect();
    let networks = match link::attach(ctx, workload, &mut env, &mut secrets).await {
        Ok(networks) => networks,
        Err(reason) => return fail_release(ctx.client, pending.id, &reason).await,
    };
    // A database is deployed from its major's tag once; restarts and recoveries reuse the digest.
    if database.is_some() && !image.contains('@') {
        image = match ctx.runtime.pull_latest(&image).await {
            Ok(pinned) => pinned,
            Err(reason) => return fail_release(ctx.client, pending.id, &reason).await,
        };
        ctx.client
            .execute("UPDATE engine.releases SET image = $2 WHERE id = $1", &[&pending.id, &image])
            .await
            .map_err(text)?;
    }
    if database.is_none()
        && let Err(reason) = crate::registries::fetch(ctx, &workload.id, &image).await
    {
        return fail_release(ctx.client, pending.id, &reason).await;
    }
    let image_id = ctx.runtime.image_id(&image).await.ok();
    let publish_at = vpn_binding(ctx.runtime, workload).await;
    if database.is_some() {
        contract::dbjobs::record_vpn(ctx.client, pending.id, publish_at.map(|(_, port)| port))
            .await
            .map_err(text)?;
    }
    let plan = Plan {
        spec: ContainerSpec {
            name: format!("engine-{}-r{}", workload.id, pending.id),
            image: image.clone(),
            workload: workload.id.clone(),
            uid: workload.uid.clone(),
            release: pending.id,
            container_port: port,
            env,
            memory_bytes,
            nano_cpus: limits.cpus.map(|cpus| (cpus * 1e9) as i64),
            read_only: workload.spec.read_only,
            user: workload.spec.user.clone(),
            volumes: workload
                .spec
                .volumes
                .iter()
                .map(|v| (volume_name(&workload.id, &v.name), v.path.clone()))
                .collect(),
            command: database.map(|database| {
                let default = i64::try_from(ctx.config.policy.default_memory_mb << 20);
                database.command(memory_bytes.or(default.ok()).unwrap_or(i64::MAX))
            }),
            entrypoint: workload.spec.start_command.as_deref().map(start_entrypoint),
            shm_bytes: database.map(|_| DATABASE_SHM_BYTES),
            publish: database.is_none(),
            publish_at,
            networks,
            cgroup_parent: workload.spec.cgroup_parent.clone(),
        },
        probe: Probe::of(&workload.spec),
        secrets,
        timeout: Duration::from_secs(health.timeout_seconds),
        interval: Duration::from_millis(health.interval_ms),
        retries: health.retries,
        start_period: Duration::from_secs(health.start_period_secs),
        pre_deploy: workload.spec.pre_deploy.clone(),
        post_deploy: workload.spec.post_deploy.clone(),
    };
    let drain = Duration::from_secs(workload.spec.drain_seconds);

    let image = &image;
    let outcome = logged(ctx.client, pending.id, |log| async move {
        // Before anything stops or moves: a failure leaves the old release as it is.
        pre_deploy(ctx.runtime, &plan, &log).await?;
        if !plan.spec.volumes.is_empty() {
            return stateful::deploy(ctx, workload, pending.id, image, &plan, &log).await;
        }
        let started = start_and_wait(ctx.runtime, &plan, &log).await?;
        let upstream = started
            .route_upstream(workload.spec.client_ip_mode)
            .ok_or("the container has no published port")?;
        if let Err(error) = go_live(ctx.client, &workload.id, pending.id, image, &upstream).await {
            let _ = ctx.runtime.stop(&started.id, Duration::ZERO).await;
            return Err(error);
        }
        let _ = log.send("traffic moved to the new container".to_owned());
        let all = ctx.runtime.list().await.unwrap_or_default();
        let old: Vec<Instance> = all
            .into_iter()
            .filter(|instance| instance.workload == workload.id && instance.release != pending.id)
            .collect();
        retire(ctx.runtime, &old, drain, &log).await;
        Ok::<(), String>(())
    })
    .await;
    match outcome {
        Ok(()) => {
            if !contract::model::is_engine_image(image) {
                crate::registries::remember(ctx, pending.id, image, image_id).await;
            }
            prune_images(ctx).await;
            Ok(())
        }
        Err(reason) => fail_release(ctx.client, pending.id, &reason).await,
    }
}

/// Images of the newest releases, including the services' images of Compose releases.
async fn keep_images(
    client: &Client,
    keep: i64,
) -> Result<HashSet<String>, contract::store::Error> {
    let mut images = store::images_to_keep(client, keep).await?;
    images.extend(store::compose_to_keep(client, keep).await?.0);
    Ok(images)
}

/// Removes engine images no release needs. Waits while a build is running: its new image may not
/// be recorded yet.
pub(crate) async fn prune_images<R: Runtime>(ctx: &Ctx<'_, R>) {
    let policy = &ctx.config.policy;
    let keep = match store::builds_running(ctx.client).await {
        Ok(0) => keep_images(ctx.client, policy.keep_images).await,
        Ok(_) => return,
        Err(error) => Err(error),
    };
    match keep {
        Ok(keep) => match ctx.runtime.prune_images(&keep).await {
            Ok(removed) if removed.is_empty() => {}
            Ok(removed) => {
                eprintln!("removed {} unused image tag(s)", removed.len());
                // A rollback must not be offered a release whose image is gone.
                if let Err(error) = store::mark_images_purged(ctx.client, &removed).await {
                    eprintln!("cannot record the removed images: {error}");
                }
            }
            Err(error) => eprintln!("image cleanup failed: {error}"),
        },
        Err(error) => eprintln!("image cleanup skipped: {error}"),
    }
}

/// The hourly cleanup: old images, old release logs, old audit entries, the build cache.
pub async fn housekeeping<R: Runtime>(ctx: &Ctx<'_, R>) {
    let policy = &ctx.config.policy;
    prune_images(ctx).await;
    compose_work::housekeeping(ctx).await;
    match previews::housekeeping(ctx.client).await {
        Ok(0) => {}
        Ok(count) => eprintln!("removed {count} preview(s) nobody pushed to for days"),
        Err(error) => eprintln!("preview cleanup failed: {error}"),
    }
    if policy.keep_release_logs > 0 {
        match store::trim_release_logs(ctx.client, policy.keep_release_logs).await {
            Ok(0) => {}
            Ok(count) => eprintln!("emptied the log of {count} old release(s)"),
            Err(error) => eprintln!("release log cleanup failed: {error}"),
        }
    }
    if policy.audit_retention_days > 0 {
        match store::purge_audit(ctx.client, policy.audit_retention_days).await {
            Ok(0) => {}
            Ok(count) => eprintln!("deleted {count} old audit entr(ies)"),
            Err(error) => eprintln!("audit cleanup failed: {error}"),
        }
    }
    match contract::trash::purge_expired(ctx.client).await {
        Ok(0) => {}
        Ok(count) => eprintln!("{count} deleted workload(s) can no longer be brought back"),
        Err(error) => eprintln!("trash cleanup failed: {error}"),
    }
    if let Err(error) = builder::prune_cache(policy.build_cache_mb, &ctx.config.tools).await {
        eprintln!("build cache cleanup failed: {error}");
    }
}

/// Points the workload's routes at the new container and records the release as live. Reads the
/// workload again: its hosts may have changed while the build ran.
pub(crate) async fn go_live(
    client: &Client,
    workload_id: &str,
    release_id: i64,
    image: &str,
    upstream: &str,
) -> Result<(), String> {
    let Some(workload) = store::get_workload(client, workload_id).await.map_err(text)? else {
        return Err("the workload was deleted during the deploy".into());
    };
    let table = workload.hosts.iter().map(|h| (h.clone(), vec![upstream.to_owned()])).collect();
    go_live_table(client, workload_id, release_id, image, table).await
}

/// [`go_live`] for a route table that is already known (host -> upstreams).
pub(crate) async fn go_live_table(
    client: &Client,
    workload_id: &str,
    release_id: i64,
    image: &str,
    table: BTreeMap<String, Vec<String>>,
) -> Result<(), String> {
    let Some(workload) = store::get_workload(client, workload_id).await.map_err(text)? else {
        return Err("the workload was deleted during the deploy".into());
    };
    sync_route_table(client, workload_id, &table).await?;
    // One statement: the statuses and `current_release` change together or not at all, so a
    // crash never leaves them disagreeing about which release is live.
    client
        .execute(
            "WITH old AS (
                 UPDATE engine.releases
                    SET status = 'superseded', finished_at = COALESCE(finished_at, now())
                  WHERE workload_id = $1 AND status = 'live' AND id <> $3
             ), new AS (
                 UPDATE engine.releases SET status = 'live', error = NULL, finished_at = now()
                  WHERE id = $3
             )
             UPDATE engine.workloads SET image = $2, current_release = $3, observed_generation = $4
             WHERE id = $1",
            &[&workload_id, &image, &release_id, &workload.generation],
        )
        .await
        .map_err(text)?;
    Ok(())
}

pub async fn remove_compose_project<R: Runtime>(ctx: &Ctx<'_, R>, workload_id: &str) {
    compose_work::remove_project(ctx, workload_id).await;
}

// --- routes and convergence ------------------------------------------------------------------

/// Makes the routes this workload owns exactly `hosts` -> `upstreams`. Only rows the workload
/// owns are changed: a host that belongs to someone else is left alone.
pub(crate) async fn sync_routes(
    client: &Client,
    workload_id: &str,
    hosts: &[String],
    upstreams: &[String],
) -> Result<(), String> {
    let table = hosts.iter().map(|host| (host.clone(), upstreams.to_vec())).collect();
    sync_route_table(client, workload_id, &table).await
}

/// [`sync_routes`] with an upstream list per host.
pub(crate) async fn sync_route_table(
    client: &Client,
    workload_id: &str,
    table: &BTreeMap<String, Vec<String>>,
) -> Result<(), String> {
    for (host, upstreams) in table {
        client
            .execute(
                "INSERT INTO engine.routes (host, upstreams, workload_id) VALUES ($1, $2, $3)
                 ON CONFLICT (host) DO UPDATE
                    SET upstreams = EXCLUDED.upstreams, updated_at = now()
                  WHERE engine.routes.workload_id = EXCLUDED.workload_id
                    AND engine.routes.upstreams IS DISTINCT FROM EXCLUDED.upstreams",
                &[host, upstreams, &workload_id],
            )
            .await
            .map_err(text)?;
    }
    let hosts: Vec<&String> = table.keys().collect();
    client
        .execute(
            "DELETE FROM engine.routes WHERE workload_id = $1 AND NOT (host = ANY($2))",
            &[&workload_id, &hosts],
        )
        .await
        .map_err(text)?;
    Ok(())
}

/// Brings one workload's containers and routes in line with its desired state.
pub async fn converge_job<R: Runtime>(ctx: &Ctx<'_, R>, workload_id: &str) {
    if let Err(error) = converge(ctx, workload_id).await {
        eprintln!("converging {workload_id} failed: {error}");
    }
}

async fn converge<R: Runtime>(ctx: &Ctx<'_, R>, workload_id: &str) -> Result<(), String> {
    let client = ctx.client;
    let Some(workload) = store::get_workload(client, workload_id).await.map_err(text)? else {
        return Ok(());
    };
    if !workload.spec.volumes.is_empty() && workload.replicas > 0 {
        stateful::restore(ctx, &workload).await?;
    }
    let instances: Vec<Instance> = ctx
        .runtime
        .list()
        .await?
        .into_iter()
        .filter(|instance| instance.workload == workload.id)
        .collect();
    let latest: Option<String> = client
        .query_opt(
            "SELECT status FROM engine.releases WHERE workload_id = $1 AND kind = 'normal'
             ORDER BY id DESC LIMIT 1",
            &[&workload_id],
        )
        .await
        .map_err(text)?
        .map(|row| row.get(0));
    let view = view(&workload, latest);

    if let Some(spec) = &workload.spec.compose {
        if !compose_work::converge(ctx, &workload, spec, &view).await? {
            return Ok(());
        }
    } else if workload.replicas <= 0 {
        let grace = if workload.spec.volumes.is_empty() {
            STOP_GRACE
        } else {
            stateful::grace(&workload.spec)
        };
        for instance in &instances {
            ctx.runtime.stop(&instance.id, grace).await?;
        }
        sync_routes(client, workload_id, &[], &[]).await?;
    } else {
        let upstreams = plan::desired_upstreams(&view, &instances);
        if !plan::served(&view, &instances) {
            if view.latest_release.as_deref() == Some("live") && !workload.image.is_empty() {
                // Checked here, so that a missing pool is tried again: a failed release is not.
                if let Some(slice) = &workload.spec.cgroup_parent {
                    ctx.runtime.check_pool(slice).await?;
                }
                eprintln!("{workload_id}: the container is gone, redeploying the live image");
                store::enqueue_image(client, workload_id, &workload.image, "recovery")
                    .await
                    .map_err(text)?;
                return Ok(()); // the new release is picked up by the next pass
            }
        } else {
            for leftover in plan::leftovers(&view, &instances) {
                ctx.runtime.stop(&leftover.id, STOP_GRACE).await?;
            }
            sync_routes(client, workload_id, &workload.hosts, &upstreams).await?;
        }
    }
    client
        .execute(
            "UPDATE engine.workloads SET observed_generation = $2
             WHERE id = $1 AND observed_generation <> $2",
            &[&workload_id, &workload.generation],
        )
        .await
        .map_err(text)?;
    Ok(())
}

/// Where a database with VPN access is published. A database starts without it, with a warning,
/// rather than not at all.
async fn vpn_binding<R: Runtime>(runtime: &R, workload: &Workload) -> Option<(IpAddr, u16)> {
    let port = workload.spec.vpn_port?;
    // Checked at the start of the daemon; unset publishes nothing.
    let address = contract::bind::vpn_address_from_env().ok().flatten()?;
    let skip = |why: String| {
        eprintln!("{}: not published on the VPN address {address}: {why}", workload.id);
        None
    };
    // The VPN interface may not be up.
    if let Err(error) = std::net::TcpListener::bind((address, 0)) {
        return skip(format!("this node does not have the address ({error})"));
    }
    // Containers of that network would reach the port.
    match runtime.network_subnets().await {
        Ok(networks) => match networks.iter().find(|(_, subnet)| in_subnet(address, subnet)) {
            Some((name, _)) => skip(format!("it is inside the Docker network {name}")),
            None => Some((address, port)),
        },
        Err(error) => skip(format!("cannot read the Docker networks: {error}")),
    }
}

fn in_subnet(address: IpAddr, subnet: &str) -> bool {
    let Some((base, bits)) = subnet.split_once('/') else { return false };
    let (Ok(base), Ok(bits)) = (base.parse::<IpAddr>(), bits.parse::<u32>()) else { return false };
    match (address, base) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let shift = 32u32.saturating_sub(bits);
            (u32::from(a) ^ u32::from(b)).checked_shr(shift).unwrap_or(0) == 0
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let shift = 128u32.saturating_sub(bits);
            (u128::from(a) ^ u128::from(b)).checked_shr(shift).unwrap_or(0) == 0
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use contract::git::Credential;

    /// Needs `ENGINE_TEST_DATABASE_URL`. The encryption key is read once per process, so the test
    /// runs itself again in a child that has one.
    #[tokio::test]
    async fn a_one_off_token_wins_over_the_stored_one_which_stays_with_its_workload_and_host() {
        const TEST: &str = "work::tests::a_one_off_token_wins_over_the_stored_one_which_stays_with_its_workload_and_host";
        let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else { return };
        if std::env::var_os("ENGINE_SECRET_KEY_FILE").is_none() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("key");
            std::fs::write(&file, "5c".repeat(32)).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env("ENGINE_SECRET_KEY_FILE", file)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let mut client = contract::connect(&url).await.unwrap();
        contract::migrate(&mut client).await.unwrap();
        let (own, other) = ("git-access-own", "git-access-other");
        for id in [own, other] {
            client.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await.unwrap();
            let sql = "INSERT INTO engine.workloads (id, image) VALUES ($1, '')";
            client.execute(sql, &[&id]).await.unwrap();
        }
        contract::git::set_token(&client, own, "github.com:443", "stored-token").await.unwrap();
        let repo = "https://github.com/o/a.git";
        let access = async |id: &str, release, url: &str| {
            let (access, one_off) = super::git_access(&client, id, release, url).await.unwrap();
            let token = access.map(|access| match access {
                Credential::Token(token) => token,
                Credential::Ssh { .. } => panic!("no key was made"),
            });
            (token, one_off)
        };
        let plain = contract::store::enqueue_build(&client, own, None).await.unwrap().id;
        assert_eq!(access(own, plain, repo).await, (Some("stored-token".into()), false));
        assert_eq!(access(own, plain, "https://evil.example/a.git").await, (None, false));
        assert_eq!(access(own, plain, "https://github.com:8443/a.git").await, (None, false));
        assert_eq!(access(other, plain, repo).await, (None, false));
        let with = contract::store::enqueue_build_with_token(
            &client,
            own,
            None,
            Some("once"),
            None,
            false,
        )
        .await
        .unwrap()
        .id;
        assert_eq!(access(own, with, repo).await, (Some("once".into()), true));
        for id in [own, other] {
            client.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await.unwrap();
        }
    }

    #[test]
    fn a_start_command_is_one_argument_of_the_containers_shell() {
        let command = r#"echo 'a b' "$(id)"; exec x"#;
        assert_eq!(super::start_entrypoint(command), ["/bin/sh", "-c", command]);
    }

    use super::log_tail;
    use super::{error_class, host_loaded, shadow_may_start, shadow_must_yield};

    #[test]
    fn a_shadow_build_starts_only_on_an_idle_customer_queue() {
        assert!(shadow_may_start(0, 0));
        assert!(!shadow_may_start(1, 0));
        assert!(!shadow_may_start(0, 1));
        assert!(!shadow_may_start(3, 2));
    }

    #[test]
    fn a_running_shadow_build_yields_to_a_queued_customer_build_only() {
        assert!(!shadow_must_yield(0));
        assert!(shadow_must_yield(1));
    }

    #[test]
    fn a_loaded_host_skips_shadow_builds_unless_the_check_is_off() {
        assert!(host_loaded(3.0, 2.0));
        assert!(!host_loaded(1.0, 2.0));
        assert!(!host_loaded(99.0, 0.0));
    }

    #[test]
    fn failures_get_a_short_class() {
        assert_eq!(error_class("git clone failed: exit status: 128"), "clone");
        assert_eq!(error_class("the repository host does not resolve"), "clone");
        assert_eq!(error_class("docker buildx build failed: exit status: 1"), "build");
        assert_eq!(error_class("the build took longer than 1800 s and was stopped"), "timeout");
        assert_eq!(
            error_class("docker buildx build printed more than 64 MiB and was stopped"),
            "output_limit"
        );
        assert_eq!(error_class("disk full"), "other");
    }

    #[test]
    fn the_end_of_a_long_log_starts_at_a_line_and_never_inside_a_character() {
        assert_eq!(log_tail("short\n", 10), "short\n");
        assert_eq!(log_tail("one\ntwo\nthree\n", 9), "three\n");
        assert_eq!(log_tail("ğğğğ", 3), "ğ");
        assert_eq!(log_tail("0123456789\n", 5), "6789\n");
    }

    #[test]
    fn a_vpn_address_inside_a_docker_network_is_recognised() {
        let inside = |ip: &str, net| super::in_subnet(ip.parse().unwrap(), net);
        assert!(inside("172.18.0.1", "172.18.0.0/16") && inside("fd00::1", "fd00::/64"));
        assert!(!inside("172.19.0.1", "172.18.0.0/16") && !inside("10.0.0.1", "fd00::/8"));
    }
}
