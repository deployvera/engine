// SPDX-License-Identifier: FSL-1.1-ALv2
//! The jobs of Compose workloads: build (clone, resolve, validate, build, pin), deploy (`up` in
//! place, then routes), converge (stop, start, routes) and removal. The pure parts are in
//! [`crate::compose`] and [`crate::compose_policy`]; the engine runs only the file it wrote.

use crate::compose::{desired_routes, pick_subnet, pool_range, project_name};
use crate::compose_policy::{self, Policy};
use crate::plan::WorkloadView;
use crate::runtime::Runtime;
use crate::work::{Ctx, fail_release, logged, prune_images, set_status, sync_route_table, text};
use builder::compose as dc;
use builder::{Build, BuildOptions, Log, Strategy};
use contract::model::{ComposeSpec, Source, Workload, valid_build_key};
use contract::store;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::unbounded_channel;

/// How long `up --wait` waits for the services to run (and be healthy, where they say how).
const UP_WAIT_SECS: u64 = 300;

pub fn is_compose(workload: &Workload) -> bool {
    workload.spec.compose.is_some()
}

fn root(ctx: &Ctx<'_, impl Runtime>, workload: &str) -> PathBuf {
    ctx.config.work_dir.join("compose").join(workload)
}

/// Variables `${NAME}` may read: the workload's runtime variables, without the ones Compose itself
/// reads from the environment.
fn interpolation(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    pairs
        .into_iter()
        .filter(|(name, _)| valid_build_key(name) && !name.starts_with("COMPOSE_"))
        .collect()
}

/// Clones, resolves, validates, builds and pins. Returns the marker stored as the release's image.
pub async fn build<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    release: i64,
    source_ref: Option<&str>,
    log: &Log,
) -> Result<String, String> {
    let (Some(spec), Some(Source::Git { url, git_ref, .. })) =
        (&workload.spec.compose, &workload.source)
    else {
        return Err("a Compose workload needs a git source".into());
    };
    let dir = root(ctx, &workload.id).join(release.to_string());
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let outcome =
        build_in(ctx, workload, spec, (url, source_ref.or(git_ref.as_deref())), &dir, release, log)
            .await;
    if outcome.is_err() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    outcome
}

