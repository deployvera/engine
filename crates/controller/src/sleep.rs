// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scale to zero (docs/scale-to-zero.md), behind `ENGINE_SLEEP=true`. Nothing here runs, and no
//! query is made, when the flag is off.
//!
//! The edge keeps `last_active_at` current from Caddy's per-host counters. Each controller pass
//! compares it with the workload's `sleep_after_secs` ([`decide`], a pure function): an idle
//! workload is marked `asleep` and its container is stopped but kept (the edge then routes its
//! hosts to the waker), unless somebody is connected: the controller first counts the established
//! inbound TCP connections in the container's network namespace ([`Runtime::inbound_connections`])
//! and leaves the app up when there is one or when that cannot be told. A sleeping workload whose `last_active_at` is fresh again (the waker or the
//! edge saw a request), whose policy is gone or that has work to do is woken: the kept container is
//! started, health-checked, the routes move to its new port, and only then `asleep` is cleared.
//! Sleeping workloads are left out of normal planning, so the planner never restarts them.

use crate::plan::WorkloadView;
use crate::runtime::{Instance, Runtime};
use crate::swap::Probe;
use crate::work::{Ctx, Snapshot};
use contract::store::{self, SleepState};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::{Instant, sleep};
use tokio_postgres::Client;

const DEFAULT_MIN_AWAKE: Duration = Duration::from_secs(60);
/// Sleeps and wakes that run at the same time; the rest waits for the next pass. Bounds the wake
/// storm after a restart of the engine or of Caddy.
const MAX_CONCURRENT: usize = 2;
const STOP_GRACE: Duration = Duration::from_secs(10);
/// A woken container is probed this often (the app is usually ready after a fraction of a second).
const WAKE_PROBE_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct Settings {
    /// A workload that was just woken may not sleep again before it was idle this long, whatever
    /// its policy says: a crawler or a monitor cannot make it flap.
    pub min_awake: Duration,
}

