// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deploys of a workload with volumes: stop, then start, never two containers on a volume.
//!
//! The old container is stopped but kept until the new one serves, so going back to it is a
//! start of the very same container. `workloads.current_release` (written in one statement with
//! the release statuses) is the commit point: [`restore`] removes every other container and
//! starts that one, which is also how a controller that crashed at any step recovers.

use crate::runtime::{Instance, Runtime};
use crate::sleep::start_and_check;
use crate::swap::{Plan, Probe, STOP_GRACE, start_and_wait};
use crate::work::{Ctx, go_live, sync_routes, text};
use builder::Log;
use contract::model::{Spec, Workload};
use contract::store;
use std::time::Duration;

/// How long a container with data gets to shut down: the drain time of its spec, at least the
/// usual grace.
pub(crate) fn grace(spec: &Spec) -> Duration {
    STOP_GRACE.max(Duration::from_secs(spec.drain_seconds))
}

async fn instances<R: Runtime>(ctx: &Ctx<'_, R>, workload: &str) -> Result<Vec<Instance>, String> {
    let all = ctx.runtime.list().await?;
    Ok(all.into_iter().filter(|instance| instance.workload == workload).collect())
}

/// Removes every container but the current release's and, unless the workload is stopped, starts
/// that one. Returns it when it was asked to run and exists. An error leaves nothing started.
pub(crate) async fn restore<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
) -> Result<Option<Instance>, String> {
    let mut current = None;
    for instance in instances(ctx, &workload.id).await? {
        if Some(instance.release) == workload.current_release {
            current = Some(instance);
        } else {
            ctx.runtime.stop(&instance.id, grace(&workload.spec)).await?;
        }
    }
    match current {
        Some(kept) if workload.replicas > 0 && !kept.running => {
            ctx.runtime.resume(&kept).await.map(Some)
        }
        kept => Ok(kept.filter(|_| workload.replicas > 0)),
    }
}

/// Stops the old container, starts the new one and moves the route. When anything fails the old
/// release is started again and the error returned.
pub(crate) async fn deploy<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    release: i64,
    image: &str,
    plan: &Plan,
    log: &Log,
) -> Result<(), String> {
    // Everything that can fail without touching the old container comes first.
    for path in ctx.runtime.prepare(&plan.spec).await? {
        let _ = log.send(format!(
            "WARNING: the image declares a volume at {path} that spec.volumes does not cover: \
             what is written there is lost at the next deploy"
        ));
    }
    if let Err(reason) = replace(ctx, workload, release, image, plan, log).await {
        return Err(match go_back(ctx, &workload.id, log).await {
            Ok(()) => reason,
            Err(error) => format!("{reason}; the previous release was not started: {error}"),
        });
    }
    for old in instances(ctx, &workload.id).await?.iter().filter(|i| i.release != release) {
        match ctx.runtime.stop(&old.id, Duration::ZERO).await {
            Ok(()) => {
                let _ = log.send(format!("removed the container of release {}", old.release));
            }
            // The next converge pass removes it.
            Err(error) => {
                let _ = log.send(format!("could not remove release {}: {error}", old.release));
            }
        }
    }
    Ok(())
}

async fn replace<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    release: i64,
    image: &str,
    plan: &Plan,
    log: &Log,
) -> Result<(), String> {
    for old in instances(ctx, &workload.id).await? {
        if Some(old.release) == workload.current_release {
            let _ = log.send(format!(
                "stopping release {} before the new one starts (volumes: no blue/green)",
                old.release
            ));
            ctx.runtime.halt(&old.id, grace(&workload.spec)).await?;
        } else {
            ctx.runtime.stop(&old.id, grace(&workload.spec)).await?;
        }
    }
    // `start` refuses while any container that is not stopped mounts one of the volumes.
    let started = start_and_wait(ctx.runtime, plan, log).await?;
    let upstream = match started.route_upstream(workload.spec.client_ip_mode) {
        Some(upstream) => upstream,
        // A database publishes no port; it has no hosts, so no route is written.
        None if workload.spec.database.is_some() => String::new(),
        None => return Err("the container has no published port".into()),
    };
    go_live(ctx.client, &workload.id, release, image, &upstream).await?;
    let _ = log.send("traffic moved to the new container".to_owned());
    Ok(())
}

/// Starts the previous release again after a failed deploy and routes to it.
async fn go_back<R: Runtime>(ctx: &Ctx<'_, R>, id: &str, log: &Log) -> Result<(), String> {
    // Read again: the workload may have been stopped or deleted meanwhile.
    let Some(workload) = store::get_workload(ctx.client, id).await.map_err(text)? else {
        return Ok(());
    };
    let Some(kept) = restore(ctx, &workload).await? else { return Ok(()) };
    let health = &workload.spec.health;
    let timeout = Duration::from_secs(health.timeout_seconds);
    let probe = Probe::of(&workload.spec);
    let healthy = start_and_check(ctx.runtime, &kept, &probe, timeout).await;
    // Routed either way: it is the live release, and the only one there is.
    if let Some(upstream) = kept.route_upstream(workload.spec.client_ip_mode) {
        sync_routes(ctx.client, id, &workload.hosts, &[upstream]).await?;
    }
    healthy?;
    let _ = log.send(format!("release {} is running again", kept.release));
    Ok(())
}