async fn build_in<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    spec: &ComposeSpec,
    (url, requested): (&str, Option<&str>),
    dir: &Path,
    release: i64,
    log: &Log,
) -> Result<String, String> {
    let scratch = tempfile::Builder::new()
        .prefix("build-")
        .tempdir_in(&ctx.config.work_dir)
        .map_err(|error| format!("cannot create a build directory: {error}"))?;
    let source = dir.join("src");
    tokio::fs::create_dir_all(dir).await.map_err(text)?;
    let token = store::git_token(ctx.client, release).await.map_err(text)?;
    let fetched = builder::fetch_git_with_token(
        url,
        requested,
        &source,
        token.as_deref(),
        &ctx.config.tools,
        log,
    )
    .await;
    if token.is_some() {
        store::drop_git_token(ctx.client, release).await.map_err(text)?;
    }
    let commit = fetched?;
    let _ = log.send(format!("commit {commit}"));
    ctx.client
        .execute("UPDATE engine.releases SET source_ref = $2 WHERE id = $1", &[&release, &commit])
        .await
        .map_err(text)?;
    // Nothing needs the history, and the sandbox must not receive it.
    let _ = tokio::fs::remove_dir_all(source.join(".git")).await;
    let checkout = tokio::fs::canonicalize(&source).await.map_err(text)?;

    let project = project_name(&workload.id);
    let variables = interpolation(store::env_pairs(ctx.client, &workload.id).await.map_err(text)?);
    let model = dc::resolve(
        &checkout,
        &spec.file,
        &project,
        &variables,
        scratch.path(),
        &ctx.config.tools,
        log,
    )
    .await?;

    let routed: Vec<String> = spec.routes.iter().map(|route| route.service.clone()).collect();
    let policy = Policy {
        project: &project,
        workload: &workload.id,
        release,
        mount_root: dc::SANDBOX_ROOT,
        checkout: &checkout.to_string_lossy(),
        routed: &routed,
        memory_total_mb: workload.spec.limits.memory_mb,
        cpus_total: workload.spec.limits.cpus,
        default_memory_mb: ctx.config.policy.default_memory_mb,
        pids_limit: ctx.config.policy.pids_limit,
    };
    let mut sanitized = compose_policy::sanitize(&model, &policy)
        .map_err(|errors| format!("the Compose file was refused:\n- {}", errors.join("\n- ")))?;
    let _ = log.send(format!(
        "compose file accepted: {} service(s), {} to build, {} to pull",
        sanitized.file["services"].as_object().map_or(0, |services| services.len()),
        sanitized.builds.len(),
        sanitized.pulls.len()
    ));

    let build_limits = &workload.spec.build;
    for service in &sanitized.builds {
        let context = match &service.context {
            Some(relative) => checkout.join(relative),
            None => checkout.clone(),
        };
        let request = Build {
            context: &context,
            tag: &service.image,
            strategy: Some(Strategy::Dockerfile),
            scratch: scratch.path(),
            secrets: &[],
            options: BuildOptions {
                base_directory: None,
                dockerfile: service.dockerfile.as_deref(),
                memory_mb: build_limits.memory_mb,
                cpus: build_limits.cpus,
                args: &service.args,
                target: service.target.as_deref(),
                publish_directory: None,
                spa: false,
                install_command: None,
                build_command: None,
                start_command: None,
            },
        };
        let _ = log.send(format!("building service {}", service.service));
        builder::build(&request, &ctx.config.tools, log).await?;
    }
    if let Err(error) =
        builder::prune_cache(ctx.config.policy.build_cache_mb, &ctx.config.tools).await
    {
        eprintln!("build cache cleanup failed: {error}");
    }

    let mut images = serde_json::Map::new();
    let to_pin: Vec<(String, String)> = sanitized
        .builds
        .iter()
        .map(|b| (b.service.clone(), b.image.clone()))
        .chain(sanitized.pulls.iter().cloned())
        .collect();
    for (service, image) in to_pin {
        let pinned = ctx.runtime.pin_image(&image).await?;
        let _ = log.send(format!("{service}: {} ({})", pinned.reference, pinned.id));
        sanitized.file["services"][&service]["image"] = json!(pinned.reference);
        images.insert(service, json!({ "ref": pinned.reference, "id": pinned.id }));
    }
    let hash = dc::model_hash(&sanitized.file);
    let stored = json!({
        "hash": hash,
        "checkout": release.to_string(),
        "images": images,
        "file": sanitized.file,
    });
    store::set_release_compose(ctx.client, &workload.id, release, &stored).await.map_err(text)?;
    Ok(format!("compose:{}", &hash[..16]))
}

