// SPDX-License-Identifier: FSL-1.1-ALv2
//! Level-triggered planning: compares what is wanted with what exists and lists the work to do.
//! Pure functions over snapshots, so every rule is unit-tested without Postgres or Docker.

use crate::runtime::Instance;
use contract::model::{ClientIpMode, ComposeRoute};
use std::collections::{HashMap, HashSet};

/// What the planner needs to know about a workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadView {
    pub id: String,
    pub replicas: i32,
    pub hosts: Vec<String>,
    pub image: String,
    pub generation: i64,
    pub observed_generation: i64,
    pub current_release: Option<i64>,
    /// Status of the newest release, if any.
    pub latest_release: Option<String>,
    /// The routes of a Compose workload (`None` for every other workload).
    pub compose: Option<Vec<ComposeRoute>>,
    /// Decides which address of a container the routes carry.
    pub client_ip_mode: ClientIpMode,
    /// Has volumes: only the current release's container may exist, and it must run.
    pub stateful: bool,
    /// A managed database: no published port, no routes.
    pub database: bool,
    /// The databases it links to.
    pub links: Vec<String>,
}

/// A route the controller wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteView {
    pub host: String,
    pub workload_id: String,
    pub upstreams: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Build and deploy the workload's queued releases.
    Release(String),
    /// Bring containers and routes in line with the workload.
    Converge(String),
    /// Remove a container whose workload no longer exists.
    RemoveOrphan(String),
    /// Make the link networks match the declared links.
    SyncLinks,
    /// Take down the Compose project of a workload that no longer exists.
    RemoveComposeProject(String),
}

/// Running containers of `workload` that should not run next to the current release: when the
/// current release's container is up, every other one is a leftover (for example of a swap that
/// was interrupted before the old container was retired).
pub fn leftovers<'a>(workload: &WorkloadView, instances: &'a [Instance]) -> Vec<&'a Instance> {
    let Some(current) = workload.current_release else { return vec![] };
    let mine = || instances.iter().filter(|instance| instance.workload == workload.id);
    if !mine().any(|instance| instance.release == current && instance.running) {
        return vec![];
    }
    mine().filter(|instance| instance.release != current).collect()
}

/// The upstreams that should be routed: the running containers of the current release (or of the
/// newest release when none is recorded).
pub fn desired_upstreams(workload: &WorkloadView, instances: &[Instance]) -> Vec<String> {
    let running: Vec<&Instance> = instances
        .iter()
        .filter(|instance| instance.workload == workload.id && instance.running)
        .collect();
    let release = workload
        .current_release
        .filter(|current| running.iter().any(|instance| instance.release == *current))
        .or_else(|| running.iter().map(|instance| instance.release).max());
    let mut upstreams: Vec<String> = running
        .iter()
        .filter(|instance| Some(instance.release) == release)
        .filter_map(|instance| instance.route_upstream(workload.client_ip_mode))
        .collect();
    upstreams.sort();
    upstreams
}

fn routes_match(workload: &WorkloadView, upstreams: &[String], routes: &[RouteView]) -> bool {
    let mine: HashMap<&str, &RouteView> = routes
        .iter()
        .filter(|route| route.workload_id == workload.id)
        .map(|route| (route.host.as_str(), route))
        .collect();
    if upstreams.is_empty() {
        return mine.is_empty();
    }
    mine.len() == workload.hosts.len()
        && workload.hosts.iter().all(|host| {
            mine.get(host.as_str()).is_some_and(|route| {
                let mut routed = route.upstreams.clone();
                routed.sort();
                routed == upstreams
            })
        })
}

/// Is anything there to serve the workload? A database publishes no port, so it has no upstream:
/// its running container is the answer (or every pass would redeploy it).
pub fn served(workload: &WorkloadView, instances: &[Instance]) -> bool {
    if workload.database {
        return instances.iter().any(|i| i.workload == workload.id && i.running);
    }
    !desired_upstreams(workload, instances).is_empty()
}

fn needs_convergence(
    workload: &WorkloadView,
    instances: &[Instance],
    routes: &[RouteView],
) -> bool {
    let mine = || instances.iter().filter(|instance| instance.workload == workload.id);
    if workload.observed_generation != workload.generation {
        return true;
    }
    if workload.replicas <= 0 {
        return mine().next().is_some()
            || routes.iter().any(|route| route.workload_id == workload.id);
    }
    if workload.stateful
        && mine().any(|i| !i.running || Some(i.release) != workload.current_release)
    {
        return true;
    }
    let upstreams = desired_upstreams(workload, instances);
    if !served(workload, instances) {
        // Nothing runs although the last release went live: the container is gone.
        return workload.latest_release.as_deref() == Some("live") && !workload.image.is_empty();
    }
    !leftovers(workload, instances).is_empty() || !routes_match(workload, &upstreams, routes)
}

