// SPDX-License-Identifier: FSL-1.1-ALv2
//! Controller: makes the node match the desired state in Postgres.
//!
//! It reads the desired tables and the containers once, then acts when Postgres says
//! `NOTIFY engine_work` (a workload changed or a release was queued) or when a job finishes,
//! plus a slow resync as a safety net. There is no per-container polling. Each pass compares
//! wanted and existing state ([`plan`]) and runs the jobs that follow ([`work`]): build and deploy
//! queued releases with a health-gated swap ([`swap`]), converge replicas and routes, and remove
//! containers whose workload is gone. It also runs the workloads' scheduled tasks ([`tasks`]) and
//! the backups and restores of managed databases ([`backups`]).
//!
//! One controller runs per database (a session advisory lock enforces it). It runs on one thread:
//! jobs are futures polled together, not threads.

pub mod backups;
pub mod compose;
pub mod compose_policy;
pub mod compose_work;
pub mod config;
pub mod dbjobs;
pub mod disk;
pub mod facts;
pub mod host;
pub mod link;
pub mod offsite;
pub mod plan;
pub mod pool;
pub mod registries;
pub mod requests;
pub mod runtime;
pub mod sleep;
mod stateful;
pub mod stats;
pub mod swap;
pub mod tasks;
pub mod watch;
pub mod work;

use config::Config;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use plan::Action;
use runtime::Runtime;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep};
use watch::{SLOW_CALL, watched};
use work::Ctx;

/// Arbitrary constant: only one controller may hold it.
const LOCK_KEY: i64 = 0x656e_6769_6e63;

/// A converge pass that changes nothing (a host owned by someone else, say) would be planned again
/// the moment it ends; this keeps such a workload from spinning the loop.
const CONVERGE_COOLDOWN: Duration = Duration::from_secs(5);

/// The controller says it is alive at most this often (the status check allows several misses).
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

/// The `local` node row (disk, last seen) is refreshed at most this often; it runs `docker info`
/// and `df`.
const NODE_REFRESH_EVERY: Duration = Duration::from_secs(60);

/// The workload a job worked on, and whether it was a converge pass.
pub type Job<'a> = Pin<Box<dyn Future<Output = (String, bool)> + 'a>>;

/// Awaits `work` while the running jobs keep being polled; the jobs that end meanwhile are pushed to
/// `ended`. Everything the main loop awaits itself must go through here. All queries share one
/// database connection, which delivers replies in order and hands a reply over only when the
/// future that asked for it is polled: a job whose rows nobody collects holds up every reply
/// behind it, the loop's own included, and with the jobs polled only by the loop that is a
/// deadlock (the cause of 100 releases sitting in `deploying` while their containers ran).
pub async fn alongside<T>(
    jobs: &mut FuturesUnordered<Job<'_>>,
    ended: &mut Vec<(String, bool)>,
    work: impl Future<Output = T>,
) -> T {
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            Some(done) = jobs.next(), if !jobs.is_empty() => ended.push(done),
        }
    }
}

/// Runs until the database connection ends or a fatal problem occurs (the caller restarts it).
/// Scale to zero is on only when `ENGINE_SLEEP=true`.
pub async fn run<R: Runtime>(config: &Config, runtime: &R) -> Result<(), String> {
    run_with(config, runtime, sleep::Settings::from_env().as_ref()).await
}