impl Settings {
    /// `None` unless `ENGINE_SLEEP=true`. `ENGINE_SLEEP_MIN_AWAKE_SECS` sets the minimum awake time.
    pub fn from_env() -> Option<Self> {
        if std::env::var("ENGINE_SLEEP").as_deref() != Ok("true") {
            return None;
        }
        let min_awake = std::env::var("ENGINE_SLEEP_MIN_AWAKE_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(DEFAULT_MIN_AWAKE, Duration::from_secs);
        Some(Self { min_awake })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Mark asleep (when not yet) and stop the running containers, keeping them.
    Sleep(String),
    /// Start the kept container (when `start`), then clear `asleep`.
    Wake { id: String, start: bool },
}

impl Step {
    pub fn id(&self) -> &str {
        match self {
            Step::Sleep(id) | Step::Wake { id, .. } => id,
        }
    }
}

/// What the decision for one workload looks at.
pub struct Facts<'a> {
    pub state: &'a SleepState,
    pub view: &'a WorkloadView,
    /// A release is queued or built and waits for its deploy.
    pub pending_release: bool,
    pub running: usize,
}

fn settled(facts: &Facts<'_>) -> bool {
    facts.view.replicas > 0
        && facts.view.observed_generation == facts.view.generation
        && !facts.pending_release
}

/// The one thing to do for a workload, if anything.
pub fn decide(settings: &Settings, facts: &Facts<'_>) -> Option<Step> {
    let state = facts.state;
    let id = state.id.clone();
    let after = state.sleep_after_secs.map(f64::from);
    if state.asleep {
        let wanted = after.is_none_or(|after| state.idle_secs < after) || !settled(facts);
        if wanted {
            let start = facts.view.replicas > 0 && !facts.pending_release;
            return Some(Step::Wake { id, start });
        }
        return (facts.running > 0).then_some(Step::Sleep(id));
    }
    let after = after?;
    let limit = after.max(settings.min_awake.as_secs_f64());
    (!state.wildcard && settled(facts) && facts.running > 0 && state.idle_secs >= limit)
        .then_some(Step::Sleep(id))
}

/// The steps of one pass and the workloads normal planning must leave alone.
#[derive(Debug, Default)]
pub struct Pass {
    pub steps: Vec<Step>,
    pub skip: HashSet<String>,
}

pub fn choose(
    settings: &Settings,
    states: &[SleepState],
    snapshot: &Snapshot,
    busy: &HashSet<String>,
) -> Pass {
    let views: HashMap<&str, &WorkloadView> =
        snapshot.views.iter().map(|view| (view.id.as_str(), view)).collect();
    let working = states.iter().filter(|s| s.asleep && busy.contains(&s.id)).count();
    let mut room = MAX_CONCURRENT.saturating_sub(working);
    let mut pass = Pass::default();
    for state in states {
        if state.asleep {
            pass.skip.insert(state.id.clone());
        }
        let Some(view) = views.get(state.id.as_str()) else { continue };
        // A Compose stack is not one container that can be stopped and woken by a request.
        if view.compose.is_some() || busy.contains(&state.id) || room == 0 {
            continue;
        }
        let running = snapshot
            .instances
            .iter()
            .filter(|instance| instance.workload == state.id && instance.running)
            .count();
        let facts =
            Facts { state, view, pending_release: snapshot.pending.contains(&state.id), running };
        if let Some(step) = decide(settings, &facts) {
            room -= 1;
            pass.skip.insert(state.id.clone());
            pass.steps.push(step);
        }
    }
    pass
}

/// One query, then the pure decisions.
pub async fn pass(
    client: &Client,
    settings: &Settings,
    snapshot: &Snapshot,
    busy: &HashSet<String>,
) -> Result<Pass, String> {
    let states = store::sleep_states(client).await.map_err(|error| error.to_string())?;
    Ok(choose(settings, &states, snapshot, busy))
}

pub async fn run<R: Runtime>(ctx: &Ctx<'_, R>, step: Step) {
    let outcome = match &step {
        Step::Sleep(id) => put_to_sleep(ctx, id).await,
        Step::Wake { id, start } => wake(ctx, id, *start).await,
    };
    if let Err(error) = outcome {
        eprintln!("sleep step for {} failed: {error}", step.id());
    }
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// Why a workload may not be stopped right now.
#[derive(Debug, PartialEq, Eq)]
pub enum Hold {
    /// This many established inbound connections: somebody is using the app (a websocket, a
    /// stream, a slow request, or an idle keep-alive connection of the proxy).
    Busy(usize),
    /// The connection table could not be read or does not belong to the app: stopping would be a
    /// guess, so the app stays up.
    Unverified(String),
}

/// Combines the answers for the containers of one workload; a count above zero wins.
fn hold(answers: impl IntoIterator<Item = Result<usize, String>>) -> Option<Hold> {
    let (mut busy, mut unverified) = (0, None);
    for answer in answers {
        match answer {
            Ok(count) => busy += count,
            Err(error) => unverified = unverified.or(Some(error)),
        }
    }
    if busy > 0 { Some(Hold::Busy(busy)) } else { unverified.map(Hold::Unverified) }
}

/// Workloads whose unreadable connection table was reported already (one line per workload, not
/// one per pass). Bounded by the number of workloads.
static REPORTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn report_once(id: &str, why: Option<&str>) {
    let mut reported = REPORTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match why {
        Some(why) if reported.insert(id.to_owned()) => {
            eprintln!("{id}: cannot check its open connections ({why}); it stays awake");
        }
        Some(_) => {}
        None => {
            reported.remove(id);
        }
    }
}

/// Looks at the network namespace of every running container of the workload.
async fn connections<R: Runtime>(
    ctx: &Ctx<'_, R>,
    id: &str,
    running: &[Instance],
) -> Result<Option<Hold>, String> {
    if running.is_empty() {
        return Ok(None);
    }
    let workload = store::get_workload(ctx.client, id).await.map_err(text)?;
    let Some(port) = workload.and_then(|w| w.port).and_then(|port| u16::try_from(port).ok()) else {
        return Ok(Some(Hold::Unverified("the workload has no port".into())));
    };
    let mut answers = Vec::with_capacity(running.len());
    for instance in running {
        answers.push(ctx.runtime.inbound_connections(&instance.id, port).await);
    }
    Ok(hold(answers))
}

/// Stops the containers, unless somebody is connected to the app (or that cannot be told): then
/// the workload counts as active (`touch_active`, the same clock the edge feeds), so it is looked
/// at again after another idle period, not on every pass. A stranger's connection can only keep
/// an app up, never take it down. Otherwise it marks the workload asleep first (the edge points
/// its routes at the waker), then stops the containers. A stop that fails is retried by the next
/// pass (asleep and still running).
async fn put_to_sleep<R: Runtime>(ctx: &Ctx<'_, R>, id: &str) -> Result<(), String> {
    let running: Vec<Instance> = ctx
        .runtime
        .list()
        .await?
        .into_iter()
        .filter(|instance| instance.workload == id && instance.running)
        .collect();
    match connections(ctx, id, &running).await? {
        Some(Hold::Busy(count)) => {
            report_once(id, None);
            eprintln!("{id}: {count} open connection(s), not going to sleep");
            return store::touch_active(ctx.client, &[id.to_owned()]).await.map(drop).map_err(text);
        }
        Some(Hold::Unverified(why)) => {
            report_once(id, Some(&why));
            return store::touch_active(ctx.client, &[id.to_owned()]).await.map(drop).map_err(text);
        }
        None => report_once(id, None),
    }
    if store::mark_asleep(ctx.client, id).await.map_err(text)? {
        eprintln!("{id}: no requests, going to sleep");
    }
    for instance in running {
        let began = Instant::now();
        ctx.runtime.halt(&instance.id, STOP_GRACE).await?;
        eprintln!("{id}: container stopped in {} ms", began.elapsed().as_millis());
    }
    Ok(())
}

async fn wake<R: Runtime>(ctx: &Ctx<'_, R>, id: &str, start: bool) -> Result<(), String> {
    let began = Instant::now();
    let Some(workload) = store::get_workload(ctx.client, id).await.map_err(text)? else {
        return Ok(());
    };
    let mut upstream = None;
    if start {
        let kept: Option<Instance> = ctx
            .runtime
            .list()
            .await?
            .into_iter()
            .filter(|instance| {
                instance.workload == id && Some(instance.release) == workload.current_release
            })
            .max_by_key(|instance| instance.running);
        if let Some(kept) = kept {
            let health = &workload.spec.health;
            let timeout = Duration::from_secs(health.timeout_seconds);
            let probe = Probe::of(&workload.spec);
            match start_and_check(ctx.runtime, &kept, &probe, timeout).await {
                Ok(instance) => upstream = instance.route_upstream(workload.spec.client_ip_mode),
                Err(error) => {
                    // The normal planner finds no running container and redeploys the live image.
                    eprintln!("{id}: the kept container did not wake up ({error}); redeploying");
                    let _ = ctx.runtime.halt(&kept.id, Duration::ZERO).await;
                }
            }
        }
    }
    store::mark_awake(ctx.client, id, upstream.as_deref()).await.map_err(text)?;
    eprintln!("{id}: awake after {} ms", began.elapsed().as_millis());
    Ok(())
}

pub(crate) async fn start_and_check<R: Runtime>(
    runtime: &R,
    kept: &Instance,
    probe: &Probe,
    timeout: Duration,
) -> Result<Instance, String> {
    let instance = if kept.running { kept.clone() } else { runtime.resume(kept).await? };
    let port = probe.port(&instance).ok_or("the container publishes no port")?;
    let deadline = Instant::now() + timeout;
    loop {
        if !runtime.is_running(&instance.id).await {
            return Err("the container exited".into());
        }
        if probe.passes(runtime, &instance.id, port).await {
            return Ok(instance);
        }
        if Instant::now() >= deadline {
            return Err(format!("no healthy answer within {} s", timeout.as_secs()));
        }
        sleep(WAKE_PROBE_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings { min_awake: Duration::from_secs(60) }
    }

    fn state(after: Option<i32>, asleep: bool, idle: f64) -> SleepState {
        SleepState {
            id: "app".into(),
            sleep_after_secs: after,
            asleep,
            idle_secs: idle,
            wildcard: false,
        }
    }

    fn view() -> WorkloadView {
        WorkloadView {
            id: "app".into(),
            replicas: 1,
            hosts: vec!["app.example.com".into()],
            image: "engine/app:1".into(),
            generation: 2,
            observed_generation: 2,
            current_release: Some(1),
            latest_release: Some("live".into()),
            compose: None,
            client_ip_mode: Default::default(),
            stateful: false,
            database: false,
            links: Vec::new(),
        }
    }

    fn decision(
        state: &SleepState,
        view: &WorkloadView,
        pending: bool,
        running: usize,
    ) -> Option<Step> {
        decide(&settings(), &Facts { state, view, pending_release: pending, running })
    }

    fn sleep_step() -> Option<Step> {
        Some(Step::Sleep("app".into()))
    }

    fn wake_step(start: bool) -> Option<Step> {
        Some(Step::Wake { id: "app".into(), start })
    }

    #[test]
    fn an_idle_workload_sleeps_after_its_timeout_and_not_before() {
        let view = view();
        assert_eq!(decision(&state(Some(900), false, 901.0), &view, false, 1), sleep_step());
        assert_eq!(decision(&state(Some(900), false, 899.0), &view, false, 1), None);
        assert_eq!(
            decision(&state(None, false, 1e9), &view, false, 1),
            None,
            "no policy, no sleep"
        );
    }

    #[test]
    fn the_minimum_awake_time_wins_over_a_short_policy() {
        let view = view();
        assert_eq!(decision(&state(Some(3), false, 30.0), &view, false, 1), None);
        assert_eq!(decision(&state(Some(3), false, 61.0), &view, false, 1), sleep_step());
    }

    #[test]
    fn nothing_sleeps_while_work_is_pending_or_nothing_runs_or_hosts_are_wildcards() {
        let idle = state(Some(60), false, 1000.0);
        assert_eq!(decision(&idle, &view(), true, 1), None, "a release is pending");
        assert_eq!(decision(&idle, &view(), false, 0), None, "no container is running");
        let changing = WorkloadView { observed_generation: 1, ..view() };
        assert_eq!(decision(&idle, &changing, false, 1), None, "the spec just changed");
        let stopped = WorkloadView { replicas: 0, ..view() };
        assert_eq!(decision(&idle, &stopped, false, 1), None, "replicas 0 is the planner's job");
        let wildcard = SleepState { wildcard: true, ..idle };
        assert_eq!(decision(&wildcard, &view(), false, 1), None, "per-host counters cannot see it");
    }

    #[test]
    fn a_sleeping_workload_wakes_on_fresh_activity_or_work_and_otherwise_stays_down() {
        let view = view();
        assert_eq!(decision(&state(Some(900), true, 2.0), &view, false, 0), wake_step(true));
        assert_eq!(decision(&state(Some(900), true, 5000.0), &view, false, 0), None);
        assert_eq!(decision(&state(None, true, 5000.0), &view, false, 0), wake_step(true));
        assert_eq!(decision(&state(Some(900), true, 5000.0), &view, true, 0), wake_step(false));
        let changed = WorkloadView { generation: 3, ..view };
        assert_eq!(decision(&state(Some(900), true, 5000.0), &changed, false, 0), wake_step(true));
    }

    #[test]
    fn a_connection_or_a_table_that_cannot_be_read_keeps_the_workload_up() {
        assert_eq!(hold([Ok(0), Ok(0)]), None, "nobody is connected");
        assert_eq!(hold([]), None);
        assert_eq!(hold([Ok(0), Ok(2), Ok(1)]), Some(Hold::Busy(3)));
        let denied = || Err::<usize, String>("permission denied".into());
        assert_eq!(hold([Ok(0), denied()]), Some(Hold::Unverified("permission denied".into())));
        assert_eq!(hold([denied(), Ok(1)]), Some(Hold::Busy(1)), "a live connection is the reason");
    }

    #[test]
    fn a_sleeping_workload_whose_container_still_runs_is_stopped_again() {
        assert_eq!(decision(&state(Some(900), true, 5000.0), &view(), false, 1), sleep_step());
    }

    fn snapshot(running: bool) -> Snapshot {
        Snapshot {
            containers: vec![],
            link_networks: Vec::new(),
            views: vec![view()],
            pending: HashSet::new(),
            instances: vec![Instance {
                id: "c1".into(),
                workload: "app".into(),
                release: 1,
                running,
                host_port: Some(40_000),
                address: None,
                links: Vec::new(),
            }],
            routes: vec![],
        }
    }

    #[test]
    fn sleeping_workloads_are_kept_out_of_planning_and_the_pass_is_capped() {
        let asleep = [state(Some(900), true, 5000.0)];
        let pass = choose(&settings(), &asleep, &snapshot(false), &HashSet::new());
        assert!(pass.steps.is_empty());
        assert!(pass.skip.contains("app"), "the planner must not restart a sleeping container");

        let mut many: Vec<SleepState> = Vec::new();
        let mut views = Vec::new();
        for n in 0..5 {
            many.push(SleepState { id: format!("a{n}"), ..state(Some(60), false, 1000.0) });
            views.push(WorkloadView { id: format!("a{n}"), ..view() });
        }
        let instances = (0..5)
            .map(|n| Instance {
                id: format!("c{n}"),
                workload: format!("a{n}"),
                release: 1,
                running: true,
                host_port: Some(40_000 + n),
                address: None,
                links: Vec::new(),
            })
            .collect();
        let crowd = Snapshot {
            views,
            pending: HashSet::new(),
            instances,
            routes: vec![],
            containers: vec![],
            link_networks: Vec::new(),
        };
        let pass = choose(&settings(), &many, &crowd, &HashSet::new());
        assert_eq!(pass.steps.len(), MAX_CONCURRENT);
        let busy = HashSet::from(["a0".to_owned()]);
        let asleep_busy = [SleepState { id: "a0".into(), ..state(Some(60), true, 5000.0) }];
        let pass = choose(&settings(), &asleep_busy, &crowd, &busy);
        assert!(pass.steps.is_empty(), "a workload a job works on is left to that job");
        assert!(pass.skip.contains("a0"));
    }
}