/// The workloads one of whose containers a job is removing as an orphan: a deleted workload that
/// was brought back at once waits for that job, or both would remove the same container.
pub fn being_removed(instances: &[Instance], busy: &HashSet<String>) -> Vec<String> {
    let leaving = instances.iter().filter(|instance| busy.contains(&instance.id));
    leaving.map(|instance| instance.workload.clone()).collect()
}

/// `pending` holds the workloads with a queued or built release; `in_flight` those a job is
/// already working on (they are skipped).
pub fn plan(
    workloads: &[WorkloadView],
    pending: &HashSet<String>,
    instances: &[Instance],
    routes: &[RouteView],
    in_flight: &HashSet<String>,
) -> Vec<Action> {
    let known: HashSet<&str> = workloads.iter().map(|workload| workload.id.as_str()).collect();
    let mut actions: Vec<Action> = instances
        .iter()
        .filter(|instance| !known.contains(instance.workload.as_str()))
        .map(|instance| Action::RemoveOrphan(instance.id.clone()))
        .collect();
    for workload in workloads.iter().filter(|workload| !in_flight.contains(&workload.id)) {
        if pending.contains(&workload.id) {
            actions.push(Action::Release(workload.id.clone()));
        } else if workload.compose.is_none() && needs_convergence(workload, instances, routes) {
            actions.push(Action::Converge(workload.id.clone()));
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workload(id: &str) -> WorkloadView {
        WorkloadView {
            id: id.into(),
            replicas: 1,
            hosts: vec![format!("{id}.example.com")],
            image: format!("engine/{id}:1"),
            generation: 3,
            observed_generation: 3,
            current_release: Some(1),
            latest_release: Some("live".into()),
            compose: None,
            client_ip_mode: ClientIpMode::Header,
            stateful: false,
            database: false,
            links: Vec::new(),
        }
    }

    fn instance(workload: &str, release: i64, running: bool, port: u16) -> Instance {
        Instance {
            id: format!("{workload}-{release}"),
            workload: workload.into(),
            release,
            running,
            host_port: Some(port),
            address: Some(format!("10.1.0.{}:3000", port % 200)),
            links: Vec::new(),
        }
    }

    fn route(workload: &str, upstream: &str) -> RouteView {
        RouteView {
            host: format!("{workload}.example.com"),
            workload_id: workload.into(),
            upstreams: vec![upstream.into()],
        }
    }

    fn actions(
        workloads: &[WorkloadView],
        pending: &[&str],
        instances: &[Instance],
        routes: &[RouteView],
    ) -> Vec<Action> {
        let pending = pending.iter().map(|id| (*id).to_owned()).collect();
        plan(workloads, &pending, instances, routes, &HashSet::new())
    }

    #[test]
    fn a_converged_workload_needs_nothing() {
        let found = actions(
            &[workload("app")],
            &[],
            &[instance("app", 1, true, 40_001)],
            &[route("app", "127.0.0.1:40001")],
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn pending_releases_come_first_and_in_flight_workloads_are_skipped() {
        let workloads = [workload("a"), workload("b")];
        let pending = HashSet::from(["a".to_owned(), "b".to_owned()]);
        let in_flight = HashSet::from(["b".to_owned()]);
        let found = plan(&workloads, &pending, &[], &[], &in_flight);
        assert_eq!(found, [Action::Release("a".into())]);
    }

    #[test]
    fn a_stale_route_is_corrected() {
        let found = actions(
            &[workload("app")],
            &[],
            &[instance("app", 1, true, 40_002)],
            &[route("app", "127.0.0.1:40001")],
        );
        assert_eq!(found, [Action::Converge("app".into())]);
    }

    #[test]
    fn a_missing_container_of_a_live_release_is_recovered_but_a_failed_one_is_left_alone() {
        let live = workload("app");
        let recovered = actions(std::slice::from_ref(&live), &[], &[], &[]);
        assert_eq!(recovered, [Action::Converge("app".into())]);
        let failed = WorkloadView { latest_release: Some("failed".into()), ..live };
        assert!(actions(&[failed], &[], &[], &[]).is_empty());
    }

    #[test]
    fn stopping_removes_containers_and_routes() {
        let stopped = WorkloadView { replicas: 0, ..workload("app") };
        let found = actions(
            std::slice::from_ref(&stopped),
            &[],
            &[instance("app", 1, true, 40_001)],
            &[route("app", "127.0.0.1:40001")],
        );
        assert_eq!(found, [Action::Converge("app".into())]);
        assert!(actions(&[stopped], &[], &[], &[]).is_empty());
    }

    #[test]
    fn a_workload_waits_while_its_old_container_is_being_removed() {
        let all = [instance("back", 1, true, 40_001), instance("other", 1, true, 40_002)];
        let busy = HashSet::from([all[0].id.clone()]);
        assert_eq!(being_removed(&all, &busy), ["back"]);
    }

    #[test]
    fn containers_of_deleted_workloads_are_orphans() {
        let found = actions(&[], &[], &[instance("gone", 4, true, 40_009)], &[]);
        assert_eq!(found, [Action::RemoveOrphan("gone-4".into())]);
    }

    #[test]
    fn leftovers_are_only_reported_while_the_current_release_runs() {
        let app = workload("app");
        let both = [instance("app", 1, true, 40_001), instance("app", 0, true, 40_000)];
        let ids: Vec<&str> = leftovers(&app, &both).iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["app-0"]);
        let only_old = [instance("app", 0, true, 40_000)];
        assert!(leftovers(&app, &only_old).is_empty());
    }

    #[test]
    fn an_unrecorded_current_release_routes_the_newest_running_one() {
        let app = WorkloadView { current_release: None, ..workload("app") };
        let both = [instance("app", 1, true, 40_001), instance("app", 2, true, 40_002)];
        assert_eq!(desired_upstreams(&app, &both), ["127.0.0.1:40002"]);
    }

    #[test]
    fn a_new_generation_is_applied() {
        let changed = WorkloadView { generation: 4, ..workload("app") };
        let found = actions(
            &[changed],
            &[],
            &[instance("app", 1, true, 40_001)],
            &[route("app", "127.0.0.1:40001")],
        );
        assert_eq!(found, [Action::Converge("app".into())]);
    }

    #[test]
    fn a_transparent_workload_is_routed_to_the_container_address_not_the_loopback_port() {
        let running = [instance("app", 1, true, 40_001)];
        let header = workload("app");
        let transparent =
            WorkloadView { client_ip_mode: ClientIpMode::Transparent, ..workload("app") };
        assert_eq!(desired_upstreams(&header, &running), ["127.0.0.1:40001"]);
        assert_eq!(desired_upstreams(&transparent, &running), ["10.1.0.1:3000"]);
        // a container without an address on the network keeps the loopback upstream: the edge
        // refuses it for a transparent route (503), the planner does not see "no container"
        let unaddressed = [Instance { address: None, ..running[0].clone() }];
        assert_eq!(desired_upstreams(&transparent, &unaddressed), ["127.0.0.1:40001"]);

        // switching the mode changes what the routes must say, so the workload converges
        let routed = [route("app", "127.0.0.1:40001")];
        assert!(actions(&[header], &[], &running, &routed).is_empty());
        assert_eq!(
            actions(&[transparent], &[], &running, &routed),
            [Action::Converge("app".into())]
        );
    }

    #[test]
    fn a_workload_with_volumes_converges_until_only_the_current_container_runs() {
        let stateful = [WorkloadView { stateful: true, ..workload("app") }];
        let routed = [route("app", "127.0.0.1:40001")];
        let good = [instance("app", 1, true, 40_001)];
        assert!(actions(&stateful, &[], &good, &routed).is_empty());
        let converge = [Action::Converge("app".into())];
        // A crashed deploy: the new container runs, the old one is stopped and still current.
        let crashed = [instance("app", 1, false, 40_001), instance("app", 2, true, 40_002)];
        assert_eq!(actions(&stateful, &[], &crashed, &routed), converge);
        assert_eq!(actions(&stateful, &[], &crashed[..1], &[]), converge);
        // An unverified container of a workload that never went live is not routed.
        let first = [WorkloadView { current_release: None, ..stateful[0].clone() }];
        assert_eq!(actions(&first, &[], &crashed[1..], &[]), converge);
    }
}
