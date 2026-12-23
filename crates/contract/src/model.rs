// SPDX-License-Identifier: FSL-1.1-ALv2
//! Typed views of the desired tables and of the JSON documents stored in them.

use crate::edge::{Maintenance, Redirect, ResponseHeader};
use serde::{Deserialize, Serialize};

/// Where a workload's code comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    /// Built on the node with the Dockerfile in the repository, or with Railpack without one.
    Git {
        url: String,
        #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
        git_ref: Option<String>,
        /// Subdirectory of the repository that is the build context (Coolify's base directory;
        /// `/` or unset is the repository root). Checked by `builder::clean_relative_path`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_directory: Option<String>,
        /// Dockerfile, relative to the base directory (a leading `/` is that directory, as in
        /// Coolify's Dockerfile location). Setting it selects the Dockerfile strategy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dockerfile: Option<String>,
    },
    /// A ready-made image; every deploy pulls it as it is.
    Image { image: String },
}

/// How a new container is judged ready before traffic moves to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Health {
    /// HTTP path probed on the container's port; any answer below 500 counts as healthy.
    pub path: String,
    /// Give up (and keep the old release) after this many seconds.
    pub timeout_seconds: u64,
    pub interval_ms: u64,
    /// Consecutive failed probes (after the start period) that fail the deploy before
    /// `timeout_seconds` is up. 0 (default): only the timeout ends the wait.
    pub retries: u32,
    /// Grace period after the container started: it is added to `timeout_seconds`, and probes that
    /// fail during it do not count towards `retries`. A probe that succeeds in it is healthy.
    pub start_period_secs: u64,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            path: "/".into(),
            timeout_seconds: 60,
            interval_ms: 1000,
            retries: 0,
            start_period_secs: 0,
        }
    }
}

pub const MAX_HEALTH_RETRIES: u32 = 100;
pub const MAX_START_PERIOD_SECS: u64 = 600;

/// Memory and CPU the build of one workload may use (its BuildKit runs on a builder with these
/// limits). Unset: the engine's `ENGINE_BUILD_MEMORY_MB` / `ENGINE_BUILD_CPUS`, or no limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildLimits {
    pub memory_mb: Option<u64>,
    pub cpus: Option<f64>,
}

pub const MIN_BUILD_MEMORY_MB: u64 = 256;
pub const MIN_BUILD_CPUS: f64 = 0.1;

/// Basic authentication in front of a workload's hosts. Only the bcrypt hash is stored.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasicAuth {
    pub username: String,
    pub password_hash: String,
}

impl std::fmt::Debug for BasicAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuth").field("username", &self.username).finish_non_exhaustive()
    }
}

/// Highest bcrypt cost accepted: every request with credentials costs one hash computation, so a
/// huge cost would let a client burn the edge's CPU.
pub const MAX_BCRYPT_COST: u32 = 14;

/// `$2a$`, `$2b$` or `$2y$`, a two-digit cost of 4 to [`MAX_BCRYPT_COST`], 22 salt and 31 hash
/// characters of bcrypt's base64 alphabet (60 in all).
pub fn valid_bcrypt_hash(hash: &str) -> bool {
    let bytes = hash.as_bytes();
    if bytes.len() != 60 || bytes[0] != b'$' || bytes[1] != b'2' || bytes[3] != b'$' {
        return false;
    }
    let cost = std::str::from_utf8(&bytes[4..6]).ok().and_then(|text| text.parse::<u32>().ok());
    matches!(bytes[2], b'a' | b'b' | b'y')
        && bytes[6] == b'$'
        && bytes[4..6].iter().all(u8::is_ascii_digit)
        && cost.is_some_and(|cost| (4..=MAX_BCRYPT_COST).contains(&cost))
        && bytes[7..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'/')
}

impl BasicAuth {
    pub fn validate(&self) -> Result<(), String> {
        let user = &self.username;
        if user.is_empty()
            || user.len() > 64
            || !user.chars().all(|c| c.is_ascii_graphic() && c != ':' && c != '"' && c != '\\')
        {
            return Err("edge.basic_auth.username must be 1 to 64 printable characters \
                        without spaces, colon, quote or backslash"
                .into());
        }
        if !valid_bcrypt_hash(&self.password_hash) {
            return Err(format!(
                "edge.basic_auth.password_hash must be a bcrypt hash ($2a$, $2b$ or $2y$, \
                 cost 4 to {MAX_BCRYPT_COST}), never a plain password"
            ));
        }
        Ok(())
    }
}

/// Options of the edge (Caddy) for the hosts of one workload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Edge {
    /// Answer with `X-Robots-Tag: noindex, nofollow`.
    pub noindex: bool,
    /// Send the same header only on these hosts (each one of the workload's hosts), so a default
    /// hostname can be hidden while a customer's own domain stays indexable.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub noindex_hosts: Vec<String>,
    pub basic_auth: Option<BasicAuth>,
    /// See [`crate::edge`] for these three.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<Maintenance>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<Redirect>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<ResponseHeader>,
}

/// At most this many `edge.noindex_hosts` (a workload has at most 20 hosts; room to spare).
pub const MAX_NOINDEX_HOSTS: usize = 50;

impl Edge {
    pub fn validate(&self) -> Result<(), String> {
        if self.noindex_hosts.len() > MAX_NOINDEX_HOSTS {
            return Err(format!("edge.noindex_hosts has at most {MAX_NOINDEX_HOSTS} entries"));
        }
        if let Some(bad) = self.noindex_hosts.iter().find(|host| !valid_host(host)) {
            return Err(format!("edge.noindex_hosts: {bad:?} is not a valid host name"));
        }
        self.maintenance.as_ref().map_or(Ok(()), Maintenance::validate)?;
        crate::edge::validate_redirects(&self.redirects)?;
        crate::edge::validate_headers(&self.headers)?;
        self.basic_auth.as_ref().map_or(Ok(()), BasicAuth::validate)
    }

    /// Whether `host` answers with `X-Robots-Tag: noindex`.
    pub fn hides(&self, host: &str) -> bool {
        self.noindex || self.noindex_hosts.iter().any(|hidden| hidden == host)
    }
}

/// How a workload learns the visitor's IP address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientIpMode {
    /// The edge connects to the container itself: the peer address is the host, the visitor's
    /// address is in `X-Forwarded-For` (the only value, the edge overwrites what the client sent).
    #[default]
    Header,
    /// The edge hands the request to a local transparent hop that connects to the container
    /// from the visitor's address, so `getpeername` shows it (docs/management-api.md).
    Transparent,
}

/// `nixpacks` is accepted from clients that still send it and stored as `railpack`: Nixpacks
/// builds are converted to Railpack (what a client reads back is what really builds).
fn strategy_from_input<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let strategy = Option::<String>::deserialize(deserializer)?;
    Ok(strategy.map(|name| if name == "nixpacks" { "railpack".to_owned() } else { name }))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub memory_mb: Option<u64>,
    pub cpus: Option<f64>,
}

/// Where a Docker Compose workload is routed: `service`'s `port` answers for `hosts`. Only a
/// routed service joins the edge network; every other service stays on the project's own network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeRoute {
    pub service: String,
    pub port: u16,
    pub hosts: Vec<String>,
}

/// `spec.compose` of a workload with the `compose` strategy: the repository's Compose file (or a
/// text the operator stored) and the routes to its services. The workload's own `hosts` and `port`
/// stay unused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeSpec {
    /// Path of the Compose file inside the repository, as `source.git.dockerfile` is written.
    #[serde(default = "default_compose_file")]
    pub file: String,
    /// The Compose file itself, for a service without a repository (admin scope): prebuilt images
    /// only, no source, `file` unused. Readable through the API: secrets belong in variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub routes: Vec<ComposeRoute>,
}

pub const DEFAULT_COMPOSE_FILE: &str = "docker-compose.yml";
pub const MAX_COMPOSE_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_COMPOSE_ROUTES: usize = 20;
pub const MAX_COMPOSE_HOSTS: usize = 20;
pub const COMPOSE_STRATEGY: &str = "compose";

fn default_compose_file() -> String {
    DEFAULT_COMPOSE_FILE.into()
}

/// A Compose service name: what Compose itself accepts for a key that becomes a DNS name.
pub fn valid_service_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 63
        && chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

impl Spec {
    /// The Compose text the engine stores, when the workload runs one.
    pub fn compose_text(&self) -> Option<&str> {
        self.compose.as_ref()?.text.as_deref()
    }
}

impl ComposeSpec {
    /// Shape only; the file path is judged by the API (it needs the builder's path rules) and the
    /// service names against the resolved file at build time.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(text) = &self.text {
            if text.trim().is_empty() || text.len() > MAX_COMPOSE_TEXT_BYTES || text.contains('\0')
            {
                return Err(format!("compose.text must be 1 to {MAX_COMPOSE_TEXT_BYTES} bytes"));
            }
            if self.file != DEFAULT_COMPOSE_FILE {
                return Err("compose.file cannot be combined with compose.text".into());
            }
        }
        if self.routes.len() > MAX_COMPOSE_ROUTES {
            return Err(format!("compose.routes: at most {MAX_COMPOSE_ROUTES} routes"));
        }
        let mut seen: Vec<&str> = Vec::new();
        for route in &self.routes {
            if !valid_service_name(&route.service) {
                return Err(format!("compose.routes: {:?} is not a service name", route.service));
            }
            if route.port == 0 {
                return Err("compose.routes: port must be between 1 and 65535".into());
            }
            if route.hosts.is_empty() {
                return Err(format!("compose.routes: {} has no hosts", route.service));
            }
            for host in &route.hosts {
                if !valid_host(host) || host.to_ascii_lowercase() != *host {
                    return Err(format!("compose.routes: {host:?} is not a valid host name"));
                }
                if seen.contains(&host.as_str()) {
                    return Err(format!("compose.routes: host {host} is routed twice"));
                }
                seen.push(host);
            }
        }
        if seen.len() > MAX_COMPOSE_HOSTS {
            return Err(format!("compose.routes: at most {MAX_COMPOSE_HOSTS} hosts in all"));
        }
        Ok(())
    }

    /// Every host of every route.
    pub fn hosts(&self) -> Vec<String> {
        self.routes.iter().flat_map(|route| route.hosts.iter().cloned()).collect()
    }
}

/// A persistent directory of a single-container workload: a Docker named volume (see
/// [`volume_name`]) mounted at `path`. The same `name` is the same data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Volume {
    pub name: String,
    pub path: String,
}