/// Runs the pinned file in place, waits for it, and only then moves the routes.
pub async fn deploy<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    spec: &ComposeSpec,
    release: i64,
    image: &str,
) -> Result<(), String> {
    set_status(ctx.client, release, "deploying").await?;
    let Some(stored) = store::release_compose(ctx.client, release).await.map_err(text)? else {
        return fail_release(ctx.client, release, "the release has no Compose file").await;
    };
    let workload_root = root(ctx, &workload.id);
    let outcome = logged(ctx.client, release, |log| async move {
        let checkout = stored["checkout"].as_str().ok_or("the release has no checkout")?;
        if !workload_root.join(checkout).join("src").is_dir() {
            return Err(format!(
                "the checkout of release {checkout} was removed; build the commit again"
            ));
        }
        if let Some(slice) = &workload.spec.cgroup_parent {
            ctx.runtime.check_pool(slice).await?;
        }
        let mut file = stored["file"].clone();
        set_pool(&mut file, workload.spec.cgroup_parent.as_deref());
        let project = project_name(&workload.id);
        prepare(ctx, &mut file, &project, release).await?;
        let path = workload_root.join("engine.compose.json");
        write_private(&path, &file.to_string()).await?;
        if !spec.routes.is_empty() {
            ctx.runtime.ensure_edge_network().await?;
        }
        let _ = log.send("starting the stack in place (not blue/green)".to_owned());
        dc::up(&project, &path, UP_WAIT_SECS, &ctx.config.tools, &log).await?;

        let containers: Vec<_> = ctx
            .runtime
            .compose_containers()
            .await?
            .into_iter()
            .filter(|c| c.workload == workload.id)
            .collect();
        let table = desired_routes(&workload.id, &spec.routes, &containers);
        if let Some(missing) = spec
            .routes
            .iter()
            .find(|route| route.hosts.iter().any(|host| !table.contains_key(host)))
        {
            return Err(format!(
                "service {} is not running on the edge network, so {} cannot be routed",
                missing.service,
                missing.hosts.join(", ")
            ));
        }
        crate::work::go_live_table(ctx.client, &workload.id, release, image, table).await?;
        let _ = log.send("routes moved to the new stack".to_owned());
        Ok::<(), String>(())
    })
    .await;
    match outcome {
        Ok(()) => {
            prune_images(ctx).await;
            Ok(())
        }
        Err(reason) => fail_release(ctx.client, release, &reason).await,
    }
}

/// Puts every service of the file in the workload's resource pool. The stored file never names one
/// ([`crate::compose_policy`] refuses it), so a restart or rollback gets today's pool.
fn set_pool(file: &mut Value, slice: Option<&str>) {
    let (Some(slice), Some(services)) = (slice, file["services"].as_object_mut()) else { return };
    for service in services.values_mut() {
        service["cgroup_parent"] = json!(slice);
    }
}

/// Last changes before the file runs: this release's label and the project network's subnet.
async fn prepare<R: Runtime>(
    ctx: &Ctx<'_, R>,
    file: &mut Value,
    project: &str,
    release: i64,
) -> Result<(), String> {
    if let Some(services) = file["services"].as_object_mut() {
        for service in services.values_mut() {
            service["labels"]["engine.release"] = json!(release.to_string());
        }
    }
    let pool = pool_range(&ctx.config.policy.compose_pool)?;
    let used = ctx.runtime.network_subnets().await?;
    let subnet = pick_subnet(pool, &used, project)?;
    file["networks"]["default"]["ipam"] = json!({ "config": [{ "subnet": subnet }] });
    Ok(())
}

/// The file holds interpolated values, so only the controller may read it.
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
    .map_err(|error| format!("cannot write the Compose file: {error}"))
}

/// Runs a Compose command outside a release and prints what it says.
async fn quietly<F, Fut>(what: &str, work: F) -> Result<(), String>
where
    F: FnOnce(Log) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let (log, mut lines) = unbounded_channel();
    let result = work(log).await;
    while let Ok(line) = lines.try_recv() {
        eprintln!("{what}: {line}");
    }
    result
}

