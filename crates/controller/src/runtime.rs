// SPDX-License-Identifier: FSL-1.1-ALv2
//! What the controller needs from a container runtime, and the Docker implementation.
//!
//! The trait exists so the swap logic can be tested without Docker and so a remote node (an agent
//! command instead of a local socket) can implement it later.

use crate::pool;
use crate::work::log_tail;
use bollard::Docker;
use bollard::auth::DockerCredentials;
use bollard::container::LogOutput;
use bollard::errors::Error as DockerError;
use bollard::exec::{StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, ContainerSummaryNetworkSettings,
    ContainerSummaryStateEnum, EndpointSettings, ExecConfig, HostConfig, HostConfigLogConfig, Ipam,
    IpamConfig, Mount, MountType, MountVolumeOptions, NetworkConnectRequest, NetworkCreateRequest,
    NetworkDisconnectRequest, PortBinding, RestartPolicy, RestartPolicyNameEnum,
    SystemInfoCgroupDriverEnum, VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
    InspectImageOptions, InspectNetworkOptions, ListContainersOptionsBuilder,
    ListImagesOptionsBuilder, ListVolumesOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, RemoveImageOptions, RestartContainerOptionsBuilder,
    StartContainerOptions, StopContainerOptionsBuilder,
};
use contract::model::{ClientIpMode, VOLUME_PREFIX, is_engine_image, within};
use contract::registries::Login;
use contract::requests::{MAX_LOG_BYTES, Part, PartAction};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::OnceCell;

// Marks containers the engine created; everything else on the host is left alone.
pub use contract::{LABEL_COMPOSE, LABEL_MANAGED, LABEL_RELEASE, LABEL_UID, LABEL_WORKLOAD};

/// Containers publish their port on the loopback address only; the edge runs on the same host.
const HOST_ADDRESS: &str = "127.0.0.1";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Docker's own default: how long a part of a stack has to end before it is killed (seconds).
const PART_GRACE: i32 = 10;
/// On everything Compose creates.
const LABEL_PROJECT: &str = "com.docker.compose.project";

/// The bridge network every managed container joins. Containers on it cannot talk to each other
/// (`enable_icc=false`) but can reach the internet; the edge reaches them through the published
/// loopback port. One shared network, not one per workload: Docker's default address pools hold
/// only a few hundred networks, and every network costs a bridge device and firewall rules.
pub const NETWORK: &str = "engine";

/// Name prefix of the private network of one application and one database.
pub const LINK_PREFIX: &str = "engine-link_";
const LABEL_LINK: &str = "engine.link";
/// `read` or `write` on a [`Helper`]. A helper carries no [`LABEL_MANAGED`]: it is no workload.
const LABEL_HELPER: &str = "engine.helper";
/// What a [`Helper`] runs: GNU tar with extended attributes, on the Debian of the engine's own
/// Postgres. Pulled when it is not on the node.
const HELPER_IMAGE: &str = "postgres:18-trixie";
/// The image declares a volume here; a tmpfs keeps Docker from making an anonymous one.
const HELPER_IMAGE_VOLUME: &str = "/var/lib/postgresql";
const HELPER_MEMORY: i64 = 512 << 20;
const HELPER_PIDS: i64 = 128;
/// It ends by itself should nothing remove it (seconds). Longer than any job.
const HELPER_LIFE: &str = "86400";

const ICC_OPTION: &str = "com.docker.network.bridge.enable_icc";
/// One health command inside a container.
const EXEC_TIMEOUT: Duration = Duration::from_secs(5);
/// Read at once from a file that is fed to a command.
const COPY_BUFFER: usize = 64 * 1024;

/// Capabilities a container keeps. Everything else is dropped; images that run as root and
/// change ownership of their files at start (`chown`, `su`) still work. Notably gone: `NET_RAW`
/// (packet forging), `MKNOD`, `SETFCAP`, `SETPCAP`, `SYS_CHROOT`, `AUDIT_WRITE`, `FSETID`.
const KEPT_CAPABILITIES: [&str; 7] =
    ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID", "KILL", "NET_BIND_SERVICE"];

/// Container logs live on the host's disk: three files of 10 MB at most per container.
/// `json-file`, not `local`: the platform's permanent log collector reads the json files.
const LOG_DRIVER: &str = "json-file";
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
    /// The workload's `uid`: its volumes carry it, and no other workload's may be mounted.
    pub uid: String,
    pub release: i64,
    pub container_port: u16,
    pub env: Vec<(String, String)>,
    pub memory_bytes: Option<i64>,
    pub nano_cpus: Option<i64>,
    pub read_only: bool,
    pub user: Option<String>,
    /// `(Docker volume name, container path)`: named volumes of this workload only.
    pub volumes: Vec<(String, String)>,
    /// Replaces the image's command.
    pub command: Option<Vec<String>>,
    /// Replaces the image's entrypoint; the image's command is then not used.
    pub entrypoint: Option<Vec<String>>,
    /// Size of `/dev/shm`; `None` keeps Docker's 64 MB.
    pub shm_bytes: Option<i64>,
    /// Publish `container_port` on the host's loopback address (not databases).
    pub publish: bool,
    /// Also publish `container_port` on this address and port (a database on the VPN).
    pub publish_at: Option<(std::net::IpAddr, u16)>,
    /// Link networks to join, where the container answers as its workload id. They must exist.
    pub networks: Vec<String>,
    /// The resource pool the container runs in ([`crate::pool`]).
    pub cgroup_parent: Option<String>,
}

/// A container of a Compose workload's project. These are not [`Instance`]s: they carry no
/// `engine.managed` label, so the single-container logic (swap, leftovers, orphans) never sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeContainer {
    pub id: String,
    pub workload: String,
    pub release: i64,
    /// The Compose service (`com.docker.compose.service`).
    pub service: String,
    pub running: bool,
    /// Address on the edge network; only routed services have one.
    pub edge_ip: Option<String>,
}

/// A throwaway container that holds volumes of one workload for a backup or a restore: no network,
/// a read-only root, each volume at `/v/<directory>`.
#[derive(Debug, Clone)]
pub struct Helper {
    /// Container name.
    pub name: String,
    pub workload: String,
    /// The volumes must carry it, as for [`ContainerSpec::uid`].
    pub uid: String,
    /// `(Docker volume name, directory below /v)`.
    pub volumes: Vec<(String, String)>,
    /// Restores create and fill volumes; backups mount existing ones read-only.
    pub write: bool,
}

/// How a command run inside a container ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exec {
    /// `None`: it did not finish in time.
    pub exit_code: Option<i64>,
    /// The end of what it printed (stdout and stderr), at most [`EXEC_OUTPUT_BYTES`].
    pub output: String,
}