pub const MAX_VOLUMES: usize = 8;
/// Every volume the engine creates for a workload starts with this. Compose projects (`dv-*`)
/// never produce such a name, and `_` occurs in neither a workload id nor a volume name, so two
/// different pairs cannot give the same Docker name.
pub const VOLUME_PREFIX: &str = "engine_";

/// The Docker name of a workload's volume.
pub fn volume_name(workload: &str, name: &str) -> String {
    format!("{VOLUME_PREFIX}{workload}_{name}")
}

/// Container directories a volume must not cover (nor anything below them).
const RESERVED_MOUNTS: [&str; 6] = ["/proc", "/sys", "/dev", "/etc", "/run", "/var/run"];

/// Absolute and normalized: no empty, `.` or `..` segment and no trailing slash.
pub(crate) fn valid_mount_path(path: &str) -> bool {
    path.len() <= 255
        && path
            .strip_prefix('/')
            .is_some_and(|rest| rest.split('/').all(|part| !matches!(part, "" | "." | "..")))
        && !path.chars().any(|c| c.is_control() || c == ':')
        && !RESERVED_MOUNTS.iter().any(|reserved| within(path, reserved))
}

/// `path` is `parent` or lies below it.
pub fn within(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn validate_volumes(volumes: &[Volume]) -> Result<(), String> {
    if volumes.len() > MAX_VOLUMES {
        return Err(format!("volumes: at most {MAX_VOLUMES}"));
    }
    for (index, Volume { name, path }) in volumes.iter().enumerate() {
        if name.len() > 32 || !valid_workload_id(name) {
            return Err(format!(
                "volumes: name {name:?} must be 1-32 lowercase letters, digits and hyphens, \
                 not starting or ending with a hyphen"
            ));
        }
        if !valid_mount_path(path) {
            return Err(format!(
                "volumes: path {path:?} must be an absolute, normalized directory without ':', other than / \
                 and outside /proc, /sys, /dev, /etc, /run and /var/run"
            ));
        }
        for other in &volumes[..index] {
            if other.name == *name {
                return Err(format!("volumes: name {name} is used twice"));
            }
            if within(path, &other.path) || within(&other.path, path) {
                return Err(format!(
                    "volumes: {path} and {} are the same or nested inside each other",
                    other.path
                ));
            }
        }
    }
    Ok(())
}

/// A command of a deploy, run before traffic moves to the new release (database migrations). A
/// non-zero exit or a timeout fails the release. `post_deploy` runs in each new container after
/// it is healthy; `pre_deploy` before it starts, in a one-off container of the new image with the
/// app's variables and database links but none of its volumes (the old container still has them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployStep {
    /// Given to the container's `/bin/sh -c` as one argument.
    pub command: String,
    #[serde(default = "default_command_timeout")]
    pub timeout_seconds: u64,
}

pub const MAX_COMMAND_BYTES: usize = 2048;
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 3600;

pub fn default_command_timeout() -> u64 {
    300
}

/// The rules a command of a post-deploy step and of a scheduled task share. The message never
/// repeats the command: it may hold a secret.
pub fn check_command(command: &str, timeout_seconds: u64) -> Result<(), String> {
    if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES || command.contains('\0') {
        return Err(format!("command must be 1 to {MAX_COMMAND_BYTES} bytes"));
    }
    if !(1..=MAX_COMMAND_TIMEOUT_SECS).contains(&timeout_seconds) {
        return Err(format!("timeout_seconds must be between 1 and {MAX_COMMAND_TIMEOUT_SECS}"));
    }
    Ok(())
}

/// `spec.www_redirect`: which of `example.com` and `www.example.com` the workload is served on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WwwRedirect {
    /// The bare name redirects to `www.`.
    Www,
    /// `www.` redirects to the bare name.
    NonWww,
}

impl WwwRedirect {
    /// The host `host` redirects to; `None` when it is served. Only between two names that are
    /// both in `hosts`, so a redirect never points at a name that is not the workload's own.
    pub fn target(self, host: &str, hosts: &[String]) -> Option<String> {
        let other = match self {
            Self::Www if !host.starts_with("www.") && !host.starts_with("*.") => {
                format!("www.{host}")
            }
            Self::Www => return None,
            Self::NonWww => host.strip_prefix("www.")?.to_owned(),
        };
        hosts.contains(&other).then_some(other)
    }
}

pub const MAX_TAGS: usize = 10;
pub const MAX_TAG_CHARS: usize = 32;
const MAX_TARGET_BYTES: usize = 128;

/// A Dockerfile stage name: a letter first, so it can never read as an option.
fn valid_target(name: &str) -> bool {
    name.len() <= MAX_TARGET_BYTES
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn valid_tag(tag: &str) -> bool {
    (1..=MAX_TAG_CHARS).contains(&tag.chars().count())
        && tag.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c))
}

/// The engine of a managed database (`spec.database`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseEngine {
    Postgres,
    Redis,
    /// The fork of Redis: same protocol, variables and URL, its own image.
    Valkey,
    Mysql,
    Mariadb,
    /// One standalone server, not a replica set.
    Mongodb,
}

impl DatabaseEngine {
    pub const ALL: [Self; 6] =
        [Self::Postgres, Self::Redis, Self::Valkey, Self::Mysql, Self::Mariadb, Self::Mongodb];

    /// The image version tags the engine runs.
    pub fn versions(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &["16", "18"],
            Self::Redis => &["7", "7.2", "8"],
            Self::Valkey => &["9"],
            Self::Mysql => &["8.4", "9.7"],
            Self::Mariadb => &["11.8", "12.3"],
            Self::Mongodb => &["8.0"],
        }
    }
}

/// A managed database: the engine picks the image, port, user, volume, command and health check
/// (docs/databases.md). Never changes after creation: the data belongs to one major version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    pub engine: DatabaseEngine,
    /// The image's version tag; [`Database::check_version`] has the list.
    pub version: String,
}

/// At least this long for a database to become healthy (a first start runs `initdb`, a restart
/// after a crash replays the journal).
const DATABASE_START_TIMEOUT_SECS: u64 = 300;
/// At least this long for a database to close its files when it is stopped.
const DATABASE_STOP_SECS: u64 = 60;

impl Database {
    fn check_version(&self) -> Result<(), String> {
        let supported = self.engine.versions();
        if supported.contains(&self.version.as_str()) {
            return Ok(());
        }
        Err(format!("database.version must be {} for this engine", supported.join(" or ")))
    }

    /// The official image (alpine where there is one): the version's tag, pinned to a digest at
    /// deploy time.
    pub fn image(&self) -> String {
        match self.engine {
            DatabaseEngine::Postgres => format!("postgres:{}-alpine", self.version),
            DatabaseEngine::Redis => format!("redis:{}-alpine", self.version),
            DatabaseEngine::Valkey => format!("valkey/valkey:{}-alpine", self.version),
            DatabaseEngine::Mysql => format!("mysql:{}", self.version),
            DatabaseEngine::Mariadb => format!("mariadb:{}", self.version),
            DatabaseEngine::Mongodb => format!("mongo:{}", self.version),
        }
    }

    pub fn port(&self) -> u16 {
        match self.engine {
            DatabaseEngine::Postgres => 5432,
            DatabaseEngine::Redis | DatabaseEngine::Valkey => 6379,
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => 3306,
            DatabaseEngine::Mongodb => 27017,
        }
    }