/// Brings a Compose workload in line with its desired state. `Ok(false)` means a job was queued
/// or the stack was just started: the generation is not marked as seen yet.
pub async fn converge<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    spec: &ComposeSpec,
    view: &WorkloadView,
) -> Result<bool, String> {
    let (client, tools) = (ctx.client, &ctx.config.tools);
    let project = project_name(&workload.id);
    let project = project.as_str();
    let mine: Vec<_> = ctx
        .runtime
        .compose_containers()
        .await?
        .into_iter()
        .filter(|c| c.workload == workload.id)
        .collect();
    let running = mine.iter().any(|c| c.running);
    if workload.replicas <= 0 {
        if running {
            quietly(project, |log| async move { dc::stop(project, tools, &log).await }).await?;
        }
        sync_route_table(client, &workload.id, &BTreeMap::new()).await?;
    } else if !running {
        // Also before a redeploy: that would leave a failed release, which nothing tries again.
        if let Some(slice) = &workload.spec.cgroup_parent {
            ctx.runtime.check_pool(slice).await?;
        }
        if !mine.is_empty() {
            quietly(project, |log| async move { dc::start(project, tools, &log).await }).await?;
            return Ok(false);
        }
        let live = view.latest_release.as_deref() == Some("live");
        if let (true, Some(current)) = (live, workload.current_release) {
            eprintln!("{}: the stack is gone, deploying the live release again", workload.id);
            store::enqueue_compose_copy(client, &workload.id, current, "recovery")
                .await
                .map_err(text)?;
        }
        return Ok(false);
    } else {
        let table = desired_routes(&workload.id, &spec.routes, &mine);
        sync_route_table(client, &workload.id, &table).await?;
    }
    Ok(true)
}

/// Takes down the project of a deleted workload; its volumes only when a purge was asked for.
pub async fn remove_project<R: Runtime>(ctx: &Ctx<'_, R>, workload_id: &str) {
    let tools = &ctx.config.tools;
    let purge = store::take_compose_purge(ctx.client, workload_id).await.unwrap_or(false);
    let project = project_name(workload_id);
    let project = project.as_str();
    let result =
        quietly(project, |log| async move { dc::down(project, purge, tools, &log).await }).await;
    match result {
        Ok(()) => {
            let _ = tokio::fs::remove_dir_all(root(ctx, workload_id)).await;
            eprintln!(
                "removed the Compose project of {workload_id}{}",
                if purge { " and its volumes" } else { "" }
            );
        }
        Err(error) => {
            eprintln!("cannot remove the Compose project of {workload_id}: {error}");
            if purge {
                let _ = store::request_compose_purge(ctx.client, workload_id).await;
            }
        }
    }
}

/// Hourly: checkouts no kept release needs, and purge requests whose containers are already gone.
pub async fn housekeeping<R: Runtime>(ctx: &Ctx<'_, R>) {
    // A checkout that is being built is not recorded yet.
    if !matches!(store::builds_running(ctx.client).await, Ok(0)) {
        return;
    }
    let keep = match store::compose_to_keep(ctx.client, ctx.config.policy.keep_images).await {
        Ok((_, checkouts)) => checkouts,
        Err(error) => return eprintln!("checkout cleanup skipped: {error}"),
    };
    let base = ctx.config.work_dir.join("compose");
    let Ok(mut workloads) = tokio::fs::read_dir(&base).await else { return };
    while let Ok(Some(entry)) = workloads.next_entry().await {
        let workload = entry.file_name().to_string_lossy().into_owned();
        let Ok(mut releases) = tokio::fs::read_dir(entry.path()).await else { continue };
        while let Ok(Some(release)) = releases.next_entry().await {
            let name = release.file_name().to_string_lossy().into_owned();
            if name.parse::<i64>().is_ok() && !keep.contains(&(workload.clone(), name)) {
                let _ = tokio::fs::remove_dir_all(release.path()).await;
            }
        }
    }
    let orphans = ctx
        .client
        .query(
            "SELECT workload_id FROM engine.compose_purge p
             WHERE NOT EXISTS (SELECT 1 FROM engine.workloads w WHERE w.id = p.workload_id)",
            &[],
        )
        .await;
    for row in orphans.unwrap_or_default() {
        let id: String = row.get(0);
        remove_project(ctx, &id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_service_runs_in_the_workloads_pool_and_none_without_one() {
        let stored = json!({ "services": { "web": { "image": "a" }, "db": { "image": "b" } } });
        let mut file = stored.clone();
        set_pool(&mut file, None);
        assert_eq!(file, stored);
        set_pool(&mut file, Some("x.slice"));
        for service in ["web", "db"] {
            assert_eq!(file["services"][service]["cgroup_parent"], "x.slice");
        }
    }
}
