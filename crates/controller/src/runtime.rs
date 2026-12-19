// SPDX-License-Identifier: AGPL-3.0-only
//! What the controller needs from a container runtime, and the Docker implementation.
//!
//! The trait exists so the swap logic can be tested without Docker and so a remote node (an agent
//! command instead of a local socket) can implement it later.

use bollard::Docker;
use bollard::errors::Error as DockerError;
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, HostConfig, PortBinding, RestartPolicy,
    RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
    InspectImageOptions, ListContainersOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StartContainerOptions, StopContainerOptionsBuilder,
};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::time::Duration;

/// Marks containers the engine created; everything else on the host is left alone.
pub const LABEL_MANAGED: &str = "engine.managed";
pub const LABEL_WORKLOAD: &str = "engine.workload";
pub const LABEL_RELEASE: &str = "engine.release";

/// Containers publish their port on the loopback address only; the edge runs on the same host.
const HOST_ADDRESS: &str = "127.0.0.1";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub workload: String,
    pub release: i64,
    pub container_port: u16,
    pub env: Vec<(String, String)>,
    pub memory_bytes: Option<i64>,
    pub nano_cpus: Option<i64>,
}

/// A container the engine manages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub id: String,
    pub workload: String,
    pub release: i64,
    pub running: bool,
    /// Port published on the host's loopback address.
    pub host_port: Option<u16>,
}

impl Instance {
    pub fn upstream(&self) -> Option<String> {
        self.host_port.map(|port| format!("{HOST_ADDRESS}:{port}"))
    }
}

// The controller runs on one thread, so the futures need not be `Send`.
#[allow(async_fn_in_trait)]
pub trait Runtime {
    /// Pulls the image if it is not present, creates and starts the container.
    async fn start(&self, spec: &ContainerSpec) -> Result<Instance, String>;
    /// Stops (waiting up to `grace`) and removes a container; succeeds when it is already gone.
    async fn stop(&self, id: &str, grace: Duration) -> Result<(), String>;
    /// All managed containers, running or not.
    async fn list(&self) -> Result<Vec<Instance>, String>;
    /// Running and not restarted since it was started: a container that crashed and was restarted
    /// by Docker's restart policy has not come up healthy.
    async fn is_running(&self, id: &str) -> bool;
    /// One HTTP GET against the container's published port; healthy means an answer below 500.
    async fn probe(&self, port: u16, path: &str) -> bool;
    /// The last lines a container wrote, for failure reports.
    async fn log_tail(&self, id: &str, lines: usize) -> String;
}

pub struct DockerRuntime {
    docker: Docker,
    http: reqwest::Client,
}

fn describe(error: DockerError) -> String {
    error.to_string()
}

fn is_not_found(error: &DockerError) -> bool {
    matches!(error, DockerError::DockerResponseServerError { status_code: 404, .. })
}

impl DockerRuntime {
    pub fn connect() -> Result<Self, String> {
        let docker = Docker::connect_with_local_defaults().map_err(describe)?;
        Ok(Self { docker, http: reqwest::Client::new() })
    }

    pub fn docker(&self) -> &Docker {
        &self.docker
    }

    async fn ensure_image(&self, image: &str) -> Result<(), String> {
        if self.docker.inspect_image(image, None::<InspectImageOptions>).await.is_ok() {
            return Ok(());
        }
        let options = CreateImageOptionsBuilder::new().from_image(image).build();
        let mut pull = self.docker.create_image(Some(options), None, None);
        while let Some(progress) = pull.next().await {
            progress.map_err(|error| format!("pulling {image}: {error}"))?;
        }
        Ok(())
    }

    async fn remove(&self, id: &str) -> Result<(), String> {
        let options = RemoveContainerOptionsBuilder::new().force(true).build();
        match self.docker.remove_container(id, Some(options)).await {
            Ok(()) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(describe(error)),
        }
    }

    async fn published_port(&self, id: &str, key: &str) -> Option<u16> {
        let info = self.docker.inspect_container(id, None::<InspectContainerOptions>).await.ok()?;
        let bindings = info.network_settings?.ports?.get(key)?.clone()?;
        bindings.into_iter().find_map(|binding| binding.host_port?.parse().ok())
    }
}