    /// The image's own unprivileged user.
    fn user(&self) -> &'static str {
        match self.engine {
            DatabaseEngine::Postgres => "70:70",
            DatabaseEngine::Redis | DatabaseEngine::Valkey => "999:1000",
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb | DatabaseEngine::Mongodb => "999:999",
        }
    }

    /// The least memory the server and its own dump and restore tools work in, measured
    /// (docs/databases.md); also what a database without a limit gets. `None`: not looked at.
    fn least_memory_mb(&self) -> Option<u64> {
        match self.engine {
            DatabaseEngine::Postgres | DatabaseEngine::Redis | DatabaseEngine::Valkey => None,
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => Some(512),
            DatabaseEngine::Mongodb => Some(1024),
        }
    }

    /// Where the image keeps its data. Postgres moved it in 18 (`PGDATA` of the images).
    fn data_path(&self) -> &'static str {
        match (self.engine, self.version.as_str()) {
            (DatabaseEngine::Postgres, "16") => "/var/lib/postgresql/data",
            (DatabaseEngine::Postgres, _) => "/var/lib/postgresql",
            (DatabaseEngine::Redis | DatabaseEngine::Valkey, _) => "/data",
            (DatabaseEngine::Mysql | DatabaseEngine::Mariadb, _) => "/var/lib/mysql",
            (DatabaseEngine::Mongodb, _) => "/data/db",
        }
    }

    fn volumes(&self) -> Vec<Volume> {
        let mut volumes = vec![Volume { name: "data".into(), path: self.data_path().into() }];
        if self.engine == DatabaseEngine::Mongodb {
            // Stays empty. The image declares it, so every new container would otherwise leave an
            // anonymous volume behind.
            volumes.push(Volume { name: "configdb".into(), path: "/data/configdb".into() });
        }
        volumes
    }

    /// The variable of the workload that holds the password.
    pub fn password_key(&self) -> &'static str {
        match self.engine {
            DatabaseEngine::Postgres => "POSTGRES_PASSWORD",
            DatabaseEngine::Redis | DatabaseEngine::Valkey => "REDIS_PASSWORD",
            DatabaseEngine::Mysql => "MYSQL_ROOT_PASSWORD",
            DatabaseEngine::Mariadb => "MARIADB_ROOT_PASSWORD",
            DatabaseEngine::Mongodb => "MONGO_INITDB_ROOT_PASSWORD",
        }
    }

    /// The other variables the image's first initialization reads.
    pub fn settings(&self) -> &'static [(&'static str, &'static str)] {
        match self.engine {
            DatabaseEngine::Postgres => {
                &[("POSTGRES_DB", "postgres"), ("POSTGRES_USER", "postgres")]
            }
            DatabaseEngine::Redis | DatabaseEngine::Valkey => &[],
            DatabaseEngine::Mysql => &[("MYSQL_DATABASE", "app")],
            DatabaseEngine::Mariadb => &[("MARIADB_DATABASE", "app")],
            DatabaseEngine::Mongodb => &[("MONGO_INITDB_ROOT_USERNAME", "root")],
        }
    }

    /// The container command.
    ///
    /// Redis reads its configuration from stdin, so the password is in no process argument;
    /// through the image's entrypoint, which loads the modules. `maxmemory` leaves room for forks
    /// below the container's limit.
    ///
    /// Postgres: the image skips initialization as soon as `PG_VERSION` exists, so a volume whose
    /// first `initdb` was killed would start and look healthy. A marker next to the data directory
    /// is on disk from before that run until it has succeeded; finding it means the server never
    /// listened, so the data directory is thrown away. The second `sync` keeps it from coming back
    /// after a power cut. The engine names the data directory itself and writes nothing in an
    /// image that cannot initialize: a marker next to a live database would delete it. The MySQL,
    /// MariaDB and MongoDB images have the same gap and get the same marker ([`first_init`]).
    pub fn command(&self, memory_bytes: i64) -> Vec<String> {
        let data = self.data_path();
        let server = match self.engine {
            DatabaseEngine::Valkey => "valkey-server",
            _ => "redis-server",
        };
        let script = match self.engine {
            DatabaseEngine::Postgres => {
                // 16 keeps its files in the mount itself by default, which leaves the marker no
                // place on the volume.
                let pgdata = match self.version.as_str() {
                    "16" => format!("{data}/pgdata"),
                    version => format!("{data}/{version}/docker"),
                };
                format!(
                    "set -e\ncommand -v docker-ensure-initdb.sh >/dev/null\n\
                     export PGDATA={pgdata}\nmark=$PGDATA.initialising\n\
                     if [ -e \"$mark\" ]; then rm -rf -- \"$PGDATA\"; fi\n\
                     if [ ! -s \"$PGDATA/PG_VERSION\" ]; then\n\
                     mkdir -p \"${{PGDATA%/*}}\"; : > \"$mark\"; sync\n\
                     docker-ensure-initdb.sh postgres\n\
                     rm \"$mark\"; sync\n\
                     fi\n\
                     exec docker-entrypoint.sh postgres\n"
                )
            }
            DatabaseEngine::Redis | DatabaseEngine::Valkey => format!(
                "exec docker-entrypoint.sh {server} - <<EOF\n\
                 requirepass $REDIS_PASSWORD\n\
                 appendonly yes\n\
                 dir {data}\n\
                 maxmemory {}\n\
                 EOF\n",
                memory_bytes / 10 * 7
            ),
            DatabaseEngine::Mysql => first_init(
                &format!("{data}/data"),
                "mysql",
                &format!(
                    // No replicas, so no binary log, which would fill the volume for 30 days.
                    // The performance schema alone takes much of a small limit.
                    "mysqld --datadir={data}/data --innodb-buffer-pool-size={} \
                     --innodb-buffer-pool-chunk-size={POOL_CHUNK_BYTES} \
                     --performance-schema=OFF --disable-log-bin --mysqlx=OFF",
                    buffer_pool(memory_bytes)
                ),
            ),
            DatabaseEngine::Mariadb => first_init(
                &format!("{data}/data"),
                "mysql",
                &format!(
                    "mariadbd --datadir={data}/data --innodb-buffer-pool-size={}",
                    buffer_pool(memory_bytes)
                ),
            ),
            // The server sizes its cache from the container's limit by itself. Its shell sends
            // usage data to the maker unless told not to. Kernels 6.19 to 7.0.13 crash its
            // allocator, so it refuses to start there; with this glibc setting it runs with a
            // slower one (SERVER-121912).
            DatabaseEngine::Mongodb => format!(
                "export HOME=/tmp; mkdir -p /tmp/.mongodb/mongosh\n\
                 echo '{{\"enableTelemetry\":false}}' > /tmp/.mongodb/mongosh/config\n\
                 case $(uname -r) in 6.19.*|7.0.*) \
                 export GLIBC_TUNABLES=glibc.pthread.rseq=1;; esac\n{}",
                first_init(
                    &format!("{data}/data"),
                    "WiredTiger",
                    &format!("mongod --dbpath {data}/data")
                )
            ),
        };
        let shell = match self.engine {
            DatabaseEngine::Postgres | DatabaseEngine::Redis | DatabaseEngine::Valkey => "sh",
            _ => "bash",
        };
        vec![shell.into(), "-c".into(), script]
    }

    /// The user and the database name [`Database::url`] connects with.
    pub fn account(&self) -> (&'static str, &'static str) {
        match self.engine {
            DatabaseEngine::Postgres => ("postgres", "postgres"),
            DatabaseEngine::Redis | DatabaseEngine::Valkey => ("default", "0"),
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb | DatabaseEngine::Mongodb => {
                ("root", "app")
            }
        }
    }

    /// The connection URL of the database workload `host`. Passwords hold only characters that
    /// need no escaping in a URL.
    pub fn url(&self, host: &str, password: &str) -> String {
        let port = self.port();
        match self.engine {
            DatabaseEngine::Postgres => {
                format!("postgresql://postgres:{password}@{host}:{port}/postgres")
            }
            DatabaseEngine::Redis | DatabaseEngine::Valkey => {
                format!("redis://default:{password}@{host}:{port}/0")
            }
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
                format!("mysql://root:{password}@{host}:{port}/app")
            }
            DatabaseEngine::Mongodb => {
                format!("mongodb://root:{password}@{host}:{port}/app?authSource=admin")
            }
        }
    }

    /// Run inside the container; exit code 0 is healthy. Postgres, MySQL and MariaDB over TCP: the
    /// server the image starts for its first initialization listens on the socket only. MongoDB's
    /// listens on 127.0.0.1, so it is asked on the container's address, and with plain HTTP, which
    /// the server answers itself: starting its shell for every check costs too much memory.
    pub fn probe(&self) -> &'static [&'static str] {
        match self.engine {
            DatabaseEngine::Postgres => &["pg_isready", "-q", "-h", "127.0.0.1"],
            DatabaseEngine::Redis => &[
                "sh",
                "-c",
                "REDISCLI_AUTH=\"$REDIS_PASSWORD\" redis-cli -h 127.0.0.1 ping | grep -qx PONG",
            ],
            DatabaseEngine::Valkey => &[
                "sh",
                "-c",
                "REDISCLI_AUTH=\"$REDIS_PASSWORD\" valkey-cli -h 127.0.0.1 ping | grep -qx PONG",
            ],
            DatabaseEngine::Mysql => &[
                "sh",
                "-c",
                "MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysqladmin -h 127.0.0.1 -uroot ping",
            ],
            DatabaseEngine::Mariadb => &[
                "sh",
                "-c",
                "MYSQL_PWD=\"$MARIADB_ROOT_PASSWORD\" mariadb-admin -h 127.0.0.1 -uroot ping",
            ],
            DatabaseEngine::Mongodb => &[
                "bash",
                "-c",
                "exec 3<>\"/dev/tcp/$(hostname -i | cut -d' ' -f1)/27017\" \
                 && printf 'GET / HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q MongoDB <&3",
            ],
        }
    }
}

/// MySQL rounds its buffer pool up to a multiple of this; its default of 128 MiB is too coarse for
/// a small limit. At most 1000 chunks fit a pool, which this is enough for up to [`MAX_MEMORY_MB`].
const POOL_CHUNK_BYTES: i64 = 32 << 20;

/// 40% of the limit: the servers need 150 to 280 MiB besides the pool, and a dump runs in the same
/// container.
fn buffer_pool(memory_bytes: i64) -> i64 {
    let share = memory_bytes.min((MAX_MEMORY_MB as i64) << 20) / 10 * 4;
    (share / POOL_CHUNK_BYTES).max(1) * POOL_CHUNK_BYTES
}

/// Bash that runs `server` through the image's entrypoint, with the first initialization of the
/// directory `data` marked as [`Database::command`] says. `made` is what the entrypoint takes as
/// the sign of an initialized directory. The entrypoint initializes and then ends in `exec`; with
/// that one word made a no-op, it comes back and the marker can go before the server listens.
fn first_init(data: &str, made: &str, server: &str) -> String {
    format!(
        "set -e\ncommand -v docker-entrypoint.sh >/dev/null\n\
         set -- {server}\nmark={data}.initialising\n\
         if [ -e \"$mark\" ]; then rm -rf -- \"{data}\"; fi\n\
         if [ ! -e \"{data}/{made}\" ]; then\n\
         : > \"$mark\"; mkdir -p \"{data}\"; sync\n\
         (\nexec() {{ :; }}\n. docker-entrypoint.sh \"$@\"\n\
         if declare -F _main >/dev/null; then _main \"$@\"; fi\n)\n\
         rm \"$mark\"; sync\n\
         fi\n\
         exec docker-entrypoint.sh \"$@\"\n"
    )
}

/// The `spec` column: everything about running a workload that is not a column of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub health: Health,
    pub limits: Limits,
    /// How long the old container keeps running after traffic has moved, so requests in flight
    /// can finish.
    pub drain_seconds: u64,
    /// `dockerfile`, `railpack` (`nixpacks` is read as `railpack`) or `compose`; unset picks by
    /// looking for a Dockerfile.
    #[serde(deserialize_with = "strategy_from_input")]
    pub strategy: Option<String>,
    /// Static site: the directory of the repository (relative to the base directory, `/` is all
    /// of it) that a web server in the container serves, after the build if there is a
    /// `package.json`. Built with Railpack. Checked by `builder::clean_relative_path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_directory: Option<String>,
    /// Single page application: unknown paths answer `index.html` instead of 404.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub spa: bool,
    /// Replaces Railpack's install step (`RAILPACK_INSTALL_CMD`). Railpack builds only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,
    /// Replaces Railpack's build step (`RAILPACK_BUILD_CMD`). Railpack builds only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_command: Option<String>,
    /// Run as `/bin/sh -c` in the container instead of the image's entrypoint and command. Not
    /// for databases, Compose or static sites.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_command: Option<String>,
    /// Run with a read-only root file system and a small in-memory `/tmp`. Off by default because
    /// many applications write next to their code.
    pub read_only: bool,
    /// User (and group) the container runs as, `uid` or `uid:gid`. Unset keeps the image's user.
    pub user: Option<String>,
    /// Memory and CPU of this workload's builds.
    pub build: BuildLimits,
    /// Per-workload edge options: `X-Robots-Tag` and basic authentication.
    pub edge: Edge,
    /// Set exactly when `strategy` is `compose`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose: Option<ComposeSpec>,
    /// `header` (default) or `transparent`: whether the container sees the visitor's IP as the
    /// peer address of the connection (IPv4 visitors; needs the host step in docs/prod-install.md).
    pub client_ip_mode: ClientIpMode,
    /// Persistent directories (not with `compose`, which declares its own). A workload with
    /// volumes is deployed stop-then-start, never blue/green.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    /// Not with `compose` or a database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_deploy: Option<DeployStep>,
    /// Not with `compose`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_deploy: Option<DeployStep>,
    /// The edge answers the other of the bare and `www.` names with a permanent redirect. Not
    /// with `compose` or a database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub www_redirect: Option<WwwRedirect>,
    /// `--target` of a Dockerfile build.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile_target: Option<String>,
    /// Labels for the operator's lists; nothing else reads them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Set for a managed database; fixed at creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<Database>,
    /// Managed databases this workload can reach; it reaches no other.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<DatabaseLink>,
    /// The systemd slice the containers run in: the shared limits of one customer service
    /// ([`valid_cgroup_parent`]). The platform makes the slice; unset is Docker's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup_parent: Option<String>,
    /// Databases only: the port published on `ENGINE_DATABASE_VPN_ADDRESS`. Set by the admin UI,
    /// never by a `/v1` client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_port: Option<u16>,
}