pub const EXEC_OUTPUT_BYTES: usize = 16 * 1024;
/// Set on every process of an exec'd command (children inherit it), so they can be found again.
const EXEC_TAG: &str = "ENGINE_EXEC";
/// Kills every process carrying the tag given as `$0`. Twice, for what forked meanwhile.
const KILL_TAGGED: &str = "for pass in 1 2; do for d in /proc/[0-9]*; do \
    tr '\\0' '\\n' 2>/dev/null < $d/environ | grep -qxF \"ENGINE_EXEC=$0\" \
    && kill -9 ${d#/proc/} 2>/dev/null; done; done; true";

/// An image the engine will run: a reference that cannot move, and the local image id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedImage {
    /// `repository@sha256:...` for a registry image, the tag itself for an image built here.
    pub reference: String,
    pub id: String,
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
    /// `ip:port` of the container on the `engine` network (what the transparent hop dials).
    pub address: Option<String>,
    /// The link networks the container is attached to.
    pub links: Vec<String>,
}

impl Instance {
    pub fn upstream(&self) -> Option<String> {
        self.host_port.map(|port| format!("{HOST_ADDRESS}:{port}"))
    }

    /// The address the workload's routes point at. A transparent workload is routed to the
    /// container's own address; without one it keeps the loopback upstream, which the edge
    /// refuses for a transparent route (503, fail closed) rather than serving it as header mode.
    pub fn route_upstream(&self, mode: ClientIpMode) -> Option<String> {
        match mode {
            ClientIpMode::Transparent => self.address.clone().or_else(|| self.upstream()),
            ClientIpMode::Header => self.upstream(),
        }
    }
}

// The controller runs on one thread, so the futures need not be `Send`.
#[allow(async_fn_in_trait)]
pub trait Runtime {
    /// Everything [`Runtime::start`] needs that can be done while the old container still runs:
    /// the image, the network and the volumes. Returns the directories the image declares as
    /// volumes that no volume of the spec covers (what is written there does not survive).
    async fn prepare(&self, _spec: &ContainerSpec) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Is the resource pool here, with its limits ([`crate::pool::check`])? [`Runtime::prepare`],
    /// [`Runtime::start`] and [`Runtime::resume`] ask this themselves.
    async fn check_pool(&self, _slice: &str) -> Result<(), String> {
        Ok(())
    }
    /// Names of the volumes labelled with this workload. Nothing in the engine removes them.
    async fn volumes_of(&self, _workload: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Pulls the image if it is not present, creates and starts the container. Refuses when
    /// another container that is not stopped mounts one of the volumes.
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
    /// Established inbound TCP connections to `port` inside the container's network namespace
    /// (scale to zero must not stop a container somebody is talking to). `Err` when the table
    /// cannot be read or does not belong to a server on `port`: the caller then treats the
    /// container as busy.
    async fn inbound_connections(&self, _id: &str, _port: u16) -> Result<usize, String> {
        Err("this runtime cannot count connections".into())
    }
    /// Does the container engine answer? Goes into the controller's heartbeat, so the API (which
    /// has no Docker access) can report it.
    async fn ping(&self) -> Result<(), String> {
        Ok(())
    }
    /// All managed containers, running or not.
    async fn list(&self) -> Result<Vec<Instance>, String>;
    /// `(workload, release)` of the managed containers Docker keeps restarting or calls unhealthy.
    async fn sick(&self) -> Result<Vec<(String, i64)>, String> {
        Ok(Vec::new())
    }
    /// Running and not restarted since it was started: a container that crashed and was restarted
    /// by Docker's restart policy has not come up healthy.
    async fn is_running(&self, id: &str) -> bool;
    /// One HTTP GET against the container's published port; healthy means an answer below 500.
    async fn probe(&self, port: u16, path: &str) -> bool;
    /// Runs `command` with the container's `/bin/sh -c`, as the container's user and within its
    /// limits. The command is one argument, never part of a host command line. On a timeout its
    /// processes (found by `tag`) are killed.
    async fn exec(
        &self,
        _id: &str,
        _command: &str,
        _tag: &str,
        _timeout: Duration,
    ) -> Result<Exec, String> {
        Err("this runtime cannot run commands".into())
    }
    /// [`Runtime::exec`] with files of the node as its stdin and stdout; `Exec::output` is then
    /// stderr only. Nothing is held in memory. The command must know how much it reads (`head -c`):
    /// Docker does not pass the end of `input` on reliably.
    async fn pipe(
        &self,
        _id: &str,
        _command: &str,
        _tag: &str,
        _timeout: Duration,
        _input: Option<File>,
        _output: Option<File>,
    ) -> Result<Exec, String> {
        Err("this runtime cannot run commands".into())
    }
    /// Creates and starts a [`Helper`] and returns its id, to [`Runtime::pipe`] into.
    async fn start_helper(&self, _helper: &Helper) -> Result<String, String> {
        Err("this runtime cannot read volumes".into())
    }
    /// Removes a helper by name or id; succeeds when there is none. Its volumes stay.
    async fn remove_helper(&self, _name: &str) {}
    /// Kills what an earlier [`Runtime::exec`] or [`Runtime::pipe`] with this tag left running.
    async fn kill_tagged(&self, _id: &str, _tag: &str) {}
    /// Runs `command` inside the container; healthy means it ran and exited 0.
    async fn check(&self, _id: &str, _command: &[&str]) -> bool {
        false
    }
    /// Pulls the image even when the tag is already here (a database takes the newest minor of its
    /// major at every deploy) and returns the digest reference it resolved to.
    async fn pull_latest(&self, _image: &str) -> Result<String, String> {
        Err("this runtime has no images".into())
    }
    /// The last lines a container wrote, for failure reports.
    async fn log_tail(&self, id: &str, lines: usize) -> String;
    /// Removes every engine-built image tag (`engine/...`) that is not in `keep`, and the layers
    /// nothing uses any more. Returns the tags removed (the caller records them on the releases).
    /// Runtimes without images do nothing.
    async fn prune_images(&self, _keep: &HashSet<String>) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Size in bytes of a local image (shadow builds report it before removing the image).
    async fn image_size(&self, _image: &str) -> Result<u64, String> {
        Err("this runtime has no images".into())
    }
    /// The local image id (`sha256:...`, what `docker image inspect --format '{{.Id}}'` prints) of
    /// an image tag. Not a registry digest: once images are pushed, the release records that.
    async fn image_id(&self, _image: &str) -> Result<String, String> {
        Err("this runtime has no images".into())
    }
    /// Removes one image tag (and the layers only it used); succeeds when it is already gone.
    async fn remove_image(&self, _image: &str) -> Result<(), String> {
        Ok(())
    }
    /// Makes sure the shared edge network exists (Compose declares it as external).
    async fn ensure_edge_network(&self) -> Result<(), String> {
        Ok(())
    }
    /// Every container of a Compose workload, running or not.
    async fn compose_containers(&self) -> Result<Vec<ComposeContainer>, String> {
        Ok(Vec::new())
    }
    /// What Docker says about one container of a stack.
    async fn part(&self, _container: &ComposeContainer) -> Result<Part, String> {
        Err("this runtime has no parts".into())
    }
    /// Starts, stops or restarts one container of a stack, which stays.
    async fn act(&self, _id: &str, _action: PartAction) -> Result<(), String> {
        Err("this runtime has no parts".into())
    }
    /// Pulls the image with this login, unless it is here. Without a login it is pulled even when
    /// it is here: the registry says whether everybody may have it.
    async fn fetch(&self, _image: &str, _login: Option<&Login>) -> Result<(), String> {
        Ok(())
    }
    /// Pulls the image when it is not here and returns what it resolved to.
    async fn pin_image(&self, _image: &str) -> Result<PinnedImage, String> {
        Err("this runtime has no images".into())
    }
    /// Creates the internal network of a link, unless it is there.
    async fn ensure_link_network(&self, _name: &str, _subnet: &str) -> Result<(), String> {
        Err("this runtime has no link networks".into())
    }
    /// Names of the link networks that exist.
    async fn link_networks(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Attaches a container to a link network under `alias`; succeeds when it already is.
    /// Takes the container off every network: nothing reaches it and it publishes nothing, while
    /// commands still run in it. [`Runtime::join`] puts it back.
    async fn cut_off(&self, _container: &str) -> Result<(), String> {
        Err("this runtime cannot disconnect containers".into())
    }
    async fn join(&self, _container: &str, _network: &str, _alias: &str) -> Result<(), String> {
        Err("this runtime has no link networks".into())
    }
    /// Detaches every container, stopped ones too (one that still names a removed network cannot
    /// start again), and removes the network.
    async fn remove_link_network(&self, _name: &str) -> Result<(), String> {
        Err("this runtime has no link networks".into())
    }
    /// `(network name, subnet)` of every Docker network, to cut a free subnet for a new project.
    async fn network_subnets(&self) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }
}

/// What one table of `/proc/<pid>/net/tcp` (or `tcp6`) says about a local TCP port.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PortUse {
    /// Sockets in state ESTABLISHED (`01`) whose local end is the port: inbound connections.
    pub established: usize,
    /// A socket in state LISTEN (`0A`) on the port.
    pub listening: bool,
}

