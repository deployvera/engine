// SPDX-License-Identifier: FSL-1.1-ALv2
//! Planning for Compose workloads, as pure functions: the project name, the subnet of a project's
//! network, which containers answer for which route, and what has to be done to converge. The jobs
//! that act on it are in [`crate::compose_work`].

use crate::plan::{Action, RouteView, WorkloadView};
use crate::runtime::ComposeContainer;
use contract::model::ComposeRoute;
use std::collections::{BTreeMap, HashSet};

/// Size of a project network: a /27 holds 30 containers.
const PROJECT_PREFIX: u8 = 27;

pub fn project_name(workload: &str) -> String {
    format!("dv-{workload}")
}

/// Network address and prefix length of an IPv4 block written `a.b.c.d/n`.
fn parse_cidr(text: &str) -> Option<(u32, u8)> {
    let (address, prefix) = text.split_once('/')?;
    let prefix: u8 = prefix.parse().ok().filter(|prefix| *prefix <= 32)?;
    let octets: Vec<u8> = address.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
    let octets: [u8; 4] = octets.try_into().ok()?;
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    Some((u32::from_be_bytes(octets) & mask, prefix))
}

fn render(base: u32, prefix: u8) -> String {
    let [a, b, c, d] = base.to_be_bytes();
    format!("{a}.{b}.{c}.{d}/{prefix}")
}

fn overlaps(a: (u32, u8), b: (u32, u8)) -> bool {
    let size = |prefix: u8| 1u64 << (32 - prefix);
    let (a_end, b_end) = (u64::from(a.0) + size(a.1), u64::from(b.0) + size(b.1));
    u64::from(a.0) < b_end && u64::from(b.0) < a_end
}

/// The block project networks are cut from: IPv4, between a /16 and a /27.
pub fn pool_range(pool: &str) -> Result<(u32, u8), String> {
    parse_cidr(pool).filter(|(_, prefix)| (16..=PROJECT_PREFIX).contains(prefix)).ok_or_else(|| {
        format!("ENGINE_COMPOSE_POOL must be an IPv4 block like 10.250.0.0/16, not {pool:?}")
    })
}

/// A free /27 of `pool` for `project`. The network the project already has is kept (changing it
/// would recreate the network under running containers); otherwise the search starts at a place
/// derived from the project's name, so two projects rarely contend, and takes the first block that
/// overlaps no existing Docker network. `used` is `(network name, subnet)` of every network.
pub fn pick_subnet(
    pool: (u32, u8),
    used: &[(String, String)],
    project: &str,
) -> Result<String, String> {
    let own = format!("{project}_default");
    let taken: Vec<(u32, u8)> = used
        .iter()
        .filter_map(|(name, subnet)| Some((name.as_str(), parse_cidr(subnet)?)))
        .filter(|(name, subnet)| *name != own || !overlaps(*subnet, pool))
        .map(|(_, subnet)| subnet)
        .collect();
    let existing = used
        .iter()
        .filter(|(name, _)| *name == own)
        .filter_map(|(_, subnet)| parse_cidr(subnet))
        .find(|subnet| overlaps(*subnet, pool));
    if let Some((base, prefix)) = existing {
        return Ok(render(base, prefix));
    }
    let slots = 1u32 << (PROJECT_PREFIX - pool.1);
    let start = project.bytes().fold(0u32, |hash, byte| hash.wrapping_mul(31) ^ u32::from(byte));
    (0..slots)
        .map(|step| (start.wrapping_add(step)) % slots)
        .map(|slot| (pool.0 + slot * (1 << (32 - PROJECT_PREFIX)), PROJECT_PREFIX))
        .find(|candidate| taken.iter().all(|other| !overlaps(*candidate, *other)))
        .map(|(base, prefix)| render(base, prefix))
        .ok_or_else(|| "the Compose address pool is full".to_owned())
}

/// `host -> upstreams` for the routes of a workload, from the containers that answer now. A route
/// whose service has no running container on the edge network gets no entry.
pub fn desired_routes(
    workload: &str,
    routes: &[ComposeRoute],
    containers: &[ComposeContainer],
) -> BTreeMap<String, Vec<String>> {
    let mut table = BTreeMap::new();
    for route in routes {
        let mut upstreams: Vec<String> = containers
            .iter()
            .filter(|c| c.workload == workload && c.service == route.service && c.running)
            .filter_map(|c| Some(format!("{}:{}", c.edge_ip.as_ref()?, route.port)))
            .collect();
        upstreams.sort();
        if !upstreams.is_empty() {
            for host in &route.hosts {
                table.insert(host.clone(), upstreams.clone());
            }
        }
    }
    table
}