/// Where the VPN ports of databases are taken from.
pub const VPN_PORTS: std::ops::RangeInclusive<u16> = 20000..=20999;

/// `deployvera-dv<32 lowercase hex digits>.slice` and nothing else: no path, no other slice.
pub fn valid_cgroup_parent(slice: &str) -> bool {
    slice.strip_prefix("deployvera-dv").and_then(|rest| rest.strip_suffix(".slice")).is_some_and(
        |id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
    )
}

pub const MAX_DATABASE_LINKS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseLink {
    /// Workload id of the database, also its host name on the private network.
    pub id: String,
    /// Variable the engine sets to the connection URL; unset only opens the network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            health: Health::default(),
            limits: Limits::default(),
            drain_seconds: 5,
            strategy: None,
            publish_directory: None,
            spa: false,
            install_command: None,
            build_command: None,
            start_command: None,
            read_only: false,
            user: None,
            build: BuildLimits::default(),
            edge: Edge::default(),
            compose: None,
            client_ip_mode: ClientIpMode::default(),
            volumes: Vec::new(),
            pre_deploy: None,
            post_deploy: None,
            www_redirect: None,
            dockerfile_target: None,
            tags: Vec::new(),
            database: None,
            databases: Vec::new(),
            cgroup_parent: None,
            vpn_port: None,
        }
    }
}

