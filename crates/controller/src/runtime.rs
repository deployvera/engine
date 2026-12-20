// SPDX-License-Identifier: AGPL-3.0-only
//! What the controller needs from a container runtime, and the Docker implementation.
//!
//! The trait exists so the swap logic can be tested without Docker and so a remote node (an agent
//! command instead of a local socket) can implement it later.

use bollard::Docker;
use bollard::errors::Error as DockerError;
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, HostConfig, HostConfigLogConfig,
    NetworkCreateRequest, PortBinding, RestartPolicy, RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
    InspectImageOptions, ListContainersOptionsBuilder, ListImagesOptionsBuilder,
    LogsOptionsBuilder, PruneImagesOptionsBuilder, RemoveContainerOptionsBuilder,
    RemoveImageOptions, StartContainerOptions, StopContainerOptionsBuilder,
};
use contract::model::is_engine_image;
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

// Marks containers the engine created; everything else on the host is left alone.
pub use contract::{LABEL_MANAGED, LABEL_RELEASE, LABEL_WORKLOAD};

/// Containers publish their port on the loopback address only; the edge runs on the same host.
const HOST_ADDRESS: &str = "127.0.0.1";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The bridge network every managed container joins. Containers on it cannot talk to each other
/// (`enable_icc=false`) but can reach the internet; the edge reaches them through the published
/// loopback port. One shared network, not one per workload: Docker's default address pools hold
/// only a few hundred networks, and every network costs a bridge device and firewall rules.
pub const NETWORK: &str = "engine";

/// Capabilities a container keeps. Everything else is dropped; images that run as root and
/// change ownership of their files at start (`chown`, `su`) still work. Notably gone: `NET_RAW`
/// (packet forging), `MKNOD`, `SETFCAP`, `SETPCAP`, `SYS_CHROOT`, `AUDIT_WRITE`, `FSETID`.
const KEPT_CAPABILITIES: [&str; 7] =
    ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID", "KILL", "NET_BIND_SERVICE"];

/// Container logs live on the host's disk: three files of 10 MB at most per container, compressed.
const LOG_DRIVER: &str = "local";
const LOG_MAX_SIZE: &str = "10m";
const LOG_MAX_FILES: &str = "3";

/// Size of the in-memory `/tmp` of a read-only container (it counts against the memory limit).
const TMPFS_TMP: &str = "rw,nosuid,size=64m";

/// Limits applied to every container; a workload's own limit wins for memory.
#[derive(Debug, Clone, Copy)]
pub struct Hardening {
    /// Memory limit of a container that sets none, in bytes.
    pub default_memory_bytes: i64,
    pub pids_limit: i64,
}

impl Default for Hardening {
    fn default() -> Self {
        Self { default_memory_bytes: 512 << 20, pids_limit: 512 }
    }
}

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
    pub read_only: bool,
    pub user: Option<String>,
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
    /// Stops a container but keeps it (scale to zero); succeeds when it is stopped or gone.
    async fn halt(&self, _id: &str, _grace: Duration) -> Result<(), String> {
        Err("this runtime cannot halt a container".into())
    }
    /// Starts a halted container again and returns it with its (new) published port.
    async fn resume(&self, _instance: &Instance) -> Result<Instance, String> {
        Err("this runtime cannot resume a container".into())
    }
    /// All managed containers, running or not.
    async fn list(&self) -> Result<Vec<Instance>, String>;
    /// Running and not restarted since it was started: a container that crashed and was restarted
    /// by Docker's restart policy has not come up healthy.
    async fn is_running(&self, id: &str) -> bool;
    /// One HTTP GET against the container's published port; healthy means an answer below 500.
    async fn probe(&self, port: u16, path: &str) -> bool;
    /// The last lines a container wrote, for failure reports.
    async fn log_tail(&self, id: &str, lines: usize) -> String;
    /// Removes every engine-built image tag (`engine/...`) that is not in `keep`, and the layers
    /// nothing uses any more. Returns the number of tags removed. Runtimes without images do
    /// nothing.
    async fn prune_images(&self, _keep: &HashSet<String>) -> Result<usize, String> {
        Ok(0)
    }
    /// Size in bytes of a local image (shadow builds report it before removing the image).
    async fn image_size(&self, _image: &str) -> Result<u64, String> {
        Err("this runtime has no images".into())
    }
    /// Removes one image tag (and the layers only it used); succeeds when it is already gone.
    async fn remove_image(&self, _image: &str) -> Result<(), String> {
        Ok(())
    }
}

pub struct DockerRuntime {
    docker: Docker,
    http: reqwest::Client,
    hardening: Hardening,
}

/// Images the engine built (`engine/...`) and local image ids exist only on this host. When one is
/// gone (cleaned up) the name must not fall through to a pull: it would fetch whatever a stranger
/// published under that name on a public registry.
fn refuse_pull(image: &str) -> Option<String> {
    is_engine_image(image)
        .then(|| format!("image {image} was cleaned up and cannot be pulled; rebuild the release"))
}

fn describe(error: DockerError) -> String {
    error.to_string()
}

fn is_not_found(error: &DockerError) -> bool {
    matches!(error, DockerError::DockerResponseServerError { status_code: 404, .. })
}

impl DockerRuntime {
    pub fn connect() -> Result<Self, String> {
        Self::connect_with(Hardening::default())
    }

    pub fn connect_with(hardening: Hardening) -> Result<Self, String> {
        let docker = Docker::connect_with_local_defaults().map_err(describe)?;
        Ok(Self { docker, http: reqwest::Client::new(), hardening })
    }

