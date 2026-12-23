// SPDX-License-Identifier: FSL-1.1-ALv2
//! A stall must not be silent. The controller runs on one thread, so one call that never returns
//! (a Docker request, a database read) freezes every job without an error. [`watched`] wraps such
//! a call: when it runs longer than a limit, one line says what is waiting and for how long, and
//! another says when it ended. Nothing is cancelled or retried; this only makes the wait visible.

use crate::runtime::{
    ComposeContainer, ContainerSpec, Exec, Helper, Instance, PinnedImage, Runtime,
};
use contract::registries::Login;
use contract::requests::{Part, PartAction};
use std::collections::HashSet;
use std::fmt::Display;
use std::future::Future;
use std::time::Duration;
use tokio::fs::File;
use tokio::time::{Instant, sleep};

/// A Docker call or a step of the controller's own loop that takes longer than this is reported.
/// Pulls and image removal can legitimately take longer; the second line says how long it was.
pub const SLOW_CALL: Duration = Duration::from_secs(60);

/// Runs `fut`; logs once when it passes `after` and once when it ends (if it did).
pub async fn watched<T>(what: impl Display, after: Duration, fut: impl Future<Output = T>) -> T {
    watched_with(what, after, fut, |line| eprintln!("{line}")).await
}

pub async fn watched_with<T>(
    what: impl Display,
    after: Duration,
    fut: impl Future<Output = T>,
    log: impl Fn(String),
) -> T {
    let started = Instant::now();
    tokio::pin!(fut);
    tokio::select! {
        out = &mut fut => return out,
        () = sleep(after) => {}
    }
    log(format!("watchdog: {what} is still running after {} s", after.as_secs()));
    let out = fut.await;
    log(format!("watchdog: {what} finished after {} s", started.elapsed().as_secs()));
    out
}

/// A runtime whose calls are [`watched`] with [`SLOW_CALL`]; it forwards everything unchanged.
pub struct Watched<R>(pub R);

impl<R: Runtime> Runtime for Watched<R> {
    async fn prepare(&self, spec: &ContainerSpec) -> Result<Vec<String>, String> {
        let what = format!("docker preparation of {}", spec.name);
        watched(what, SLOW_CALL, self.0.prepare(spec)).await
    }
    async fn check_pool(&self, slice: &str) -> Result<(), String> {
        watched(format!("check of the pool {slice}"), SLOW_CALL, self.0.check_pool(slice)).await
    }
    async fn volumes_of(&self, workload: &str) -> Result<Vec<String>, String> {
        watched("docker list of volumes", SLOW_CALL, self.0.volumes_of(workload)).await
    }
    async fn start(&self, spec: &ContainerSpec) -> Result<Instance, String> {
        let what = format!("docker start of {} (release {})", spec.name, spec.release);
        watched(what, SLOW_CALL, self.0.start(spec)).await
    }
    async fn stop(&self, id: &str, grace: Duration) -> Result<(), String> {
        watched(format!("docker stop of {id}"), SLOW_CALL, self.0.stop(id, grace)).await
    }
    async fn halt(&self, id: &str, grace: Duration) -> Result<(), String> {
        watched(format!("docker halt of {id}"), SLOW_CALL, self.0.halt(id, grace)).await
    }
    async fn resume(&self, instance: &Instance) -> Result<Instance, String> {
        let what = format!("docker resume of {}", instance.id);
        watched(what, SLOW_CALL, self.0.resume(instance)).await
    }
    async fn inbound_connections(&self, id: &str, port: u16) -> Result<usize, String> {
        let what = format!("reading the connections of {id}");
        watched(what, SLOW_CALL, self.0.inbound_connections(id, port)).await
    }
    async fn ping(&self) -> Result<(), String> {
        watched("docker ping", SLOW_CALL, self.0.ping()).await
    }
    async fn list(&self) -> Result<Vec<Instance>, String> {
        watched("docker list of the managed containers", SLOW_CALL, self.0.list()).await
    }
    async fn is_running(&self, id: &str) -> bool {
        watched(format!("docker inspect of {id}"), SLOW_CALL, self.0.is_running(id)).await
    }
    async fn probe(&self, port: u16, path: &str) -> bool {
        watched(format!("health probe of port {port}"), SLOW_CALL, self.0.probe(port, path)).await
    }
    async fn exec(
        &self,
        id: &str,
        command: &str,
        tag: &str,
        timeout: Duration,
    ) -> Result<Exec, String> {
        let what = format!("command {tag} in {id}");
        watched(what, timeout + SLOW_CALL, self.0.exec(id, command, tag, timeout)).await
    }
    async fn pipe(
        &self,
        id: &str,
        command: &str,
        tag: &str,
        timeout: Duration,
        input: Option<File>,
        output: Option<File>,
    ) -> Result<Exec, String> {
        let what = format!("command {tag} in {id}");
        let call = self.0.pipe(id, command, tag, timeout, input, output);
        watched(what, timeout + SLOW_CALL, call).await
    }
    async fn start_helper(&self, helper: &Helper) -> Result<String, String> {
        let what = format!("docker start of {}", helper.name);
        watched(what, SLOW_CALL, self.0.start_helper(helper)).await
    }
    async fn remove_helper(&self, name: &str) {
        watched(format!("docker removal of {name}"), SLOW_CALL, self.0.remove_helper(name)).await
    }
    async fn kill_tagged(&self, id: &str, tag: &str) {
        watched(format!("stop of {tag} in {id}"), SLOW_CALL, self.0.kill_tagged(id, tag)).await
    }
    async fn check(&self, id: &str, command: &[&str]) -> bool {
        watched(format!("health command in {id}"), SLOW_CALL, self.0.check(id, command)).await
    }
    async fn pull_latest(&self, image: &str) -> Result<String, String> {
        watched(format!("docker pull of {image}"), SLOW_CALL, self.0.pull_latest(image)).await
    }
    async fn log_tail(&self, id: &str, lines: usize) -> String {
        watched(format!("docker logs of {id}"), SLOW_CALL, self.0.log_tail(id, lines)).await
    }
    async fn prune_images(&self, keep: &HashSet<String>) -> Result<Vec<String>, String> {
        watched("docker image cleanup", SLOW_CALL, self.0.prune_images(keep)).await
    }
    async fn image_size(&self, image: &str) -> Result<u64, String> {
        watched(format!("docker inspect of image {image}"), SLOW_CALL, self.0.image_size(image))
            .await
    }
    async fn image_id(&self, image: &str) -> Result<String, String> {
        watched(format!("docker inspect of image {image}"), SLOW_CALL, self.0.image_id(image)).await
    }
    async fn remove_image(&self, image: &str) -> Result<(), String> {
        watched(format!("docker removal of image {image}"), SLOW_CALL, self.0.remove_image(image))
            .await
    }
    async fn ensure_edge_network(&self) -> Result<(), String> {
        watched("docker network check", SLOW_CALL, self.0.ensure_edge_network()).await
    }
    async fn compose_containers(&self) -> Result<Vec<ComposeContainer>, String> {
        watched("docker list of the Compose containers", SLOW_CALL, self.0.compose_containers())
            .await
    }
    async fn part(&self, container: &ComposeContainer) -> Result<Part, String> {
        let what = format!("docker inspect of {}", container.id);
        watched(what, SLOW_CALL, self.0.part(container)).await
    }
    async fn act(&self, id: &str, action: PartAction) -> Result<(), String> {
        watched(format!("docker {action:?} of {id}"), SLOW_CALL, self.0.act(id, action)).await
    }
    async fn fetch(&self, image: &str, login: Option<&Login>) -> Result<(), String> {
        watched(format!("docker pull of {image}"), SLOW_CALL, self.0.fetch(image, login)).await
    }
    async fn pin_image(&self, image: &str) -> Result<PinnedImage, String> {
        watched(format!("docker pull of {image}"), SLOW_CALL, self.0.pin_image(image)).await
    }
    async fn ensure_link_network(&self, name: &str, subnet: &str) -> Result<(), String> {
        let what = format!("docker creation of network {name}");
        watched(what, SLOW_CALL, self.0.ensure_link_network(name, subnet)).await
    }
    async fn sick(&self) -> Result<Vec<(String, i64)>, String> {
        watched("docker list of unhealthy containers", SLOW_CALL, self.0.sick()).await
    }
    async fn link_networks(&self) -> Result<Vec<String>, String> {
        watched("docker list of link networks", SLOW_CALL, self.0.link_networks()).await
    }
    async fn cut_off(&self, container: &str) -> Result<(), String> {
        let what = format!("docker disconnect of {container}");
        watched(what, SLOW_CALL, self.0.cut_off(container)).await
    }
    async fn join(&self, container: &str, network: &str, alias: &str) -> Result<(), String> {
        let what = format!("docker connect of {container} to {network}");
        watched(what, SLOW_CALL, self.0.join(container, network, alias)).await
    }
    async fn remove_link_network(&self, name: &str) -> Result<(), String> {
        let what = format!("docker removal of network {name}");
        watched(what, SLOW_CALL, self.0.remove_link_network(name)).await
    }
    async fn network_subnets(&self) -> Result<Vec<(String, String)>, String> {
        watched("docker list of networks", SLOW_CALL, self.0.network_subnets()).await
    }
}