fn written_routes(workload: &str, routes: &[RouteView]) -> BTreeMap<String, Vec<String>> {
    routes
        .iter()
        .filter(|route| route.workload_id == workload)
        .map(|route| {
            let mut upstreams = route.upstreams.clone();
            upstreams.sort();
            (route.host.clone(), upstreams)
        })
        .collect()
}

fn needs_convergence(
    view: &WorkloadView,
    containers: &[ComposeContainer],
    routes: &[RouteView],
) -> bool {
    let Some(spec) = &view.compose else { return false };
    let mine: Vec<&ComposeContainer> =
        containers.iter().filter(|c| c.workload == view.id).collect();
    let running = mine.iter().any(|c| c.running);
    let written = written_routes(&view.id, routes);
    if view.observed_generation != view.generation {
        return true;
    }
    if view.replicas <= 0 {
        return running || !written.is_empty();
    }
    if !running {
        // Gone or stopped although the last release went live: start it, or deploy it again.
        return view.latest_release.as_deref() == Some("live") && !view.image.is_empty();
    }
    let owned: Vec<ComposeContainer> = mine.into_iter().cloned().collect();
    desired_routes(&view.id, spec, &owned) != written
}

/// What the Compose workloads need, next to what [`crate::plan::plan`] says: converge the ones
/// that drifted, and remove the projects whose workload is gone.
pub fn plan(
    workloads: &[WorkloadView],
    pending: &HashSet<String>,
    containers: &[ComposeContainer],
    routes: &[RouteView],
    in_flight: &HashSet<String>,
) -> Vec<Action> {
    let known: HashSet<&str> = workloads.iter().map(|w| w.id.as_str()).collect();
    let orphans: HashSet<&str> = containers
        .iter()
        .map(|c| c.workload.as_str())
        .filter(|id| !known.contains(id) && !in_flight.contains(*id))
        .collect();
    let mut actions: Vec<Action> =
        orphans.into_iter().map(|id| Action::RemoveComposeProject(id.to_owned())).collect();
    actions.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    for view in workloads.iter().filter(|w| w.compose.is_some()) {
        if !in_flight.contains(&view.id)
            && !pending.contains(&view.id)
            && needs_convergence(view, containers, routes)
        {
            actions.push(Action::Converge(view.id.clone()));
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> (u32, u8) {
        pool_range("10.250.0.0/16").unwrap()
    }

    fn net(name: &str, subnet: &str) -> (String, String) {
        (name.to_owned(), subnet.to_owned())
    }

    #[test]
    fn the_pool_must_be_a_sane_ipv4_block() {
        assert!(pool_range("10.250.0.0/16").is_ok());
        assert!(pool_range("10.250.0.0/24").is_ok());
        for bad in ["10.250.0.0/8", "10.250.0.0/28", "10.250.0.0", "fd00::/8", "10.250.0/16", ""] {
            assert!(pool_range(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_project_gets_a_free_block_inside_the_pool_and_keeps_it() {
        let first = pick_subnet(pool(), &[], "dv-a").unwrap();
        assert!(first.starts_with("10.250.") && first.ends_with("/27"), "{first}");
        assert_eq!(first, pick_subnet(pool(), &[], "dv-a").unwrap(), "deterministic");
        // Taken by someone else: the next block is used.
        let busy = [net("other", &first)];
        let second = pick_subnet(pool(), &busy, "dv-a").unwrap();
        assert_ne!(first, second);
        // The project's own network is kept even when other blocks are free.
        let own = [net("dv-a_default", &second)];
        assert_eq!(pick_subnet(pool(), &own, "dv-a").unwrap(), second);
        // A bigger network of another tenant covering the block is respected.
        let wide = [net("big", "10.250.0.0/16")];
        assert!(pick_subnet(pool(), &wide, "dv-a").is_err());
    }

    #[test]
    fn a_project_network_outside_the_pool_is_replaced_by_one_from_it() {
        let old = [net("dv-a_default", "172.20.0.0/16")];
        let picked = pick_subnet(pool(), &old, "dv-a").unwrap();
        assert!(picked.starts_with("10.250."), "{picked}");
    }

    #[test]
    fn a_full_pool_is_reported() {
        let small = pool_range("10.250.0.0/26").unwrap(); // two blocks
        let one = pick_subnet(small, &[], "x").unwrap();
        let two = pick_subnet(small, &[net("a", &one)], "x").unwrap();
        assert!(pick_subnet(small, &[net("a", &one), net("b", &two)], "x").is_err());
    }

    fn container(service: &str, running: bool, ip: Option<&str>) -> ComposeContainer {
        ComposeContainer {
            id: format!("{service}-id"),
            workload: "app".into(),
            release: 1,
            service: service.into(),
            running,
            edge_ip: ip.map(str::to_owned),
        }
    }

    fn routes() -> Vec<ComposeRoute> {
        vec![ComposeRoute {
            service: "web".into(),
            port: 3000,
            hosts: vec!["a.example.com".into(), "b.example.com".into()],
        }]
    }

    #[test]
    fn a_route_maps_every_host_to_the_address_of_its_service_on_the_edge_network() {
        let containers = [
            container("web", true, Some("172.30.0.5")),
            container("redis", true, None), // not on the edge network: never routed
        ];
        let table = desired_routes("app", &routes(), &containers);
        assert_eq!(table["a.example.com"], ["172.30.0.5:3000"]);
        assert_eq!(table["b.example.com"], ["172.30.0.5:3000"]);
        assert_eq!(table.len(), 2);
        let other_service = [ComposeRoute { service: "redis".into(), ..routes()[0].clone() }];
        assert!(desired_routes("app", &other_service, &containers).is_empty());
        assert!(
            desired_routes("app", &routes(), &[container("web", false, Some("1.2.3.4"))])
                .is_empty()
        );
        assert!(desired_routes("other", &routes(), &containers).is_empty());
    }

    fn view(replicas: i32) -> WorkloadView {
        WorkloadView {
            id: "app".into(),
            replicas,
            hosts: vec![],
            image: "compose:abc".into(),
            generation: 2,
            observed_generation: 2,
            current_release: Some(1),
            latest_release: Some("live".into()),
            compose: Some(routes()),
            client_ip_mode: Default::default(),
            stateful: false,
            database: false,
            links: Vec::new(),
        }
    }

    fn written(upstream: &str) -> Vec<RouteView> {
        ["a.example.com", "b.example.com"]
            .into_iter()
            .map(|host| RouteView {
                host: host.into(),
                workload_id: "app".into(),
                upstreams: vec![upstream.into()],
            })
            .collect()
    }

    fn actions(
        view: &WorkloadView,
        containers: &[ComposeContainer],
        routes: &[RouteView],
    ) -> Vec<Action> {
        plan(std::slice::from_ref(view), &HashSet::new(), containers, routes, &HashSet::new())
    }

    #[test]
    fn a_converged_stack_needs_nothing_and_drift_is_converged() {
        let up = [container("web", true, Some("172.30.0.5"))];
        assert!(actions(&view(1), &up, &written("172.30.0.5:3000")).is_empty());
        // The container came back with another address.
        let moved = [container("web", true, Some("172.30.0.9"))];
        assert_eq!(
            actions(&view(1), &moved, &written("172.30.0.5:3000")),
            [Action::Converge("app".into())]
        );
        // A spec change bumps the generation.
        let changed = WorkloadView { generation: 3, ..view(1) };
        assert_eq!(actions(&changed, &up, &written("172.30.0.5:3000")).len(), 1);
    }

    #[test]
    fn a_stopped_or_vanished_stack_is_started_or_deployed_again_only_when_it_should_run() {
        let stopped = [container("web", false, None)];
        assert_eq!(actions(&view(1), &stopped, &[]).len(), 1);
        assert_eq!(actions(&view(1), &[], &[]).len(), 1);
        let never_live = WorkloadView { latest_release: Some("failed".into()), ..view(1) };
        assert!(actions(&never_live, &[], &[]).is_empty());
        // Stopped on purpose: nothing to do until it is asked to run.
        assert!(actions(&view(0), &stopped, &[]).is_empty());
        let running = [container("web", true, Some("172.30.0.5"))];
        assert_eq!(actions(&view(0), &running, &[]).len(), 1);
        assert_eq!(actions(&view(0), &stopped, &written("172.30.0.5:3000")).len(), 1);
    }

    #[test]
    fn pending_and_in_flight_workloads_are_left_to_their_job_and_orphans_are_removed() {
        let moved = [container("web", true, Some("172.30.0.9"))];
        let pending = HashSet::from(["app".to_owned()]);
        let found = plan(&[view(1)], &pending, &moved, &written("1.1.1.1:1"), &HashSet::new());
        assert!(found.is_empty());
        let busy = HashSet::from(["app".to_owned()]);
        assert!(plan(&[view(1)], &HashSet::new(), &moved, &[], &busy).is_empty());
        let gone =
            [ComposeContainer { workload: "deleted".into(), ..container("web", true, None) }];
        let found = plan(&[], &HashSet::new(), &gone, &[], &HashSet::new());
        assert_eq!(found, [Action::RemoveComposeProject("deleted".into())]);
    }
}