    /// Creates the shared network if it is not there yet (a race with another creator is fine).
    async fn ensure_network(&self) -> Result<(), String> {
        let request = NetworkCreateRequest {
            name: NETWORK.into(),
            driver: Some("bridge".into()),
            options: Some(HashMap::from([(
                "com.docker.network.bridge.enable_icc".to_owned(),
                "false".to_owned(),
            )])),
            labels: Some(HashMap::from([(LABEL_MANAGED.to_owned(), "true".to_owned())])),
            ..Default::default()
        };
        match self.docker.create_network(request).await {
            Ok(_) => Ok(()),
            Err(DockerError::DockerResponseServerError { status_code: 409, .. }) => Ok(()),
            Err(error) => Err(format!("creating the {NETWORK} network: {error}")),
        }
    }

    pub fn docker(&self) -> &Docker {
        &self.docker
    }

    async fn ensure_image(&self, image: &str) -> Result<(), String> {
        if self.docker.inspect_image(image, None::<InspectImageOptions>).await.is_ok() {
            return Ok(());
        }
        if let Some(refusal) = refuse_pull(image) {
            return Err(refusal);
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
        self.ensure_network().await?;
        // A leftover of a crashed earlier attempt of this release would hold the name.
        self.remove(&spec.name).await?;

        let memory = Some(spec.memory_bytes.unwrap_or(self.hardening.default_memory_bytes));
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
            user: spec.user.clone(),
            exposed_ports: Some(vec![key.clone()]),
            host_config: Some(HostConfig {
                port_bindings: Some(HashMap::from([(key.clone(), Some(vec![binding]))])),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    maximum_retry_count: None,
                }),
                memory,
                memory_swap: memory, // equal to memory: no swap
                nano_cpus: spec.nano_cpus,
                pids_limit: Some(self.hardening.pids_limit),
                network_mode: Some(NETWORK.into()),
                cap_drop: Some(vec!["ALL".into()]),
                cap_add: Some(KEPT_CAPABILITIES.iter().map(|name| (*name).to_owned()).collect()),
                // Docker's default seccomp profile stays on: it is only off with `unconfined`.
                security_opt: Some(vec!["no-new-privileges".into()]),
                privileged: Some(false),
                readonly_rootfs: Some(spec.read_only),
                tmpfs: spec
                    .read_only
                    .then(|| HashMap::from([("/tmp".to_owned(), TMPFS_TMP.to_owned())])),
                log_config: Some(HostConfigLogConfig {
                    typ: Some(LOG_DRIVER.into()),
                    config: Some(HashMap::from([
                        ("max-size".to_owned(), LOG_MAX_SIZE.to_owned()),
                        ("max-file".to_owned(), LOG_MAX_FILES.to_owned()),
                    ])),
                }),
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

    async fn halt(&self, id: &str, grace: Duration) -> Result<(), String> {
        let seconds = i32::try_from(grace.as_secs()).unwrap_or(i32::MAX);
        let options = StopContainerOptionsBuilder::new().t(seconds).build();
        // bollard counts Docker's 304 (already stopped) as success.
        match self.docker.stop_container(id, Some(options)).await {
            Ok(_) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(describe(error)),
        }
    }

    async fn resume(&self, instance: &Instance) -> Result<Instance, String> {
        self.docker
            .start_container(&instance.id, None::<StartContainerOptions>)
            .await
            .map_err(|error| format!("starting container: {error}"))?;
        // The published port is chosen again at every start.
        let info = self
            .docker
            .inspect_container(&instance.id, None::<InspectContainerOptions>)
            .await
            .map_err(describe)?;
        let host_port = info
            .network_settings
            .and_then(|settings| settings.ports)
            .into_iter()
            .flatten()
            .filter_map(|(_, bindings)| bindings)
            .flatten()
            .find_map(|binding| binding.host_port?.parse().ok());
        Ok(Instance { running: true, host_port, ..instance.clone() })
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

    async fn image_size(&self, image: &str) -> Result<u64, String> {
        let info = self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .map_err(describe)?;
        Ok(info.size.and_then(|size| u64::try_from(size).ok()).unwrap_or(0))
    }

    async fn remove_image(&self, image: &str) -> Result<(), String> {
        // Removing the last tag also removes the layers nothing else uses; the hourly cleanup
        // prunes what is left (it must not run while another build is importing its image).
        match self.docker.remove_image(image, None::<RemoveImageOptions>, None).await {
            Ok(_) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(describe(error)),
        }
    }

    async fn prune_images(&self, keep: &HashSet<String>) -> Result<usize, String> {
        let filters = HashMap::from([("reference", vec!["engine/*".to_owned()])]);
        let options = ListImagesOptionsBuilder::default().filters(&filters).build();
        let images = self.docker.list_images(Some(options)).await.map_err(describe)?;
        let mut removed = 0;
        for tag in images.into_iter().flat_map(|image| image.repo_tags) {
            // Not forced: an image a container still uses stays.
            if !keep.contains(&tag)
                && self.docker.remove_image(&tag, None::<RemoveImageOptions>, None).await.is_ok()
            {
                removed += 1;
            }
        }
        // Layers of removed tags and of superseded builds.
        let filters = HashMap::from([("dangling", vec!["true".to_owned()])]);
        let options = PruneImagesOptionsBuilder::default().filters(&filters).build();
        self.docker.prune_images(Some(options)).await.map_err(describe)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::refuse_pull;

    #[test]
    fn built_images_are_never_pulled() {
        let refusal = refuse_pull("engine/app:3").unwrap();
        assert!(refusal.contains("engine/app:3") && refusal.contains("rebuild the release"));
        assert!(refuse_pull("docker.io/engine/app:3").is_some());
        assert!(
            refuse_pull("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                .is_some()
        );
        assert!(refuse_pull("busybox:1").is_none());
        assert!(refuse_pull("ghcr.io/org/app:1.2").is_none());
    }
}