/// Parses a `/proc/net/tcp` style table. Rows read `sl local remote st ...`, addresses as
/// `HEXADDR:HEXPORT`; the header line has no `:` in its second field and is skipped. Only the
/// LOCAL port counts: a connection the container opened itself to a remote `port` is not inbound.
pub fn port_use(table: &str, port: u16) -> PortUse {
    let mut found = PortUse::default();
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let (Some(local), Some(state)) = (fields.nth(1), fields.nth(1)) else { continue };
        let Some((_, local_port)) = local.rsplit_once(':') else { continue };
        if u16::from_str_radix(local_port, 16) != Ok(port) {
            continue;
        }
        match state {
            "01" => found.established += 1,
            "0A" => found.listening = true,
            _ => {}
        }
    }
    found
}

/// Reads the IPv4 and IPv6 tables of the network namespace of process `pid`. `tcp6` is optional
/// (a namespace without IPv6 has none); any other failure is an error.
fn read_port_use(pid: i64, port: u16) -> Result<PortUse, String> {
    let read = |name: &str| std::fs::read_to_string(format!("/proc/{pid}/net/{name}"));
    let v4 = read("tcp").map_err(|error| format!("reading /proc/{pid}/net/tcp: {error}"))?;
    let v6 = match read("tcp6") {
        Ok(table) => table,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("reading /proc/{pid}/net/tcp6: {error}")),
    };
    let (v4, v6) = (port_use(&v4, port), port_use(&v6, port));
    Ok(PortUse {
        established: v4.established + v6.established,
        listening: v4.listening || v6.listening,
    })
}