#[cfg(test)]
mod tests {
    use super::watched_with;
    use std::cell::RefCell;
    use std::time::Duration;
    use tokio::time::sleep;

    /// A method left out here would silently use the trait's default ("cannot run commands").
    #[test]
    fn every_method_of_the_runtime_is_forwarded() {
        let source = include_str!("runtime.rs");
        let methods =
            source.split("pub trait Runtime").nth(1).unwrap().split("\n}\n").next().unwrap();
        let methods: Vec<&str> =
            methods.split("async fn ").skip(1).map(|m| m.split('(').next().unwrap()).collect();
        assert!(methods.len() > 20);
        for method in methods {
            let call = format!("self.0.{method}(");
            assert!(include_str!("watch.rs").contains(&call), "{method} is not forwarded");
        }
    }

    #[tokio::test]
    async fn a_slow_call_logs_twice_and_a_fast_one_never() {
        let lines = RefCell::new(Vec::new());
        let log = |line: String| lines.borrow_mut().push(line);

        let fast = watched_with("fast", Duration::from_millis(200), async { 1 }, &log).await;
        assert_eq!(fast, 1);
        assert!(lines.borrow().is_empty());

        let slow = watched_with(
            "the slow call",
            Duration::from_millis(30),
            async {
                sleep(Duration::from_millis(120)).await;
                2
            },
            &log,
        )
        .await;
        assert_eq!(slow, 2, "the value is passed through");
        let lines = lines.borrow();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("the slow call is still running after 0 s"), "{lines:?}");
        assert!(lines[1].contains("the slow call finished after"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_dropped_call_logs_the_first_line_only() {
        let lines = RefCell::new(Vec::new());
        let log = |line: String| lines.borrow_mut().push(line);
        let never =
            watched_with("never", Duration::from_millis(20), std::future::pending::<()>(), &log);
        let _ = tokio::time::timeout(Duration::from_millis(100), never).await;
        assert_eq!(lines.borrow().len(), 1);
    }
}