/// [`run`] with scale to zero given explicitly (`None`: off).
pub async fn run_with<R: Runtime>(
    config: &Config,
    runtime: &R,
    sleeping: Option<&sleep::Settings>,
) -> Result<(), String> {
    let (client, mut notified) = contract::listen(&config.database_url).await?;
    contract::check(&client).await?;
    let locked: bool = client
        .query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK_KEY])
        .await
        .map_err(|error| error.to_string())?
        .get(0);
    if !locked {
        return Err("another controller is already running against this database".into());
    }
    client
        .batch_execute(&format!("LISTEN {}", contract::WORK_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;
    work::clean_work_dir(config).await?;
    let interrupted = work::fail_interrupted(&client).await?;
    if interrupted > 0 {
        eprintln!("marked {interrupted} interrupted release(s) as failed");
    }

    let builds = Semaphore::new(config.build_concurrency);
    let ctx = Ctx { client: &client, runtime, config, builds: &builds };
    tasks::recover(&ctx).await?;
    backups::recover(&ctx).await?;
    contract::dbjobs::recover(&client).await.map_err(|error| error.to_string())?;
    let mut in_flight: FuturesUnordered<Job<'_>> = FuturesUnordered::new();
    let mut busy: HashSet<String> = HashSet::new();
    let mut cooling: HashMap<String, Instant> = HashMap::new();
    eprintln!("controller running");
    let mut next_housekeeping = Instant::now();
    let mut next_heartbeat = Instant::now();
    let mut next_node_refresh = Instant::now();
    let mut known: HashSet<String> = HashSet::new();
    let mut missing_pools: BTreeMap<String, String> = BTreeMap::new();

    // LISTEN is active before the first read, so no change can fall between the two.
    loop {
        // Jobs that end while the loop awaits something; they stay `busy` until the end of the
        // pass, so a snapshot taken before they ended cannot plan their workload again.
        let mut ended: Vec<(String, bool)> = Vec::new();
        if Instant::now() >= next_housekeeping {
            let housekeeping = alongside(&mut in_flight, &mut ended, work::housekeeping(&ctx));
            watched("housekeeping", SLOW_CALL, housekeeping).await;
            next_housekeeping = Instant::now() + config.policy.housekeeping;
        }
        let reading = alongside(&mut in_flight, &mut ended, work::snapshot(&client, runtime));
        let snapshot =
            watched("reading the desired and observed state", SLOW_CALL, reading).await?;
        let now: HashSet<String> = snapshot.views.iter().map(|view| view.id.clone()).collect();
        for gone in known.difference(&now) {
            let volumes = alongside(&mut in_flight, &mut ended, runtime.volumes_of(gone)).await;
            match volumes {
                Ok(names) if names.is_empty() => {}
                Ok(names) => eprintln!("{gone} was deleted; its volumes are kept: {names:?}"),
                Err(error) => eprintln!("cannot list the volumes of {gone}: {error}"),
            }
        }
        known = now;
        if Instant::now() >= next_heartbeat {
            let docker = alongside(&mut in_flight, &mut ended, runtime.ping()).await;
            if let Err(error) = &docker {
                eprintln!("docker does not answer: {error}");
            }
            let detail = serde_json::json!({
                "jobs": in_flight.len(),
                "docker": docker.is_ok(),
                "missing_pools": missing_pools.len(),
            });
            let beat = contract::store::heartbeat(&client, "controller", &detail);
            if let Err(error) = alongside(&mut in_flight, &mut ended, beat).await {
                eprintln!("heartbeat failed: {error}");
            }
            next_heartbeat = Instant::now() + HEARTBEAT_EVERY;
        }
        if Instant::now() >= next_node_refresh {
            alongside(&mut in_flight, &mut ended, disk::refresh_node(&client)).await;
            let pools = pool::watch(&client, runtime, &mut missing_pools);
            if let Err(error) = alongside(&mut in_flight, &mut ended, pools).await {
                eprintln!("cannot check the resource pools: {error}");
            }
            let sick = work::report_sick(&client, runtime, &snapshot.views);
            if let Err(error) = alongside(&mut in_flight, &mut ended, sick).await {
                eprintln!("cannot report unhealthy containers: {error}");
            }
            let stranded = backups::reattach(&ctx, &busy);
            if let Err(error) = alongside(&mut in_flight, &mut ended, stranded).await {
                eprintln!("cannot finish an interrupted restore: {error}");
            }
            next_node_refresh = Instant::now() + NODE_REFRESH_EVERY;
        }
        cooling.retain(|_, until| *until > Instant::now());
        let mut skip: HashSet<String> = busy.iter().chain(cooling.keys()).cloned().collect();
        // Scheduled tasks first: a workload with a run must not be put to sleep below. A run is
        // a job of no workload: it blocks no deploy.
        let due = alongside(&mut in_flight, &mut ended, tasks::pass(&client));
        let mut until_tick = None;
        match watched("the scheduled task pass", SLOW_CALL, due).await {
            Ok(found) => {
                until_tick = found.next_minute;
                for run in found.runs {
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        tasks::run(ctx, run).await;
                        (String::new(), false)
                    }));
                }
            }
            Err(error) => eprintln!("scheduled task pass failed: {error}"),
        }
        let due = alongside(&mut in_flight, &mut ended, backups::pass(&client, &skip));
        match watched("the backup pass", SLOW_CALL, due).await {
            Ok(found) => {
                until_tick = until_tick.into_iter().chain(found.next_minute).min();
                for job in found.jobs {
                    let id = job.blocks();
                    skip.insert(id.clone());
                    busy.insert(id.clone());
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        backups::run(ctx, job).await;
                        (id, false)
                    }));
                }
            }
            Err(error) => eprintln!("backup pass failed: {error}"),
        }
        let due = alongside(&mut in_flight, &mut ended, contract::dbjobs::claim(&client, &skip));
        match watched("the database job pass", SLOW_CALL, due).await {
            Ok(found) => {
                for job in found {
                    // A new password restarts the database: nothing else touches it meanwhile.
                    let id = match job.kind {
                        contract::dbjobs::Kind::Rotate => job.workload.clone(),
                        contract::dbjobs::Kind::Stats => String::new(),
                    };
                    skip.insert(id.clone());
                    busy.insert(id.clone());
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        dbjobs::run(ctx, job).await;
                        (id, false)
                    }));
                }
            }
            Err(error) => eprintln!("database job pass failed: {error}"),
        }
        if let Some(settings) = sleeping {
            let reading =
                alongside(&mut in_flight, &mut ended, tasks::busy_workloads(&client)).await;
            let mut awake = busy.clone();
            awake.extend(reading?);
            let pass = alongside(
                &mut in_flight,
                &mut ended,
                sleep::pass(&client, settings, &snapshot, &awake),
            );
            match watched("the sleep pass", SLOW_CALL, pass).await {
                Ok(found) => {
                    skip.extend(found.skip);
                    for step in found.steps {
                        let id = step.id().to_owned();
                        busy.insert(id.clone());
                        let ctx = &ctx;
                        in_flight.push(Box::pin(async move {
                            sleep::run(ctx, step).await;
                            (id, false)
                        }));
                    }
                }
                Err(error) => eprintln!("sleep pass failed: {error}"),
            }
        }
        skip.extend(plan::being_removed(&snapshot.instances, &busy));
        let mut actions = plan::plan(
            &snapshot.views,
            &snapshot.pending,
            &snapshot.instances,
            &snapshot.routes,
            &skip,
        );
        actions.extend(compose::plan(
            &snapshot.views,
            &snapshot.pending,
            &snapshot.containers,
            &snapshot.routes,
            &skip,
        ));
        if !skip.contains(link::JOB)
            && link::out_of_sync(&snapshot.views, &snapshot.instances, &snapshot.link_networks)
        {
            actions.push(Action::SyncLinks);
        }
        for action in actions {
            match action {
                Action::SyncLinks => {
                    busy.insert(link::JOB.to_owned());
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        if let Err(error) = link::sync(ctx).await {
                            eprintln!("bringing the database links in line failed: {error}");
                        }
                        (link::JOB.to_owned(), true)
                    }));
                }
                Action::RemoveOrphan(id) if skip.contains(&id) => {} // being removed, or just failed
                // Jobs, not awaited here: stopping containers takes long, and the loop would start
                // nothing else meanwhile. `true`: a removal that failed is not retried at once.
                Action::RemoveOrphan(id) => {
                    busy.insert(id.clone());
                    in_flight.push(Box::pin(async move {
                        work::remove_orphan(runtime, &id).await;
                        (id, true)
                    }));
                }
                Action::RemoveComposeProject(id) => {
                    busy.insert(id.clone());
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        work::remove_compose_project(ctx, &id).await;
                        (id, true)
                    }));
                }
                Action::Release(id) => {
                    busy.insert(id.clone());
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        work::release_job(ctx, &id).await;
                        (id, false)
                    }));
                }
                Action::Converge(id) => {
                    busy.insert(id.clone());
                    let ctx = &ctx;
                    in_flight.push(Box::pin(async move {
                        work::converge_job(ctx, &id).await;
                        (id, true)
                    }));
                }
            }
        }

        if !ended.is_empty() {
            for (id, converged) in ended.drain(..) {
                busy.remove(&id);
                if converged {
                    cooling.insert(id, Instant::now() + CONVERGE_COOLDOWN);
                }
            }
            continue; // what they changed has not been looked at yet
        }
        // A release asked for right after a converge pass waits for the cool-down, not for the resync.
        let until_cooled = cooling
            .iter()
            .filter(|(id, _)| snapshot.pending.contains(*id))
            .map(|(_, until)| until.saturating_duration_since(Instant::now()))
            .min();
        let nap =
            [until_tick, until_cooled].into_iter().flatten().fold(config.resync, Duration::min);
        tokio::select! {
            woken = notified.recv() => {
                if woken.is_none() {
                    return Err("database connection closed".into());
                }
                while notified.try_recv().is_ok() {} // coalesce bursts into one pass
            }
            Some((id, converged)) = in_flight.next(), if !in_flight.is_empty() => {
                busy.remove(&id);
                if converged {
                    cooling.insert(id, Instant::now() + CONVERGE_COOLDOWN);
                }
            }
            () = sleep(nap) => {}
        }
    }
}