pub struct DockerRuntime {
    docker: Docker,
    http: reqwest::Client,
    hardening: Hardening,
    cgroup_root: PathBuf,
    /// Asked once: changing it takes a new daemon configuration.
    systemd_cgroups: OnceCell<bool>,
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
        // A probe needs no keep-alive: an idle pooled connection to the app is an open inbound
        // connection (see `inbound_connections`) and would keep it awake for the pool's 90 s.
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|error| error.to_string())?;
        let cgroup_root = pool::CGROUP_ROOT.into();
        Ok(Self { docker, http, hardening, cgroup_root, systemd_cgroups: OnceCell::new() })
    }

    /// Reads the limits of resource pools below another directory (tests).
    pub fn with_cgroup_root(self, root: &Path) -> Self {
        Self { cgroup_root: root.to_owned(), ..self }
    }

    /// Creates the shared network if it is not there yet (a race with another creator is fine).
    /// An existing one must keep containers apart, or nothing is started on it.
    async fn ensure_network(&self) -> Result<(), String> {
        let request = NetworkCreateRequest {
            name: NETWORK.into(),
            driver: Some("bridge".into()),
            options: Some(HashMap::from([(ICC_OPTION.to_owned(), "false".to_owned())])),
            labels: Some(HashMap::from([(LABEL_MANAGED.to_owned(), "true".to_owned())])),
            ..Default::default()
        };
        match self.docker.create_network(request).await {
            Ok(_) => Ok(()),
            Err(DockerError::DockerResponseServerError { status_code: 409, .. }) => {
                let found = self
                    .docker
                    .inspect_network(NETWORK, None::<InspectNetworkOptions>)
                    .await
                    .map_err(describe)?;
                check_isolation(found.options.as_ref())
            }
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
        self.pull(image, None).await
    }

    async fn pull(&self, image: &str, login: Option<&Login>) -> Result<(), String> {
        let credentials = login.map(|login| DockerCredentials {
            username: Some(login.username.clone()),
            password: Some(login.password.clone()),
            serveraddress: Some(login.key().to_owned()),
            ..Default::default()
        });
        let options = CreateImageOptionsBuilder::new().from_image(image).build();
        let mut pull = self.docker.create_image(Some(options), None, credentials);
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

    /// Creates the volume if it is not there, and refuses one that is not labelled as this
    /// workload's (created by hand, or by Docker for a mount of a missing volume) or that belongs
    /// to a deleted workload of the same id. Never relabels or removes one.
    async fn ensure_volume(&self, name: &str, workload: &str, uid: &str) -> Result<(), String> {
        let volume = match self.docker.inspect_volume(name).await {
            Ok(volume) => volume,
            Err(error) if is_not_found(&error) => {
                let request = VolumeCreateRequest {
                    name: Some(name.to_owned()),
                    labels: Some(HashMap::from([
                        (LABEL_MANAGED.to_owned(), "true".to_owned()),
                        (LABEL_WORKLOAD.to_owned(), workload.to_owned()),
                        (LABEL_UID.to_owned(), uid.to_owned()),
                    ])),
                    ..Default::default()
                };
                self.docker.create_volume(request).await.map_err(describe)?
            }
            Err(error) => return Err(describe(error)),
        };
        check_owner(name, &volume.labels, workload, uid)
    }

    async fn helper(&self, helper: &Helper) -> Result<String, String> {
        let Helper { name, workload, uid, volumes, write } = helper;
        self.ensure_image(HELPER_IMAGE).await?;
        self.remove(name).await?;
        for (volume, _) in volumes {
            if *write {
                self.ensure_volume(volume, workload, uid).await?;
                self.ensure_unused(volume, "").await?;
            } else {
                // Mounting a missing volume would create it, without the labels.
                match self.docker.inspect_volume(volume).await {
                    // Compose made it, for the project of this workload.
                    Ok(found)
                        if found.labels.get(LABEL_PROJECT) == Some(&format!("dv-{workload}")) => {}
                    Ok(found) => check_owner(volume, &found.labels, workload, uid)?,
                    Err(error) if is_not_found(&error) => {
                        return Err(format!("volume {volume} does not exist: never deployed?"));
                    }
                    Err(error) => return Err(describe(error)),
                }
            }
        }
        let mounts = volumes
            .iter()
            .map(|(volume, directory)| Mount {
                typ: Some(MountType::VOLUME),
                source: Some(volume.clone()),
                target: Some(format!("/v/{directory}")),
                read_only: Some(!write),
                volume_options: Some(MountVolumeOptions {
                    no_copy: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        // To read other users' files, or to write them with their owners, modes and attributes.
        let capabilities: &[&str] = if *write {
            &["CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID", "SETFCAP"]
        } else {
            &["DAC_READ_SEARCH"]
        };
        let access = if *write { "write" } else { "read" };
        let body = ContainerCreateBody {
            image: Some(HELPER_IMAGE.into()),
            labels: Some(HashMap::from([
                (LABEL_HELPER.to_owned(), access.to_owned()),
                (LABEL_WORKLOAD.to_owned(), workload.clone()),
            ])),
            user: Some("0:0".into()),
            entrypoint: Some(vec!["sleep".into(), HELPER_LIFE.into()]),
            host_config: Some(HostConfig {
                mounts: Some(mounts),
                network_mode: Some("none".into()),
                cap_drop: Some(vec!["ALL".into()]),
                cap_add: Some(capabilities.iter().map(|it| (*it).to_owned()).collect()),
                security_opt: Some(vec!["no-new-privileges".into()]),
                privileged: Some(false),
                readonly_rootfs: Some(true),
                tmpfs: Some(HashMap::from([
                    ("/tmp".to_owned(), TMPFS_TMP.to_owned()),
                    (HELPER_IMAGE_VOLUME.to_owned(), TMPFS_TMP.to_owned()),
                ])),
                memory: Some(HELPER_MEMORY),
                memory_swap: Some(HELPER_MEMORY),
                pids_limit: Some(HELPER_PIDS),
                // Behind the applications for the processor.
                cpu_shares: Some(128),
                init: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let options = CreateContainerOptionsBuilder::default().name(name).build();
        let created = self.docker.create_container(Some(options), body).await.map_err(describe)?;
        if let Err(error) =
            self.docker.start_container(&created.id, None::<StartContainerOptions>).await
        {
            let _ = self.remove(&created.id).await;
            return Err(format!("starting container: {error}"));
        }
        Ok(created.id)
    }

    /// The last line of defence of the rule "a volume is mounted by one running container":
    /// every start and resume goes through here. Looks at all containers of the host.
    async fn ensure_unused(&self, volume: &str, except: &str) -> Result<(), String> {
        let filters = HashMap::from([("volume", vec![volume.to_owned()])]);
        let options = ListContainersOptionsBuilder::default().all(true).filters(&filters).build();
        let containers = self.docker.list_containers(Some(options)).await.map_err(describe)?;
        let holder = containers.into_iter().find(|container| {
            container.id.as_deref() != Some(except)
                // A backup reads; it blocks no deploy or restart.
                && container.labels.as_ref().and_then(|l| l.get(LABEL_HELPER)).map(String::as_str)
                    != Some("read")
                && !matches!(
                    container.state,
                    Some(
                        ContainerSummaryStateEnum::EXITED
                            | ContainerSummaryStateEnum::CREATED
                            | ContainerSummaryStateEnum::DEAD
                    )
                )
        });
        match holder {
            Some(holder) => Err(format!(
                "volume {volume} is still in use by container {}",
                holder.id.unwrap_or_default()
            )),
            None => Ok(()),
        }
    }

    /// One exec, read to its end: the exit code, and the end of the output in `output` (also
    /// what arrived before the caller gave up).
    async fn attached(
        &self,
        id: &str,
        cmd: &[&str],
        env: Vec<String>,
        output: &mut String,
        (input, mut stdout): (Option<File>, Option<File>),
    ) -> Result<i64, String> {
        let config = ExecConfig {
            attach_stdin: Some(input.is_some()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            cmd: Some(cmd.iter().map(|part| (*part).to_owned()).collect()),
            env: Some(env),
            ..Default::default()
        };
        let exec = self.docker.create_exec(id, config).await.map_err(describe)?;
        let started =
            self.docker.start_exec(&exec.id, None::<StartExecOptions>).await.map_err(describe)?;
        if let StartExecResults::Attached { output: mut chunks, input: mut stdin } = started {
            let feed = async {
                if let Some(file) = input {
                    let mut file = tokio::io::BufReader::with_capacity(COPY_BUFFER, file);
                    // A command that stopped reading says why in its exit code.
                    let _ = tokio::io::copy_buf(&mut file, &mut stdin).await;
                }
                // The write half is held: dropping it would close the connection's other direction.
                std::future::pending::<()>().await;
            };
            tokio::pin!(feed);
            loop {
                let chunk = tokio::select! {
                    chunk = chunks.next() => chunk,
                    () = &mut feed => None,
                };
                let Some(chunk) = chunk else { break };
                match (chunk.map_err(describe)?, stdout.as_mut()) {
                    (LogOutput::StdOut { message }, Some(file)) => {
                        file.write_all(&message).await.map_err(|e| format!("writing: {e}"))?;
                    }
                    // Postgres text holds no NUL.
                    (text, _) => output.push_str(&text.to_string().replace('\0', "")),
                }
                if output.len() > EXEC_OUTPUT_BYTES {
                    *output = log_tail(output, EXEC_OUTPUT_BYTES).to_owned();
                }
            }
            if let Some(file) = stdout.as_mut() {
                // Tokio reports a failed write at the next call.
                file.flush().await.map_err(|e| format!("writing: {e}"))?;
            }
        }
        // The stream can end before the daemon has recorded the exit.
        loop {
            let state = self.docker.inspect_exec(&exec.id).await.map_err(describe)?;
            if state.running != Some(true) {
                return state.exit_code.ok_or_else(|| "Docker reported no exit code".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The published loopback port and the address on the `engine` network of a container.
    async fn published(&self, id: &str) -> (Option<u16>, Option<String>) {
        match self.docker.inspect_container(id, None::<InspectContainerOptions>).await {
            Ok(info) => published_of(&info),
            Err(_) => (None, None),
        }
    }
}

/// A volume the engine made for this very workload, not one of the same name.
fn check_owner(
    name: &str,
    labels: &HashMap<String, String>,
    workload: &str,
    uid: &str,
) -> Result<(), String> {
    if labels.get(LABEL_WORKLOAD).map(String::as_str) != Some(workload) {
        return Err(format!("volume {name} exists and does not belong to {workload}"));
    }
    if labels.get(LABEL_UID).map(String::as_str) != Some(uid) {
        return Err(format!(
            "volume {name} belongs to an earlier workload named {workload}: it is not \
             mounted, and an operator must decide what happens to it"
        ));
    }
    Ok(())
}

/// The `engine` network must have inter-container communication switched off.
fn check_isolation(options: Option<&HashMap<String, String>>) -> Result<(), String> {
    match options.and_then(|options| options.get(ICC_OPTION)).map(String::as_str) {
        Some("false") => Ok(()),
        _ => Err(format!(
            "the {NETWORK} network lets containers reach each other ({ICC_OPTION} is not false): \
             nothing is started on it until an operator recreates it"
        )),
    }
}

/// The container's IPv4 address on the `engine` network.
fn address_on_network(settings: &Option<ContainerSummaryNetworkSettings>) -> Option<String> {
    let endpoint = settings.as_ref()?.networks.as_ref()?.get(NETWORK)?;
    endpoint.ip_address.clone().filter(|ip| !ip.is_empty())
}

/// Host port and `ip:container-port` of the first published port of an inspected container. The
/// port of an address comes from the container's side of the binding.
fn published_of(info: &ContainerInspectResponse) -> (Option<u16>, Option<String>) {
    let Some(settings) = info.network_settings.as_ref() else { return (None, None) };
    let Some((key, host_port)) = settings.ports.iter().flatten().find_map(|(key, bindings)| {
        let host_port =
            bindings.iter().flatten().find_map(|b| b.host_port.as_ref()?.parse().ok())?;
        Some((key, host_port))
    }) else {
        return (None, None);
    };
    let ip = settings
        .networks
        .as_ref()
        .and_then(|networks| networks.get(NETWORK))
        .and_then(|endpoint| endpoint.ip_address.clone())
        .filter(|ip| !ip.is_empty());
    let container_port = key.split('/').next().and_then(|port| port.parse::<u16>().ok());
    (Some(host_port), ip.zip(container_port).map(|(ip, port)| format!("{ip}:{port}")))
}

impl Runtime for DockerRuntime {
    async fn prepare(&self, spec: &ContainerSpec) -> Result<Vec<String>, String> {
        if let Some(slice) = &spec.cgroup_parent {
            self.check_pool(slice).await?;
        }
        self.ensure_image(&spec.image).await?;
        self.ensure_network().await?;
        for (name, _) in &spec.volumes {
            self.ensure_volume(name, &spec.workload, &spec.uid).await?;
        }
        if spec.volumes.is_empty() {
            return Ok(Vec::new());
        }
        let info = self
            .docker
            .inspect_image(&spec.image, None::<InspectImageOptions>)
            .await
            .map_err(describe)?;
        let declared = info.config.and_then(|config| config.volumes).unwrap_or_default();
        Ok(declared
            .into_iter()
            .filter(|dir| {
                let dir = dir.trim_end_matches('/');
                !spec.volumes.iter().any(|(_, path)| within(dir, path))
            })
            .collect())
    }

    async fn check_pool(&self, slice: &str) -> Result<(), String> {
        let systemd = self
            .systemd_cgroups
            .get_or_try_init(|| async {
                let info = self.docker.info().await.map_err(describe)?;
                Ok::<_, String>(info.cgroup_driver == Some(SystemInfoCgroupDriverEnum::SYSTEMD))
            })
            .await?;
        if !systemd {
            return Err("a resource pool needs Docker's systemd cgroup driver".into());
        }
        pool::check(&self.cgroup_root, slice)
    }

    async fn volumes_of(&self, workload: &str) -> Result<Vec<String>, String> {
        let filters = HashMap::from([("label", vec![format!("{LABEL_WORKLOAD}={workload}")])]);
        let options = ListVolumesOptionsBuilder::default().filters(&filters).build();
        let list = self.docker.list_volumes(Some(options)).await.map_err(describe)?;
        Ok(list.volumes.unwrap_or_default().into_iter().map(|volume| volume.name).collect())
    }

    async fn start(&self, spec: &ContainerSpec) -> Result<Instance, String> {
        self.prepare(spec).await?;
        // A leftover of a crashed earlier attempt of this release would hold the name.
        self.remove(&spec.name).await?;
        for (name, _) in &spec.volumes {
            self.ensure_unused(name, "").await?;
        }
        let mounts: Vec<Mount> = spec
            .volumes
            .iter()
            .map(|(name, path)| Mount {
                typ: Some(MountType::VOLUME),
                source: Some(name.clone()),
                target: Some(path.clone()),
                ..Default::default()
            })
            .collect();

        let memory = Some(spec.memory_bytes.unwrap_or(self.hardening.default_memory_bytes));
        let key = format!("{}/tcp", spec.container_port);
        let binding =
            PortBinding { host_ip: Some(HOST_ADDRESS.into()), host_port: Some(String::new()) };
        let labels = HashMap::from([
            (LABEL_MANAGED.to_owned(), "true".to_owned()),
            (LABEL_WORKLOAD.to_owned(), spec.workload.clone()),
            (LABEL_RELEASE.to_owned(), spec.release.to_string()),
        ]);
        let mut bindings = Vec::new();
        if spec.publish {
            bindings.push(binding);
        }
        if let Some((address, port)) = spec.publish_at {
            let host_ip = Some(address.to_string());
            bindings.push(PortBinding { host_ip, host_port: Some(port.to_string()) });
        }
        let publish =
            (!bindings.is_empty()).then(|| HashMap::from([(key.clone(), Some(bindings))]));
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            env: Some(spec.env.iter().map(|(key, value)| format!("{key}={value}")).collect()),
            labels: Some(labels),
            user: spec.user.clone(),
            cmd: spec.command.clone(),
            entrypoint: spec.entrypoint.clone(),
            exposed_ports: Some(vec![key.clone()]),
            host_config: Some(HostConfig {
                port_bindings: publish,
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    maximum_retry_count: None,
                }),
                memory,
                memory_swap: memory, // equal to memory: no swap
                nano_cpus: spec.nano_cpus,
                shm_size: spec.shm_bytes,
                pids_limit: Some(self.hardening.pids_limit),
                cgroup_parent: spec.cgroup_parent.clone(),
                // Reaps orphaned processes, which would otherwise fill the process limit.
                init: Some(true),
                network_mode: Some(NETWORK.into()),
                mounts: (!mounts.is_empty()).then_some(mounts),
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
        // Joined before the start, so the process finds its database from the first moment.
        for network in &spec.networks {
            if let Err(error) = self.join(&created.id, network, &spec.workload).await {
                let _ = self.remove(&created.id).await;
                return Err(error);
            }
        }
        if let Err(error) =
            self.docker.start_container(&created.id, None::<StartContainerOptions>).await
        {
            let _ = self.remove(&created.id).await;
            return Err(format!("starting container: {error}"));
        }
        let (host_port, address) = self.published(&created.id).await;
        Ok(Instance {
            id: created.id,
            workload: spec.workload.clone(),
            release: spec.release,
            running: true,
            host_port,
            address,
            links: spec.networks.clone(),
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
        let info = self
            .docker
            .inspect_container(&instance.id, None::<InspectContainerOptions>)
            .await
            .map_err(describe)?;
        // The pool the container was made for: Docker would start it without limits if it is gone.
        let pool = info.host_config.and_then(|config| config.cgroup_parent);
        if let Some(slice) = pool.filter(|slice| !slice.is_empty()) {
            self.check_pool(&slice).await?;
        }
        for mount in info.mounts.unwrap_or_default() {
            if let Some(name) = mount.name.filter(|name| name.starts_with(VOLUME_PREFIX)) {
                self.ensure_unused(&name, &instance.id).await?;
            }
        }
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
        let (host_port, address) = published_of(&info);
        Ok(Instance { running: true, host_port, address, ..instance.clone() })
    }

    async fn inbound_connections(&self, id: &str, port: u16) -> Result<usize, String> {
        let info = self
            .docker
            .inspect_container(id, None::<InspectContainerOptions>)
            .await
            .map_err(describe)?;
        let state = info.state.unwrap_or_default();
        let pid = state.pid.unwrap_or(0);
        if state.running != Some(true) || pid <= 0 {
            return Ok(0); // nothing runs, so nobody is connected
        }
        let found = read_port_use(pid, port)?;
        // The host's /proc must be the one the daemon's pid belongs to (not another pid
        // namespace, not a reused pid): a server on the port has to show up in the same table.
        if !found.listening {
            return Err(format!("pid {pid} has no listener on port {port}; not its container"));
        }
        Ok(found.established)
    }

    async fn ping(&self) -> Result<(), String> {
        self.docker.ping().await.map(|_| ()).map_err(|error| error.to_string())
    }

    async fn list(&self) -> Result<Vec<Instance>, String> {
        let filters = HashMap::from([("label", vec![format!("{LABEL_MANAGED}=true")])]);
        let options = ListContainersOptionsBuilder::default().all(true).filters(&filters).build();
        let containers = self.docker.list_containers(Some(options)).await.map_err(describe)?;
        Ok(containers
            .into_iter()
            .filter_map(|container| {
                let labels = container.labels?;
                let published = container
                    .ports
                    .as_ref()
                    .and_then(|ports| ports.iter().find(|port| port.public_port.is_some()));
                Some(Instance {
                    id: container.id?,
                    workload: labels.get(LABEL_WORKLOAD)?.clone(),
                    release: labels.get(LABEL_RELEASE)?.parse().ok()?,
                    running: matches!(container.state, Some(ContainerSummaryStateEnum::RUNNING)),
                    host_port: published.and_then(|port| port.public_port),
                    address: published
                        .zip(address_on_network(&container.network_settings))
                        .map(|(port, ip)| format!("{ip}:{}", port.private_port)),
                    links: container
                        .network_settings
                        .and_then(|settings| settings.networks)
                        .into_iter()
                        .flat_map(|networks| networks.into_keys())
                        .filter(|name| name.starts_with(LINK_PREFIX))
                        .collect(),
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

    async fn exec(
        &self,
        id: &str,
        command: &str,
        tag: &str,
        timeout: Duration,
    ) -> Result<Exec, String> {
        self.pipe(id, command, tag, timeout, None, None).await
    }

    async fn pipe(
        &self,
        id: &str,
        command: &str,
        tag: &str,
        timeout: Duration,
        input: Option<File>,
        stdout: Option<File>,
    ) -> Result<Exec, String> {
        let env = vec![format!("{EXEC_TAG}={tag}")];
        let mut output = String::new();
        let command = ["/bin/sh", "-c", command];
        let ran = self.attached(id, &command, env, &mut output, (input, stdout));
        match tokio::time::timeout(timeout, ran).await {
            Ok(Ok(code)) => Ok(Exec { exit_code: Some(code), output }),
            Ok(Err(error)) => {
                // Our side broke off (a full disk, say); the command must not go on alone.
                self.kill_tagged(id, tag).await;
                Err(error)
            }
            Err(_) => {
                self.kill_tagged(id, tag).await;
                Ok(Exec { exit_code: None, output })
            }
        }
    }

    async fn start_helper(&self, helper: &Helper) -> Result<String, String> {
        self.helper(helper).await
    }

    async fn remove_helper(&self, name: &str) {
        if let Err(error) = self.remove(name).await {
            eprintln!("cannot remove the helper container {name}: {error}");
        }
    }

    async fn kill_tagged(&self, id: &str, tag: &str) {
        let mut output = String::new();
        let command = ["/bin/sh", "-c", KILL_TAGGED, tag];
        let kill = self.attached(id, &command, Vec::new(), &mut output, (None, None));
        if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(10), kill).await {
            eprintln!("cannot stop a command in container {id}: {error}");
        }
    }

    async fn check(&self, id: &str, command: &[&str]) -> bool {
        let mut output = String::new();
        let run = self.attached(id, command, Vec::new(), &mut output, (None, None));
        matches!(tokio::time::timeout(EXEC_TIMEOUT, run).await, Ok(Ok(0)))
    }

    async fn pull_latest(&self, image: &str) -> Result<String, String> {
        if let Some(refusal) = refuse_pull(image) {
            return Err(refusal);
        }
        self.pull(image, None).await?;
        Ok(self.pin_image(image).await?.reference)
    }

    async fn log_tail(&self, id: &str, lines: usize) -> String {
        let options =
            LogsOptionsBuilder::new().stdout(true).stderr(true).tail(&lines.to_string()).build();
        let mut stream = self.docker.logs(id, Some(options));
        let mut text = String::new();
        while let Some(Ok(output)) = stream.next().await {
            text.push_str(&output.to_string());
            // A few lines can be huge. Cut at twice the limit, not at every line.
            if text.len() > 2 * MAX_LOG_BYTES {
                text = log_tail(&text, MAX_LOG_BYTES).to_owned();
            }
        }
        text
    }

    async fn ensure_edge_network(&self) -> Result<(), String> {
        self.ensure_network().await
    }

    async fn compose_containers(&self) -> Result<Vec<ComposeContainer>, String> {
        let filters = HashMap::from([("label", vec![format!("{LABEL_COMPOSE}=true")])]);
        let options = ListContainersOptionsBuilder::default().all(true).filters(&filters).build();
        let containers = self.docker.list_containers(Some(options)).await.map_err(describe)?;
        Ok(containers
            .into_iter()
            .filter_map(|container| {
                let labels = container.labels?;
                let edge_ip = container
                    .network_settings
                    .and_then(|settings| settings.networks)
                    .and_then(|networks| networks.get(NETWORK).cloned())
                    .and_then(|endpoint| endpoint.ip_address)
                    .filter(|ip| !ip.is_empty());
                Some(ComposeContainer {
                    id: container.id?,
                    workload: labels.get(LABEL_WORKLOAD)?.clone(),
                    release: labels.get(LABEL_RELEASE)?.parse().ok()?,
                    service: labels.get("com.docker.compose.service")?.clone(),
                    running: matches!(container.state, Some(ContainerSummaryStateEnum::RUNNING)),
                    edge_ip,
                })
            })
            .collect())
    }

    async fn part(&self, container: &ComposeContainer) -> Result<Part, String> {
        let info = self
            .docker
            .inspect_container(&container.id, None::<InspectContainerOptions>)
            .await
            .map_err(describe)?;
        let state = info.state.unwrap_or_default();
        // Docker's "never".
        let time = |at: Option<String>| at.filter(|at| !at.starts_with("0001-"));
        let status = state.status.map(|status| status.to_string());
        let running = state.running == Some(true);
        Ok(Part {
            service: container.service.clone(),
            image: info.config.and_then(|config| config.image).unwrap_or_default(),
            release: container.release,
            state: status.unwrap_or_default(),
            health: state
                .health
                .and_then(|health| health.status)
                .map(|status| status.to_string())
                .filter(|status| !matches!(status.as_str(), "" | "none")),
            started_at: time(state.started_at),
            finished_at: time(state.finished_at).filter(|_| !running),
            exit_code: state.exit_code.filter(|_| !running),
            restarts: info.restart_count.unwrap_or(0),
        })
    }

    async fn act(&self, id: &str, action: PartAction) -> Result<(), String> {
        let done = match action {
            PartAction::Start => {
                self.docker.start_container(id, None::<StartContainerOptions>).await.map(drop)
            }
            PartAction::Stop => {
                let options = StopContainerOptionsBuilder::new().t(PART_GRACE).build();
                self.docker.stop_container(id, Some(options)).await.map(drop)
            }
            PartAction::Restart => {
                let options = RestartContainerOptionsBuilder::new().t(PART_GRACE).build();
                self.docker.restart_container(id, Some(options)).await.map(drop)
            }
        };
        done.map_err(describe)
    }

    async fn fetch(&self, image: &str, login: Option<&Login>) -> Result<(), String> {
        let here = || self.docker.inspect_image(image, None::<InspectImageOptions>);
        if login.is_some() && here().await.is_ok() {
            return Ok(());
        }
        if let Some(refusal) = refuse_pull(image) {
            return Err(refusal);
        }
        self.pull(image, login).await
    }

    async fn pin_image(&self, image: &str) -> Result<PinnedImage, String> {
        self.ensure_image(image).await?;
        let info = self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .map_err(describe)?;
        let id = info.id.ok_or("the image has no id")?;
        let reference = if image.contains('@') || is_engine_image(image) {
            image.to_owned()
        } else {
            let repository = image.rsplit_once(':').filter(|(_, tag)| !tag.contains('/'));
            let repository = repository.map_or(image, |(name, _)| name);
            let digests = info.repo_digests.unwrap_or_default();
            let pinned =
                digests.iter().find(|digest| digest.starts_with(&format!("{repository}@")));
            pinned.or(digests.first()).cloned().unwrap_or_else(|| image.to_owned())
        };
        Ok(PinnedImage { reference, id })
    }

    async fn ensure_link_network(&self, name: &str, subnet: &str) -> Result<(), String> {
        let request = NetworkCreateRequest {
            name: name.into(),
            driver: Some("bridge".into()),
            internal: Some(true), // no way out: the default route stays on `engine`
            ipam: Some(Ipam {
                config: Some(vec![IpamConfig {
                    subnet: Some(subnet.into()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            labels: Some(HashMap::from([
                (LABEL_MANAGED.to_owned(), "true".to_owned()),
                (LABEL_LINK.to_owned(), "true".to_owned()),
            ])),
            ..Default::default()
        };
        match self.docker.create_network(request).await {
            Ok(_) => Ok(()),
            Err(DockerError::DockerResponseServerError { status_code: 409, .. }) => Ok(()),
            Err(error) => Err(format!("creating the network {name}: {error}")),
        }
    }

    async fn sick(&self) -> Result<Vec<(String, i64)>, String> {
        let filters = HashMap::from([("label", vec![format!("{LABEL_MANAGED}=true")])]);
        let options = ListContainersOptionsBuilder::default().all(true).filters(&filters).build();
        let containers = self.docker.list_containers(Some(options)).await.map_err(describe)?;
        Ok(containers
            .into_iter()
            .filter(|c| {
                matches!(c.state, Some(ContainerSummaryStateEnum::RESTARTING))
                    || c.status.as_deref().is_some_and(|status| status.contains("(unhealthy)"))
            })
            .filter_map(|c| {
                let labels = c.labels?;
                let release = labels.get(LABEL_RELEASE)?.parse().ok()?;
                Some((labels.get(LABEL_WORKLOAD)?.clone(), release))
            })
            .collect())
    }

    async fn link_networks(&self) -> Result<Vec<String>, String> {
        let networks = self.docker.list_networks(None).await.map_err(describe)?;
        Ok(networks
            .into_iter()
            .filter(|n| n.labels.as_ref().is_some_and(|labels| labels.contains_key(LABEL_LINK)))
            .filter_map(|n| n.name)
            .collect())
    }

    async fn cut_off(&self, container: &str) -> Result<(), String> {
        let info = self
            .docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .map_err(describe)?;
        let networks = info.network_settings.and_then(|settings| settings.networks);
        for name in networks.unwrap_or_default().into_keys() {
            let request =
                NetworkDisconnectRequest { container: container.into(), force: Some(true) };
            match self.docker.disconnect_network(&name, request).await {
                Ok(()) => {}
                Err(error) if is_not_found(&error) => {}
                Err(error) => return Err(format!("leaving the network {name}: {error}")),
            }
        }
        Ok(())
    }

    async fn join(&self, container: &str, network: &str, alias: &str) -> Result<(), String> {
        let request = NetworkConnectRequest {
            container: container.into(),
            endpoint_config: Some(EndpointSettings {
                // Not on the engine's own network: containers cannot reach each other there, and
                // an application would get that address for the name of its database.
                aliases: (network != NETWORK).then(|| vec![alias.to_owned()]),
                ..Default::default()
            }),
        };
        match self.docker.connect_network(network, request).await {
            Ok(()) => Ok(()),
            Err(DockerError::DockerResponseServerError { status_code: 403, message })
                if message.contains("already exists") =>
            {
                Ok(())
            }
            Err(error) => Err(format!("joining the network {network}: {error}")),
        }
    }

    async fn remove_link_network(&self, name: &str) -> Result<(), String> {
        let filters = HashMap::from([("network", vec![name.to_owned()])]);
        let options = ListContainersOptionsBuilder::default().all(true).filters(&filters).build();
        let members = self.docker.list_containers(Some(options)).await.map_err(describe)?;
        for container in members.into_iter().filter_map(|container| container.id) {
            let request = NetworkDisconnectRequest { container, force: Some(true) };
            match self.docker.disconnect_network(name, request).await {
                Ok(()) => {}
                Err(error) if is_not_found(&error) => {}
                Err(error) => return Err(format!("leaving the network {name}: {error}")),
            }
        }
        match self.docker.remove_network(name).await {
            Ok(()) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(format!("removing the network {name}: {error}")),
        }
    }

    async fn network_subnets(&self) -> Result<Vec<(String, String)>, String> {
        let networks = self.docker.list_networks(None).await.map_err(describe)?;
        Ok(networks
            .into_iter()
            .flat_map(|network| {
                let name = network.name.unwrap_or_default();
                let configs = network.ipam.and_then(|ipam| ipam.config).unwrap_or_default();
                configs.into_iter().filter_map(move |config| Some((name.clone(), config.subnet?)))
            })
            .collect())
    }

    async fn image_size(&self, image: &str) -> Result<u64, String> {
        let info = self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .map_err(describe)?;
        Ok(info.size.and_then(|size| u64::try_from(size).ok()).unwrap_or(0))
    }

    async fn image_id(&self, image: &str) -> Result<String, String> {
        let info = self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .map_err(describe)?;
        info.id.ok_or_else(|| format!("Docker reported no id for image {image}"))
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

    async fn prune_images(&self, keep: &HashSet<String>) -> Result<Vec<String>, String> {
        let filters = HashMap::from([("reference", vec!["engine/*".to_owned()])]);
        let options = ListImagesOptionsBuilder::default().filters(&filters).build();
        let images = self.docker.list_images(Some(options)).await.map_err(describe)?;
        let mut removed = Vec::new();
        for tag in images.into_iter().flat_map(|image| image.repo_tags) {
            // Not forced: an image a container still uses stays.
            if !keep.contains(&tag)
                && self.docker.remove_image(&tag, None::<RemoveImageOptions>, None).await.is_ok()
            {
                removed.push(tag);
            }
        }
        // No `docker image prune`: it removes every dangling image of the host, the engine's or
        // not, and the engine may share its Docker with other software. Removing a tag already
        // deletes the layers nothing else uses.
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::{PortUse, port_use, refuse_pull};

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when \
retrnsmt   uid  timeout inode\n";
    const TAIL: &str = "00000000:00000000 00:00000000 00000000     0        0 4242 1 \
0000000000000000 100 0 0 10 0";

    fn row(n: u32, local: &str, remote: &str, state: &str) -> String {
        format!("{n:>4}: {local} {remote} {state} {TAIL}\n")
    }

    #[test]
    fn only_established_sockets_on_the_local_port_count_as_inbound() {
        let table = [
            HEADER.to_owned(),
            row(0, "00000000:0050", "00000000:0000", "0A"), // listening on 80
            row(1, "0242AC11:0050", "0242AC01:E5C2", "01"), // inbound, port 80
            row(2, "0242AC11:0050", "0242AC01:E5C4", "01"), // inbound, port 80
            row(3, "0242AC11:0050", "0242AC01:E5C6", "06"), // TIME_WAIT
            row(4, "0242AC11:0050", "0242AC01:E5C8", "08"), // CLOSE_WAIT
            row(5, "0242AC11:D2F0", "0242AC01:0050", "01"), // outbound, REMOTE port 80
            row(6, "0242AC11:1F90", "0242AC01:E5CA", "01"), // inbound to another port (8080)
            row(7, "0242AC11:0051", "0242AC01:E5CC", "01"), // port 81, not 80
        ]
        .concat();
        assert_eq!(port_use(&table, 80), PortUse { established: 2, listening: true });
        assert_eq!(port_use(&table, 8080), PortUse { established: 1, listening: false });
        assert_eq!(port_use(&table, 22), PortUse::default());
    }

    #[test]
    fn ipv6_rows_use_the_same_rules() {
        let any = "00000000000000000000000000000000";
        let mapped = "0000000000000000FFFF00000242AC11";
        let table = [
            HEADER.to_owned(),
            row(0, &format!("{any}:1F90"), &format!("{any}:0000"), "0A"),
            row(1, &format!("{mapped}:1F90"), &format!("{mapped}:E5C2"), "01"),
            row(2, &format!("{mapped}:E5C4"), &format!("{mapped}:1F90"), "01"), // outbound
        ]
        .concat();
        assert_eq!(port_use(&table, 8080), PortUse { established: 1, listening: true });
    }

    #[test]
    fn a_header_alone_an_empty_file_and_garbage_count_nothing() {
        assert_eq!(port_use(HEADER, 80), PortUse::default());
        assert_eq!(port_use("", 80), PortUse::default());
        assert_eq!(port_use("not a table\n0: x\n1: a:b c d\n:\n", 80), PortUse::default());
        // A port that is not hexadecimal never matches (and never panics).
        assert_eq!(port_use(&row(0, "0100007F:zz", "0100007F:0000", "01"), 80), PortUse::default());
    }

    #[test]
    fn the_established_state_is_matched_exactly() {
        // `10` is LISTEN's neighbour in hex (TCP_LISTEN is 0A, TCP_CLOSING 0B); only `01` counts.
        let table = [
            row(0, "0100007F:0050", "0100007F:E5C2", "10"),
            row(1, "0100007F:0050", "0100007F:E5C4", "1"),
        ]
        .concat();
        assert_eq!(port_use(&table, 80), PortUse::default());
    }

    #[test]
    fn a_network_that_lets_containers_talk_is_refused() {
        let options = |value: &str| {
            std::collections::HashMap::from([(super::ICC_OPTION.to_owned(), value.to_owned())])
        };
        assert!(super::check_isolation(Some(&options("false"))).is_ok());
        assert!(super::check_isolation(Some(&options("true"))).is_err());
        assert!(super::check_isolation(Some(&Default::default())).is_err());
        assert!(super::check_isolation(None).is_err());
    }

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