impl Runtime for DockerRuntime {
    async fn start(&self, spec: &ContainerSpec) -> Result<Instance, String> {
        self.ensure_image(&spec.image).await?;
        // A leftover of a crashed earlier attempt of this release would hold the name.
        self.remove(&spec.name).await?;

        let key = format!("{}/tcp", spec.container_port);
        let binding =
            PortBinding { host_ip: Some(HOST_ADDRESS.into()), host_port: Some(String::new()) };
        let labels = HashMap::from([
            (LABEL_MANAGED.to_owned(), "true".to_owned()),
            (LABEL_WORKLOAD.to_owned(), spec.workload.clone()),
            (LABEL_RELEASE.to_owned(), spec.release.to_string()),
        ]);
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            env: Some(spec.env.iter().map(|(key, value)| format!("{key}={value}")).collect()),
            labels: Some(labels),
            exposed_ports: Some(vec![key.clone()]),
            host_config: Some(HostConfig {
                port_bindings: Some(HashMap::from([(key.clone(), Some(vec![binding]))])),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    maximum_retry_count: None,
                }),
                memory: spec.memory_bytes,
                memory_swap: spec.memory_bytes, // equal to memory: no swap
                nano_cpus: spec.nano_cpus,
                ..Default::default()
            }),
            ..Default::default()
        };
        let options = CreateContainerOptionsBuilder::default().name(&spec.name).build();
        let created = self.docker.create_container(Some(options), body).await.map_err(describe)?;
        if let Err(error) =
            self.docker.start_container(&created.id, None::<StartContainerOptions>).await
        {
            let _ = self.remove(&created.id).await;
            return Err(format!("starting container: {error}"));
        }
        let host_port = self.published_port(&created.id, &key).await;
        Ok(Instance {
            id: created.id,
            workload: spec.workload.clone(),
            release: spec.release,
            running: true,
            host_port,
        })
    }

    async fn stop(&self, id: &str, grace: Duration) -> Result<(), String> {
        let seconds = i32::try_from(grace.as_secs()).unwrap_or(i32::MAX);
        let options = StopContainerOptionsBuilder::new().t(seconds).build();
        match self.docker.stop_container(id, Some(options)).await {
            Ok(_) => {}
            Err(error) if is_not_found(&error) => return Ok(()),
            Err(error) => return Err(describe(error)),
        }
        self.remove(id).await
    }

    async fn list(&self) -> Result<Vec<Instance>, String> {
        let filters = HashMap::from([("label", vec![format!("{LABEL_MANAGED}=true")])]);
        let options = ListContainersOptionsBuilder::default().all(true).filters(&filters).build();
        let containers = self.docker.list_containers(Some(options)).await.map_err(describe)?;
        Ok(containers
            .into_iter()
            .filter_map(|container| {
                let labels = container.labels?;
                Some(Instance {
                    id: container.id?,
                    workload: labels.get(LABEL_WORKLOAD)?.clone(),
                    release: labels.get(LABEL_RELEASE)?.parse().ok()?,
                    running: matches!(container.state, Some(ContainerSummaryStateEnum::RUNNING)),
                    host_port: container
                        .ports
                        .unwrap_or_default()
                        .iter()
                        .find_map(|port| port.public_port),
                })
            })
            .collect())
    }

    async fn is_running(&self, id: &str) -> bool {
        match self.docker.inspect_container(id, None::<InspectContainerOptions>).await {
            Ok(info) => {
                let running = info.state.and_then(|state| state.running).unwrap_or(false);
                running && info.restart_count.unwrap_or(0) == 0
            }
            Err(_) => false,
        }
    }

    async fn probe(&self, port: u16, path: &str) -> bool {
        let url = format!("http://{HOST_ADDRESS}:{port}{path}");
        match self.http.get(url).timeout(PROBE_TIMEOUT).send().await {
            Ok(response) => response.status().as_u16() < 500,
            Err(_) => false,
        }
    }

    async fn log_tail(&self, id: &str, lines: usize) -> String {
        let options =
            LogsOptionsBuilder::new().stdout(true).stderr(true).tail(&lines.to_string()).build();
        let mut stream = self.docker.logs(id, Some(options));
        let mut text = String::new();
        while let Some(Ok(output)) = stream.next().await {
            text.push_str(&output.to_string());
        }
        text
    }
}