/// `uid` or `uid:gid`, numbers only (names would need the image's passwd file).
fn valid_user(user: &str) -> bool {
    let mut parts = user.split(':');
    let number = |part: Option<&str>| {
        part.is_some_and(|p| (1..=10).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    };
    number(parts.next())
        && (parts.clone().next().is_none() || number(parts.next()))
        && parts.next().is_none()
}

/// Upper bounds of a single workload's limits, so a request cannot ask for more than any node has.
pub const MAX_MEMORY_MB: u64 = 65_536;
pub const MAX_CPUS: f64 = 64.0;

impl Spec {
    /// Fills in what the engine fixes for a database, before [`Spec::validate`] and storing.
    pub fn apply_database(&mut self) {
        let Some(database) = &self.database else { return };
        if self.volumes.is_empty() {
            self.volumes = database.volumes();
        }
        if self.user.is_none() {
            self.user = Some(database.user().into());
        }
        self.limits.memory_mb = self.limits.memory_mb.or(database.least_memory_mb());
        self.health.timeout_seconds = self.health.timeout_seconds.max(DATABASE_START_TIMEOUT_SECS);
        self.drain_seconds = self.drain_seconds.max(DATABASE_STOP_SECS);
    }

    fn validate_database(&self, database: &Database) -> Result<(), String> {
        database.check_version()?;
        if self.strategy.is_some() || self.compose.is_some() {
            return Err("a database takes no strategy or compose".into());
        }
        if self.edge != Edge::default() || self.client_ip_mode != ClientIpMode::Header {
            return Err(
                "a database is not served by the edge: leave edge and client_ip_mode out".into()
            );
        }
        if self.read_only {
            return Err("a database cannot be read_only".into());
        }
        if self.volumes != database.volumes() || self.user.as_deref() != Some(database.user()) {
            return Err("the engine sets a database's volumes and user: leave them out".into());
        }
        if let (Some(least), Some(given)) = (database.least_memory_mb(), self.limits.memory_mb)
            && given < least
        {
            return Err(format!("limits.memory_mb must be at least {least} for this database"));
        }
        Ok(())
    }

    fn validate_links(&self) -> Result<(), String> {
        if self.databases.is_empty() {
            return Ok(());
        }
        if self.database.is_some() || self.compose.is_some() {
            return Err("spec.databases is for single-container applications only".into());
        }
        if self.databases.len() > MAX_DATABASE_LINKS {
            return Err(format!("at most {MAX_DATABASE_LINKS} databases per workload"));
        }
        let (mut ids, mut names) = (Vec::new(), Vec::new());
        for link in &self.databases {
            if !valid_workload_id(&link.id) || ids.contains(&&link.id) {
                return Err("spec.databases: every id must be a workload id, used once".into());
            }
            ids.push(&link.id);
            if let Some(name) = &link.env {
                if !valid_env_key(name) || names.contains(&name) {
                    return Err("spec.databases: env must be a variable name (not PORT), \
                                used once"
                        .into());
                }
                names.push(name);
            }
        }
        Ok(())
    }

    /// The custom commands. The message never repeats a command: it may hold a secret. What
    /// depends on the source (an image, a Dockerfile path) is checked by the API.
    fn validate_commands(&self) -> Result<(), String> {
        let commands = [
            ("install_command", &self.install_command),
            ("build_command", &self.build_command),
            ("start_command", &self.start_command),
        ];
        for (name, command) in commands {
            let Some(command) = command else { continue };
            if command.is_empty()
                || command.trim() != command
                || command.len() > MAX_COMMAND_BYTES
                || command.contains(['\0', '\n', '\r'])
            {
                return Err(format!(
                    "{name} must be one line of 1 to {MAX_COMMAND_BYTES} bytes without leading \
                     or trailing spaces"
                ));
            }
            if self.database.is_some() {
                return Err(format!("{name}: the engine decides how a database is run"));
            }
            if self.compose.is_some() {
                return Err(format!(
                    "{name} is not supported for Compose workloads: set it in the Compose file"
                ));
            }
        }
        let builds = self.install_command.is_some() || self.build_command.is_some();
        if builds && self.strategy.as_deref() == Some("dockerfile") {
            return Err("install_command and build_command are for Railpack builds: with a \
                        Dockerfile, put them in the Dockerfile"
                .into());
        }
        if self.start_command.is_some() && self.publish_directory.is_some() {
            return Err("a static site (publish_directory) is served by the engine's web server: \
                        leave start_command out"
                .into());
        }
        Ok(())
    }

    fn validate_target(&self) -> Result<(), String> {
        let Some(target) = &self.dockerfile_target else { return Ok(()) };
        if !valid_target(target) {
            return Err(format!(
                "dockerfile_target must be a stage name: a letter, then letters, digits, '_', \
                 '.' or '-', at most {MAX_TARGET_BYTES} bytes"
            ));
        }
        if self.strategy.as_deref().is_some_and(|s| s != "dockerfile")
            || self.publish_directory.is_some()
            || self.database.is_some()
        {
            return Err("dockerfile_target is only for the dockerfile strategy".into());
        }
        Ok(())
    }

    fn validate_tags(&self) -> Result<(), String> {
        let unique = |(index, tag): (usize, &String)| !self.tags[..index].contains(tag);
        if self.tags.len() > MAX_TAGS
            || !self.tags.iter().all(|tag| valid_tag(tag))
            || !self.tags.iter().enumerate().all(unique)
        {
            return Err(format!(
                "tags: at most {MAX_TAGS} different labels of 1 to {MAX_TAG_CHARS} letters, \
                 digits, '-', '_' or '.'"
            ));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.health.path.starts_with('/') || self.health.path.contains(char::is_whitespace) {
            return Err("health.path must start with / and contain no spaces".into());
        }
        if !(1..=600).contains(&self.health.timeout_seconds) {
            return Err("health.timeout_seconds must be between 1 and 600".into());
        }
        if !(100..=10_000).contains(&self.health.interval_ms) {
            return Err("health.interval_ms must be between 100 and 10000".into());
        }
        if self.limits.memory_mb.is_some_and(|mb| !(16..=MAX_MEMORY_MB).contains(&mb)) {
            return Err(format!("limits.memory_mb must be between 16 and {MAX_MEMORY_MB}"));
        }
        if self.limits.cpus.is_some_and(|cpus| !(0.01..=MAX_CPUS).contains(&cpus)) {
            return Err(format!("limits.cpus must be between 0.01 and {MAX_CPUS}"));
        }
        if self.health.retries > MAX_HEALTH_RETRIES {
            return Err(format!("health.retries must be at most {MAX_HEALTH_RETRIES}"));
        }
        if self.health.start_period_secs > MAX_START_PERIOD_SECS {
            return Err(format!(
                "health.start_period_secs must be at most {MAX_START_PERIOD_SECS}"
            ));
        }
        if self
            .build
            .memory_mb
            .is_some_and(|mb| !(MIN_BUILD_MEMORY_MB..=MAX_MEMORY_MB).contains(&mb))
        {
            return Err(format!(
                "build.memory_mb must be between {MIN_BUILD_MEMORY_MB} and {MAX_MEMORY_MB}"
            ));
        }
        if self.build.cpus.is_some_and(|cpus| !(MIN_BUILD_CPUS..=MAX_CPUS).contains(&cpus)) {
            return Err(format!("build.cpus must be between {MIN_BUILD_CPUS} and {MAX_CPUS}"));
        }
        if self.cgroup_parent.as_deref().is_some_and(|slice| !valid_cgroup_parent(slice)) {
            return Err("cgroup_parent must be deployvera-dv<32 lowercase hex digits>.slice".into());
        }
        if let Some(port) = self.vpn_port
            && (self.database.is_none() || !VPN_PORTS.contains(&port))
        {
            return Err("vpn_port is for databases, set by the admin UI".into());
        }
        self.edge.validate()?;
        if self.drain_seconds > 300 {
            return Err("drain_seconds must be at most 300".into());
        }
        if self
            .strategy
            .as_deref()
            .is_some_and(|s| !["dockerfile", "railpack", COMPOSE_STRATEGY].contains(&s))
        {
            return Err("strategy must be dockerfile, railpack or compose".into());
        }
        if self.spa && self.publish_directory.is_none() {
            return Err("spa needs publish_directory".into());
        }
        if self.publish_directory.is_some()
            && self.strategy.as_deref().is_some_and(|s| s != "railpack")
        {
            return Err("publish_directory needs the railpack strategy (or none)".into());
        }
        match (self.strategy.as_deref() == Some(COMPOSE_STRATEGY), &self.compose) {
            (true, None) => return Err("the compose strategy needs spec.compose".into()),
            (false, Some(_)) => return Err("spec.compose needs strategy compose".into()),
            (true, Some(_)) if self.client_ip_mode == ClientIpMode::Transparent => {
                // The hop routes to one container's own address; a stack has no such single one.
                return Err(
                    "client_ip_mode transparent is not supported for Compose workloads".into()
                );
            }
            (true, Some(compose)) => compose.validate()?,
            (false, None) => {}
        }
        if self.compose.is_some() && !self.volumes.is_empty() {
            return Err("volumes cannot be combined with compose: declare them in the file".into());
        }
        if let Some(step) = &self.post_deploy {
            if self.compose.is_some() {
                return Err("post_deploy is not supported for Compose workloads".into());
            }
            check_command(&step.command, step.timeout_seconds)
                .map_err(|error| format!("post_deploy.{error}"))?;
        }
        if let Some(step) = &self.pre_deploy {
            if self.compose.is_some() || self.database.is_some() {
                return Err("pre_deploy is only for single-container applications".into());
            }
            check_command(&step.command, step.timeout_seconds)
                .map_err(|error| format!("pre_deploy.{error}"))?;
        }
        if self.www_redirect.is_some() && (self.compose.is_some() || self.database.is_some()) {
            return Err("www_redirect is only for single-container applications".into());
        }
        self.validate_target()?;
        self.validate_tags()?;
        self.validate_commands()?;
        validate_volumes(&self.volumes)?;
        if self.user.as_deref().is_some_and(|user| !valid_user(user)) {
            return Err("user must be a numeric uid or uid:gid".into());
        }
        if let Some(database) = &self.database {
            self.validate_database(database)?;
        }
        self.validate_links()?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Workload {
    pub id: String,
    /// Set by the database at creation, never changed and never reused (ids can be).
    #[serde(skip)]
    pub uid: String,
    /// Image of the live release; empty until the first release is live.
    pub image: String,
    pub replicas: i32,
    pub node_id: Option<String>,
    pub port: Option<i32>,
    pub hosts: Vec<String>,
    pub spec: Spec,
    pub source: Option<Source>,
    pub generation: i64,
    pub observed_generation: i64,
    pub current_release: Option<i64>,
    /// The newest release that was not cancelled failed. Filled when workloads are read.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub last_deploy_failed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Release {
    pub id: i64,
    pub workload_id: String,
    pub status: String,
    pub source_ref: Option<String>,
    pub image: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
    /// `normal`, or `shadow` for a build-only release that never runs.
    pub kind: String,
    /// Shadow releases: what the platform reported about the other builder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external: Option<serde_json::Value>,
    /// Shadow releases: what the engine measured (seconds, image bytes, strategy).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_stats: Option<serde_json::Value>,
    /// What the build produced (contract 13). Today `image_digest` is the local image id; once
    /// images go to a registry it is the manifest digest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_bytes: Option<i64>,
    /// The node that built the image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub built_node_id: Option<String>,
    /// Build claims so far (a build that was claimed and then interrupted counts again).
    pub attempts: i32,
    /// Set when the pruner removed the image: a rollback to this release is not possible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_purged_at: Option<String>,
    /// Only filled when a single release is read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

/// Workload ids become container names and directory names: lowercase DNS-label style.
pub fn valid_workload_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=40).contains(&bytes.len())
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

/// True when `name` is itself a public suffix of the Mozilla Public Suffix List (ICANN and private
/// sections: `com`, `co.uk`, `github.io`, `vercel.app`), compiled into the binary by the `psl`
/// crate, so nothing is fetched or kept on the heap. A name under a suffix (`example.co.uk`) is
/// not one. A TLD the list does not know is no suffix either (the list's implicit `*` rule is
/// ignored, `is_known`), so `example.test` and `internal.example` stay ordinary names.
/// Case-insensitive; a trailing dot is not part of the name.
pub fn is_public_suffix(name: &str) -> bool {
    use psl::Psl;
    let name = name.to_ascii_lowercase();
    psl::List
        .suffix(name.as_bytes())
        .is_some_and(|suffix| suffix.is_known() && suffix.as_bytes().len() == name.len())
}

/// Plain DNS names, optionally with a leading `*.` wildcard label. Neither the name nor the parent
/// of a wildcard may be a public suffix (`*.com`, `*.co.uk`, `*.github.io` would cover other
/// people's sites), and a wildcard parent needs a dot (`*.localhost`). No empty labels, so no
/// trailing dot.
pub fn valid_host(host: &str) -> bool {
    let name = host.strip_prefix("*.").unwrap_or(host);
    !name.is_empty()
        && host.len() <= 253
        && !name.starts_with('-')
        && name.split('.').all(|label| !label.is_empty())
        && (name.len() == host.len() || name.contains('.'))
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        && !is_public_suffix(name)
}

/// Repository namespace of the images the builder produces (`engine/<workload>:<release>`).
pub const BUILT_IMAGE_NAMESPACE: &str = "engine/";

/// Ids of the DeployVera API's customer workloads: `dv-` and 12 hex digits.
pub const RUNTIME_PREFIX: &str = "dv-";
/// Ids of resources imported from Coolify.
pub const IMPORT_PREFIX: &str = "cf-";
/// Ids of workloads that only try to build a customer's repository.
pub const SHADOW_PREFIX: &str = "shadow-";

/// Ids of the previews of pull requests ([`crate::previews`]). Only the engine makes, changes and
/// deletes them.
pub const PREVIEW_PREFIX: &str = "pull-preview-";

pub fn is_preview(workload: &str) -> bool {
    workload.starts_with(PREVIEW_PREFIX)
}

/// Whether the source of this workload is a customer's, who must not reach what is the operator's.
/// The code of a pull request counts as that: nobody has approved it.
pub fn is_customer(workload: &str) -> bool {
    [RUNTIME_PREFIX, IMPORT_PREFIX, SHADOW_PREFIX, PREVIEW_PREFIX]
        .iter()
        .any(|it| workload.starts_with(it))
}

/// True for a reference to an image that only exists because this engine built it, or to a local
/// image by id: the `engine/` repository (also behind a registry prefix such as
/// `registry.example.com/engine/x`), `sha256:` ids and bare hex ids. Such a reference must never
/// come from a client (it would run another workload's image) and must never be pulled.
pub fn is_engine_image(image: &str) -> bool {
    let image = image.to_ascii_lowercase();
    if image.starts_with("sha256:") {
        return true;
    }
    if (12..=64).contains(&image.len()) && image.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    // A first component with a dot or colon, or `localhost`, is a registry, not a repository.
    let repository = match image.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => rest,
        _ => image.as_str(),
    };
    repository.starts_with(BUILT_IMAGE_NAMESPACE)
}

/// Where an environment variable applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvScope {
    /// In the running container.
    #[default]
    Runtime,
    /// Only while building, as a BuildKit secret.
    Build,
    Both,
}

impl EnvScope {
    pub fn as_str(self) -> &'static str {
        match self {
            EnvScope::Runtime => "runtime",
            EnvScope::Build => "build",
            EnvScope::Both => "both",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [EnvScope::Runtime, EnvScope::Build, EnvScope::Both]
            .into_iter()
            .find(|scope| scope.as_str() == name)
    }

    pub fn at_build(self) -> bool {
        self != EnvScope::Runtime
    }
}

/// One variable as written by a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
    pub scope: EnvScope,
}

/// A variable that is also given to the build tools must not be able to change how they run.
const BUILD_RESERVED: [&str; 9] =
    ["PATH", "HOME", "USER", "SHELL", "TMPDIR", "PWD", "LD_PRELOAD", "LD_LIBRARY_PATH", "IFS"];
const BUILD_RESERVED_PREFIXES: [&str; 5] = ["DOCKER_", "BUILDKIT_", "BUILDX_", "ENGINE_", "GIT_"];

/// Names allowed for variables with a `build` or `both` scope.
pub fn valid_build_key(key: &str) -> bool {
    valid_env_key(key)
        && !BUILD_RESERVED.contains(&key)
        && !BUILD_RESERVED_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

/// Environment variable names; `PORT` is reserved because the engine sets it.
pub fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    key != "PORT"
        && key.len() <= 128
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_commands_are_one_trimmed_line_and_only_where_they_apply() {
        let check = |spec: serde_json::Value| {
            let mut spec: Spec = serde_json::from_value(spec).unwrap();
            spec.apply_database();
            spec.validate()
        };
        let odd = "echo 'a b' \"$(id)\"; npm ci && x=1,2";
        for field in ["install_command", "build_command", "start_command"] {
            assert!(check(serde_json::json!({ field: odd })).is_ok(), "{field}");
            assert!(check(serde_json::json!({ field: "x".repeat(MAX_COMMAND_BYTES) })).is_ok());
            for bad in ["", " ", " a", "a ", "a\nb", "a\rb", "a\0b"] {
                assert!(check(serde_json::json!({ field: bad })).is_err(), "{field} {bad:?}");
            }
            let long = "x".repeat(MAX_COMMAND_BYTES + 1);
            assert!(check(serde_json::json!({ field: long })).is_err());
            let database = serde_json::json!({"engine": "redis", "version": "8"});
            assert!(check(serde_json::json!({"database": database, field: "x"})).is_err());
            let compose = serde_json::json!({"strategy": "compose", "compose": {}, field: "x"});
            assert!(check(compose).is_err(), "{field}");
        }
        for field in ["install_command", "build_command"] {
            assert!(check(serde_json::json!({"strategy": "dockerfile", field: "x"})).is_err());
            assert!(check(serde_json::json!({"publish_directory": "dist", field: "x"})).is_ok());
        }
        assert!(check(serde_json::json!({"strategy": "dockerfile", "start_command": "x"})).is_ok());
        assert!(
            check(serde_json::json!({"publish_directory": "d", "start_command": "x"})).is_err()
        );
        // Unset fields are not written, so older binaries still read other workloads.
        let written = serde_json::to_string(&Spec::default()).unwrap();
        assert!(!written.contains("_command"), "{written}");
    }

    #[test]
    fn spec_defaults_are_valid_and_unknown_fields_are_rejected() {
        assert!(Spec::default().validate().is_ok());
        let spec: Spec = serde_json::from_str(r#"{"health":{"path":"/up"}}"#).unwrap();
        assert_eq!(spec.health.path, "/up");
        assert_eq!(spec.health.timeout_seconds, 60);
        assert!(serde_json::from_str::<Spec>(r#"{"healt":{}}"#).is_err());
    }

    #[test]
    fn spec_rejects_out_of_range_values() {
        let bad_path =
            Spec { health: Health { path: "up".into(), ..Health::default() }, ..Spec::default() };
        assert!(bad_path.validate().is_err());
        let tiny = Spec { limits: Limits { memory_mb: Some(1), cpus: None }, ..Spec::default() };
        assert!(tiny.validate().is_err());
        let unknown = Spec { strategy: Some("buildpacks".into()), ..Spec::default() };
        assert!(unknown.validate().is_err());
    }

    #[test]
    fn a_static_site_is_built_with_railpack_and_spa_needs_a_directory() {
        let spec = |json: &str| serde_json::from_str::<Spec>(json).unwrap().validate();
        assert!(spec(r#"{"publish_directory":"dist","spa":true}"#).is_ok());
        assert!(spec(r#"{"publish_directory":"/","strategy":"nixpacks"}"#).is_ok());
        assert!(spec(r#"{"spa":true}"#).is_err());
        assert!(spec(r#"{"publish_directory":"dist","strategy":"dockerfile"}"#).is_err());
        let stored = serde_json::to_value(Spec::default()).unwrap();
        assert!(stored.get("publish_directory").is_none() && stored.get("spa").is_none());
    }

    #[test]
    fn compose_strategy_and_spec_come_together_and_routes_are_checked() {
        let compose = |routes: &str| {
            serde_json::from_str::<Spec>(&format!(
                r#"{{"strategy":"compose","compose":{{"routes":{routes}}}}}"#
            ))
            .unwrap()
        };
        let good = compose(r#"[{"service":"web","port":3000,"hosts":["app.example.com"]}]"#);
        assert!(good.validate().is_ok());
        assert_eq!(good.compose.as_ref().unwrap().file, "docker-compose.yml");
        assert!(compose("[]").validate().is_ok());
        for bad in [
            r#"[{"service":"Web","port":3000,"hosts":["a.example.com"]}]"#,
            r#"[{"service":"web","port":0,"hosts":["a.example.com"]}]"#,
            r#"[{"service":"web","port":3000,"hosts":[]}]"#,
            r#"[{"service":"web","port":3000,"hosts":["com"]}]"#,
            r#"[{"service":"web","port":3000,"hosts":["A.example.com"]}]"#,
            r#"[{"service":"web","port":3000,"hosts":["a.example.com"]},{"service":"api","port":1,"hosts":["a.example.com"]}]"#,
        ] {
            assert!(compose(bad).validate().is_err(), "{bad}");
        }
        let alone = Spec { strategy: Some("compose".into()), ..Spec::default() };
        assert!(alone.validate().is_err());
        let stray = Spec { compose: good.compose.clone(), ..Spec::default() };
        assert!(stray.validate().is_err());
        assert!(serde_json::from_str::<Spec>(r#"{"compose":{"fle":"x"}}"#).is_err());
        let plain = serde_json::to_value(Spec::default()).unwrap();
        assert!(plain.get("compose").is_none(), "an absent compose spec is not stored");
        let stored = serde_json::to_value(&good).unwrap();
        assert!(stored["compose"].get("text").is_none(), "older binaries read a git Compose spec");
        let with = |text: &str, file: &str| {
            let mut spec = good.clone();
            let compose = spec.compose.as_mut().unwrap();
            (compose.text, compose.file) = (Some(text.into()), file.into());
            spec.validate()
        };
        assert!(with("services: {}", DEFAULT_COMPOSE_FILE).is_ok());
        assert!(with("services: {}", "other.yml").is_err());
        assert!(with(" \n", DEFAULT_COMPOSE_FILE).is_err());
        assert!(with(&"x".repeat(MAX_COMPOSE_TEXT_BYTES + 1), DEFAULT_COMPOSE_FILE).is_err());
    }

    #[test]
    fn volumes_are_named_directories_that_do_not_overlap() {
        let volume = |name: &str, path: &str| Volume { name: name.into(), path: path.into() };
        let with = |volumes: Vec<Volume>| Spec { volumes, ..Spec::default() };
        let good = with(vec![
            volume("data", "/var/lib/postgresql"),
            volume("data-2", "/var/lib/postgresql-backup"),
            volume("running", "/running"),
        ]);
        assert_eq!(good.validate(), Ok(()));
        for name in ["", "A", "a_b", "a.b", "-a", "a-", "a/b", &"a".repeat(33)] {
            assert!(with(vec![volume(name, "/data")]).validate().is_err(), "{name:?}");
        }
        for path in [
            "",
            "data",
            "/",
            "/data/",
            "//data",
            "/a//b",
            "/a/./b",
            "/a/../etc",
            "/data:ro",
            "/proc",
            "/proc/1",
            "/sys/fs",
            "/dev",
            "/etc",
            "/etc/nginx",
            "/run",
            "/run/x",
            "/var/run",
            "/var/run/docker.sock",
            "/a\nb",
            &format!("/{}", "a".repeat(255)),
        ] {
            assert!(with(vec![volume("data", path)]).validate().is_err(), "{path:?}");
        }
        for pair in [
            [volume("a", "/data"), volume("a", "/other")],
            [volume("a", "/data"), volume("b", "/data")],
            [volume("a", "/data"), volume("b", "/data/inner")],
            [volume("a", "/data/inner"), volume("b", "/data")],
        ] {
            assert!(with(pair.to_vec()).validate().is_err(), "{pair:?}");
        }
        let many =
            |n: usize| with((0..n).map(|i| volume(&format!("v{i}"), &format!("/v{i}"))).collect());
        assert!(many(MAX_VOLUMES).validate().is_ok());
        assert!(many(MAX_VOLUMES + 1).validate().is_err());
        let mut stack = many(1);
        stack.strategy = Some(COMPOSE_STRATEGY.into());
        stack.compose = Some(serde_json::from_str("{}").unwrap());
        assert!(stack.validate().unwrap_err().contains("compose"));
        // No host paths, drivers or options: unknown fields are refused.
        for extra in [r#""source":"/srv""#, r#""driver":"local""#, r#""read_only":true"#] {
            let json = format!(r#"{{"volumes":[{{"name":"a","path":"/a",{extra}}}]}}"#);
            assert!(serde_json::from_str::<Spec>(&json).is_err(), "{json}");
        }
        assert!(serde_json::to_value(Spec::default()).unwrap().get("volumes").is_none());
        assert_eq!(volume_name("my-app", "data"), "engine_my-app_data");
    }

    #[test]
    fn a_database_spec_is_filled_in_by_the_engine_and_takes_nothing_else() {
        let database = |json: &str| {
            let mut spec: Spec = serde_json::from_str(json).unwrap();
            spec.apply_database();
            spec
        };
        for (engine, version, path, user) in [
            ("postgres", "16", "/var/lib/postgresql/data", "70:70"),
            ("postgres", "18", "/var/lib/postgresql", "70:70"),
            ("redis", "8", "/data", "999:1000"),
            ("mysql", "8.4", "/var/lib/mysql", "999:999"),
            ("mariadb", "11.8", "/var/lib/mysql", "999:999"),
        ] {
            let spec = database(&format!(
                r#"{{"database":{{"engine":"{engine}","version":"{version}"}}}}"#
            ));
            assert_eq!(spec.validate(), Ok(()), "{engine} {version}");
            assert_eq!(spec.volumes, [Volume { name: "data".into(), path: path.into() }]);
            assert_eq!(spec.user.as_deref(), Some(user));
            assert_eq!((spec.health.timeout_seconds, spec.drain_seconds), (300, 60));
            // What was stored is accepted again (a PATCH may send it back).
            let mut again = spec.clone();
            again.apply_database();
            assert_eq!(again, spec);
        }
        let pg = r#""database":{"engine":"postgres","version":"18"}"#;
        for extra in [
            r#""strategy":"dockerfile""#,
            r#""strategy":"compose","compose":{}"#,
            r#""edge":{"noindex":true}"#,
            r#""client_ip_mode":"transparent""#,
            r#""read_only":true"#,
            r#""user":"0""#,
            r#""volumes":[{"name":"data","path":"/elsewhere"}]"#,
        ] {
            assert!(database(&format!("{{{pg},{extra}}}")).validate().is_err(), "{extra}");
        }
        for (engine, version) in [
            ("postgres", "17"),
            ("postgres", "18.1"),
            ("redis", "6"),
            ("valkey", "8"),
            ("mysql", "8.0"),
            ("mariadb", "11"),
            ("mongodb", "9.0"),
        ] {
            let json = format!(r#"{{"database":{{"engine":"{engine}","version":"{version}"}}}}"#);
            assert!(database(&json).validate().is_err(), "{engine} {version}");
        }
        assert!(
            serde_json::from_str::<Spec>(r#"{"database":{"engine":"keydb","version":"6"}}"#)
                .is_err()
        );
        assert!(serde_json::to_value(Spec::default()).unwrap().get("database").is_none());
    }

    #[test]
    fn the_redis_family_has_the_images_production_runs() {
        for (engine, version, image, server) in [
            (DatabaseEngine::Redis, "7", "redis:7-alpine", "redis-server"),
            (DatabaseEngine::Redis, "7.2", "redis:7.2-alpine", "redis-server"),
            (DatabaseEngine::Valkey, "9", "valkey/valkey:9-alpine", "valkey-server"),
        ] {
            let database = Database { engine, version: version.into() };
            assert!(database.check_version().is_ok());
            assert_eq!(database.image(), image);
            let command = database.command(100 << 20).join(" ");
            assert!(command.contains(&format!("docker-entrypoint.sh {server} - ")), "{command}");
        }
        let valkey = Database { engine: DatabaseEngine::Valkey, version: "8".into() };
        assert!(valkey.check_version().is_err());
    }

    #[test]
    fn redis_gets_its_password_from_the_environment_not_from_its_arguments() {
        let redis = Database { engine: DatabaseEngine::Redis, version: "8".into() };
        let command = redis.command(100 << 20);
        assert!(command[2].contains("requirepass $REDIS_PASSWORD\n"), "{command:?}");
        assert!(command[2].contains("maxmemory 73400320\n"), "{command:?}");
    }

    #[test]
    fn the_mysql_family_and_mongodb_fit_their_limit_and_mark_their_first_initialization() {
        let pool = |mb: i64| buffer_pool(mb << 20) >> 20;
        assert_eq!([pool(16), pool(512), pool(1024), pool(4096)], [32, 192, 384, 1632]);
        assert_eq!(buffer_pool(i64::MAX), buffer_pool((MAX_MEMORY_MB as i64) << 20));
        assert!(buffer_pool(i64::MAX) / POOL_CHUNK_BYTES <= 1000);
        for (engine, version, image, server, least) in [
            (
                DatabaseEngine::Mysql,
                "8.4",
                "mysql:8.4",
                "mysqld --datadir=/var/lib/mysql/data",
                512,
            ),
            (
                DatabaseEngine::Mysql,
                "9.7",
                "mysql:9.7",
                "mysqld --datadir=/var/lib/mysql/data",
                512,
            ),
            (DatabaseEngine::Mariadb, "11.8", "mariadb:11.8", "mariadbd --datadir=", 512),
            (DatabaseEngine::Mariadb, "12.3", "mariadb:12.3", "mariadbd --datadir=", 512),
            (DatabaseEngine::Mongodb, "8.0", "mongo:8.0", "mongod --dbpath /data/db/data", 1024),
        ] {
            let database = Database { engine, version: version.into() };
            assert_eq!(database.image(), image);
            let command = database.command(512 << 20);
            assert_eq!(command[0], "bash");
            assert!(command[2].contains(&format!("set -- {server}")), "{command:?}");
            let steps = ["rm -rf -- ", ": > \"$mark\"", ". docker-entrypoint.sh", "rm \"$mark\""];
            let found = steps.map(|step| command[2].find(step).unwrap());
            assert!(found.is_sorted(), "{command:?}");
            // The password is only ever named, never written.
            assert!(!command[2].contains(database.password_key()));

            let mut spec = Spec { database: Some(database), ..Spec::default() };
            spec.apply_database();
            assert_eq!((spec.validate(), spec.limits.memory_mb), (Ok(()), Some(least)));
            spec.limits.memory_mb = Some(least - 1);
            assert!(spec.validate().unwrap_err().contains("at least"));
        }
        let mongo = Database { engine: DatabaseEngine::Mongodb, version: "8.0".into() };
        assert_eq!(mongo.url("db", "pw"), "mongodb://root:pw@db:27017/app?authSource=admin");
        assert_eq!(mongo.volumes().len(), 2, "both directories the image declares");
    }

    #[test]
    fn spec_limits_have_upper_bounds() {
        let limits =
            |memory_mb, cpus| Spec { limits: Limits { memory_mb, cpus }, ..Spec::default() };
        assert!(limits(Some(MAX_MEMORY_MB), Some(MAX_CPUS)).validate().is_ok());
        assert!(limits(Some(MAX_MEMORY_MB + 1), None).validate().is_err());
        assert!(limits(Some(1_048_576), None).validate().is_err());
        assert!(limits(None, Some(MAX_CPUS + 1.0)).validate().is_err());
        assert!(limits(None, Some(256.0)).validate().is_err());
        assert!(limits(None, Some(f64::NAN)).validate().is_err());
    }

    #[test]
    fn wildcard_hosts_need_a_parent_with_a_dot() {
        for good in ["*.example.com", "*.a.b.example.com", "app.example.com", "localhost"] {
            assert!(valid_host(good), "{good}");
        }
        for bad in ["*.com", "*.localhost", "*.", "*", "*.-x.com", "*..com", "*.exa mple.com"] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn hosts_under_a_public_suffix_are_fine_and_the_suffix_itself_is_not() {
        for good in [
            "*.apps.example.com",
            "*.example.co.uk",
            "*.example.test",
            "*.internal.example",
            "*.Example.COM",
            "example.co.uk",
            "foo.github.io",
            "app.vercel.app",
            "EXAMPLE.co.uk",
            "*.example.xn--55qx5d.cn",
        ] {
            assert!(valid_host(good), "{good}");
        }
        for bad in [
            "*.com",
            "*.co.uk",
            "*.CO.UK",
            "*.github.io",
            "*.vercel.app",
            "*.xn--55qx5d.cn",
            "co.uk",
            "Co.Uk",
            "com",
            "github.io",
            "example.com.",
            "*.example.com.",
            ".example.com",
            "a..example.com",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn public_suffixes_come_from_both_sections_of_the_list() {
        for suffix in ["com", "co.uk", "github.io", "vercel.app", "CO.UK"] {
            assert!(is_public_suffix(suffix), "{suffix}");
        }
        // Registrable names, unknown TLDs and the empty name are no suffix.
        for name in ["example.com", "example.co.uk", "example.test", "internal.example", "test", ""]
        {
            assert!(!is_public_suffix(name), "{name}");
        }
    }

    #[test]
    fn built_and_local_images_are_recognised() {
        for internal in [
            "engine/app:3",
            "engine/app",
            "ENGINE/app:3",
            "docker.io/engine/app:3",
            "registry.example.com/engine/app:3",
            "registry.example.com:5000/engine/app",
            "localhost/engine/app",
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "0123456789ab",
        ] {
            assert!(is_engine_image(internal), "{internal}");
        }
        for ordinary in [
            "busybox:1",
            "busybox",
            "ghcr.io/org/app:1.2",
            "org/engine/app:1",
            "engine:5000/app",
            "engineer/app",
            "registry.example.com/org/engine/app",
        ] {
            assert!(!is_engine_image(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn source_round_trips_with_the_ref_field_name() {
        let json = r#"{"kind":"git","url":"https://example.com/a.git","ref":"main"}"#;
        let source: Source = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            Source::Git {
                url: "https://example.com/a.git".into(),
                git_ref: Some("main".into()),
                base_directory: None,
                dockerfile: None,
            }
        );
        assert_eq!(serde_json::to_value(&source).unwrap()["ref"], "main");
        // The new fields are optional, and absent ones are not written back.
        assert_eq!(serde_json::to_value(&source).unwrap().get("base_directory"), None);
        let nested: Source = serde_json::from_str(
            r#"{"kind":"git","url":"https://example.com/a.git","base_directory":"/apps/web","dockerfile":"/Dockerfile.prod"}"#,
        )
        .unwrap();
        assert!(matches!(&nested, Source::Git { base_directory: Some(b), dockerfile: Some(d), .. }
            if b == "/apps/web" && d == "/Dockerfile.prod"));
        assert!(
            serde_json::from_str::<Source>(
                r#"{"kind":"git","url":"https://example.com/a.git","context":"x"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<Source>(r#"{"kind":"svn","url":"x"}"#).is_err());
    }

    #[test]
    fn names_are_validated() {
        assert!(valid_workload_id("my-app-2"));
        assert!(!valid_workload_id("My-App"));
        assert!(!valid_workload_id("-app"));
        assert!(!valid_workload_id(&"a".repeat(41)));
        assert!(valid_host("app.example.com") && valid_host("*.example.com"));
        assert!(!valid_host("a b.example.com") && !valid_host(""));
        assert!(valid_env_key("DATABASE_URL") && !valid_env_key("PORT") && !valid_env_key("1A"));
    }

    #[test]
    fn the_container_user_is_numeric() {
        for good in ["1000", "1000:1000", "65534:0"] {
            assert!(valid_user(good), "{good}");
        }
        for bad in ["", "root", "1000:", ":1", "1:2:3", "-1", "12345678901"] {
            assert!(!valid_user(bad), "{bad}");
        }
        let spec = Spec { user: Some("app".into()), ..Spec::default() };
        assert!(spec.validate().is_err());
        assert!(
            Spec { user: Some("1000".into()), read_only: true, ..Spec::default() }
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn build_variables_cannot_reshape_the_build_tools() {
        assert!(valid_build_key("NPM_TOKEN") && valid_build_key("RAILPACK_NODE_VERSION"));
        for bad in [
            "PATH",
            "HOME",
            "DOCKER_HOST",
            "BUILDKIT_PROGRESS",
            "ENGINE_API_TOKEN",
            "GIT_SSH",
            "PORT",
        ] {
            assert!(!valid_build_key(bad), "{bad}");
        }
        assert!(valid_env_key("PATH"), "a runtime variable may be named PATH");
        assert_eq!(EnvScope::parse("both"), Some(EnvScope::Both));
        assert_eq!(EnvScope::parse("secret"), None);
        assert!(EnvScope::Build.at_build() && !EnvScope::Runtime.at_build());
    }

    #[test]
    fn the_new_settings_are_optional_bounded_and_fit_the_workload() {
        let plain = serde_json::to_value(Spec::default()).unwrap();
        for name in ["pre_deploy", "www_redirect", "dockerfile_target", "tags"] {
            assert!(plain.get(name).is_none(), "{name}");
        }
        let spec: Spec = serde_json::from_str(
            r#"{"pre_deploy":{"command":"./migrate"},"www_redirect":"non-www",
                "dockerfile_target":"runner","tags":["prod","müşteri-1"]}"#,
        )
        .unwrap();
        assert!(spec.validate().is_ok());
        assert_eq!(spec.www_redirect, Some(WwwRedirect::NonWww));
        assert_eq!(spec.pre_deploy.unwrap().timeout_seconds, 300);
        let eleven = serde_json::to_string(&(0..11).map(|n| n.to_string()).collect::<Vec<_>>());
        for bad in [
            r#"{"pre_deploy":{"command":" "}}"#.to_owned(),
            r#"{"pre_deploy":{"command":"x","timeout_seconds":3601}}"#.to_owned(),
            r#"{"strategy":"compose","compose":{},"pre_deploy":{"command":"x"}}"#.to_owned(),
            r#"{"strategy":"compose","compose":{},"www_redirect":"www"}"#.to_owned(),
            r#"{"dockerfile_target":"--push"}"#.to_owned(),
            r#"{"dockerfile_target":"a b"}"#.to_owned(),
            r#"{"dockerfile_target":""}"#.to_owned(),
            r#"{"strategy":"railpack","dockerfile_target":"a"}"#.to_owned(),
            r#"{"publish_directory":"dist","dockerfile_target":"a"}"#.to_owned(),
            r#"{"tags":["a b"]}"#.to_owned(),
            r#"{"tags":["<i>"]}"#.to_owned(),
            r#"{"tags":["a","a"]}"#.to_owned(),
            format!(r#"{{"tags":["{}"]}}"#, "x".repeat(33)),
            format!(r#"{{"tags":{}}}"#, eleven.unwrap()),
        ] {
            let refused =
                serde_json::from_str::<Spec>(&bad).map_or(true, |s| s.validate().is_err());
            assert!(refused, "{bad}");
        }
    }

    #[test]
    fn a_www_redirect_only_joins_two_hosts_of_the_workload() {
        let hosts: Vec<String> =
            ["a.com", "www.a.com", "b.com", "www.c.com", "*.d.com"].map(str::to_owned).into();
        let target = |mode: WwwRedirect, host| mode.target(host, &hosts);
        assert_eq!(target(WwwRedirect::Www, "a.com").as_deref(), Some("www.a.com"));
        assert_eq!(target(WwwRedirect::NonWww, "www.a.com").as_deref(), Some("a.com"));
        for (mode, host) in [
            (WwwRedirect::Www, "www.a.com"),
            (WwwRedirect::NonWww, "a.com"),
            (WwwRedirect::Www, "b.com"),
            (WwwRedirect::NonWww, "www.c.com"),
            (WwwRedirect::Www, "*.d.com"),
        ] {
            assert_eq!(target(mode, host), None, "{host}");
        }
    }

    #[test]
    fn cgroup_parent_is_one_exact_name() {
        let vpn = |port, database| {
            let spec = Spec { vpn_port: Some(port), ..Spec::default() };
            let mut spec = Spec { database, ..spec };
            spec.apply_database();
            spec.validate()
        };
        let database = Some(Database { engine: DatabaseEngine::Postgres, version: "18".into() });
        assert!(vpn(20000, database.clone()).is_ok());
        assert!(vpn(5432, database).is_err() && vpn(20000, None).is_err());
        assert!(serde_json::to_value(Spec::default()).unwrap().get("cgroup_parent").is_none());
        let id = "0123456789abcdef0123456789abcdef";
        let check = |slice: String| {
            Spec { cgroup_parent: Some(slice), ..Spec::default() }.validate().is_ok()
        };
        assert!(check(format!("deployvera-dv{id}.slice")));
        for bad in [
            String::new(),
            "system.slice".into(),
            "deployvera.slice".into(),
            format!("deployvera-dv{}.slice", &id[1..]),
            format!("deployvera-dv{id}0.slice"),
            format!("deployvera-dv{}.slice", id.to_uppercase()),
            format!("deployvera-dv{id}-x.slice"),
            format!("/deployvera-dv{id}.slice"),
            format!("deployvera.slice/deployvera-dv{id}.slice"),
            format!("deployvera-dv{id}.slice\n"),
            format!("deployvera-dv{id}"),
            format!("dv{id}.slice"),
        ] {
            assert!(!check(bad.clone()), "{bad:?}");
        }
    }

    #[test]
    fn post_deploy_is_optional_bounded_and_not_for_compose() {
        let spec: Spec =
            serde_json::from_str(r#"{"post_deploy":{"command":"./migrate"}}"#).unwrap();
        assert_eq!(spec.post_deploy.as_ref().unwrap().timeout_seconds, 300);
        assert!(spec.validate().is_ok());
        assert!(serde_json::to_value(Spec::default()).unwrap().get("post_deploy").is_none());
        for bad in [
            r#"{"post_deploy":{"command":"  "}}"#.to_owned(),
            r#"{"post_deploy":{"command":"x","timeout_seconds":0}}"#.to_owned(),
            r#"{"post_deploy":{"command":"x","timeout_seconds":3601}}"#.to_owned(),
            format!(r#"{{"post_deploy":{{"command":"{}"}}}}"#, "x".repeat(2049)),
            r#"{"strategy":"compose","compose":{},"post_deploy":{"command":"x"}}"#.to_owned(),
        ] {
            let spec: Spec = serde_json::from_str(&bad).unwrap();
            assert!(spec.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn nixpacks_is_read_as_railpack_and_reported_as_such() {
        let spec: Spec = serde_json::from_str(r#"{"strategy":"nixpacks"}"#).unwrap();
        assert_eq!(spec.strategy.as_deref(), Some("railpack"));
        assert!(spec.validate().is_ok());
        assert_eq!(serde_json::to_value(&spec).unwrap()["strategy"], "railpack");
        let kept: Spec = serde_json::from_str(r#"{"strategy":"dockerfile"}"#).unwrap();
        assert_eq!(kept.strategy.as_deref(), Some("dockerfile"));
        let none: Spec = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(none.strategy, None);
    }

    #[test]
    fn health_retries_and_start_period_are_bounded_and_optional() {
        let spec: Spec =
            serde_json::from_str(r#"{"health":{"retries":3,"start_period_secs":20}}"#).unwrap();
        assert_eq!((spec.health.retries, spec.health.start_period_secs), (3, 20));
        assert!(spec.validate().is_ok());
        let old: Spec = serde_json::from_str(r#"{"health":{"path":"/up"}}"#).unwrap();
        assert_eq!((old.health.retries, old.health.start_period_secs), (0, 0));
        for bad in [r#"{"health":{"retries":101}}"#, r#"{"health":{"start_period_secs":601}}"#] {
            assert!(serde_json::from_str::<Spec>(bad).unwrap().validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn build_limits_are_bounded() {
        let build =
            |memory_mb, cpus| Spec { build: BuildLimits { memory_mb, cpus }, ..Spec::default() };
        assert!(build(Some(2048), Some(2.0)).validate().is_ok());
        assert!(build(Some(MIN_BUILD_MEMORY_MB - 1), None).validate().is_err());
        assert!(build(Some(MAX_MEMORY_MB + 1), None).validate().is_err());
        assert!(build(None, Some(0.01)).validate().is_err());
        assert!(build(None, Some(MAX_CPUS + 1.0)).validate().is_err());
        assert!(build(None, Some(f64::NAN)).validate().is_err());
        assert!(serde_json::from_str::<Spec>(r#"{"build":{"ram":1}}"#).is_err());
    }

    const HASH: &str = "$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy";

    #[test]
    fn only_bcrypt_hashes_are_accepted_for_basic_auth() {
        assert!(valid_bcrypt_hash(HASH));
        assert!(valid_bcrypt_hash(&HASH.replace("$2a$", "$2y$")));
        assert!(valid_bcrypt_hash(&HASH.replace("$2a$10$", "$2b$14$")));
        for bad in [
            "",
            "hunter2",
            "$2a$10$short",
            // wrong prefix, cost out of range, bad characters, wrong length
            &HASH.replace("$2a$", "$1a$"),
            &HASH.replace("$2a$", "$2x$"),
            &HASH.replace("$2a$10$", "$2a$03$"),
            &HASH.replace("$2a$10$", "$2a$15$"),
            &HASH.replace("$2a$10$", "$2a$1x$"),
            &format!("{HASH}x"),
            &HASH.replace('N', "!"),
            "{SHA}W6ph5Mm5Pz8GgiULbPgzG37mj9g=",
        ] {
            assert!(!valid_bcrypt_hash(bad), "{bad}");
        }
        let auth = |username: &str, hash: &str| BasicAuth {
            username: username.into(),
            password_hash: hash.into(),
        };
        assert!(auth("admin", HASH).validate().is_ok());
        for user in ["", "a:b", "a b", "a\"b", &"u".repeat(65)] {
            assert!(auth(user, HASH).validate().is_err(), "{user:?}");
        }
        assert!(auth("admin", "plain-password").validate().is_err());
        // The hash never shows up in Debug output.
        assert!(!format!("{:?}", auth("admin", HASH)).contains("N9qo8"));
    }

    #[test]
    fn edge_options_are_part_of_the_spec_and_validated() {
        let json = format!(
            r#"{{"edge":{{"noindex":true,"basic_auth":{{"username":"u","password_hash":"{HASH}"}}}}}}"#
        );
        let spec: Spec = serde_json::from_str(&json).unwrap();
        assert!(spec.edge.noindex && spec.validate().is_ok());
        let plain = r#"{"edge":{"basic_auth":{"username":"u","password_hash":"secret"}}}"#;
        assert!(serde_json::from_str::<Spec>(plain).unwrap().validate().is_err());
        assert!(serde_json::from_str::<Spec>(r#"{"edge":{"password":"x"}}"#).is_err());
        assert!(!Spec::default().edge.noindex && Spec::default().edge.basic_auth.is_none());
    }

    #[test]
    fn compose_workloads_refuse_the_transparent_client_ip_mode() {
        let mut spec = Spec {
            strategy: Some(COMPOSE_STRATEGY.into()),
            compose: Some(serde_json::from_str("{}").unwrap()),
            ..Spec::default()
        };
        assert_eq!(spec.validate(), Ok(()));
        spec.client_ip_mode = ClientIpMode::Transparent;
        assert!(spec.validate().unwrap_err().contains("transparent"));
    }

    #[test]
    fn client_ip_mode_defaults_to_header_and_rejects_other_values() {
        assert_eq!(Spec::default().client_ip_mode, ClientIpMode::Header);
        let spec: Spec = serde_json::from_str(r#"{"client_ip_mode":"transparent"}"#).unwrap();
        assert_eq!(spec.client_ip_mode, ClientIpMode::Transparent);
        assert!(spec.validate().is_ok());
        assert_eq!(serde_json::to_value(&spec).unwrap()["client_ip_mode"], "transparent");
        assert_eq!(
            serde_json::from_str::<Spec>("{}").unwrap().client_ip_mode,
            ClientIpMode::Header
        );
        for bad in [r#"{"client_ip_mode":"proxy_protocol"}"#, r#"{"client_ip_mode":"Header"}"#] {
            assert!(serde_json::from_str::<Spec>(bad).is_err(), "{bad}");
        }
    }
}
