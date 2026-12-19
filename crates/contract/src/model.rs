// SPDX-License-Identifier: AGPL-3.0-only
//! Typed views of the desired tables and of the JSON documents stored in them.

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
}

impl Default for Health {
    fn default() -> Self {
        Self { path: "/".into(), timeout_seconds: 60, interval_ms: 1000 }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub memory_mb: Option<u64>,
    pub cpus: Option<f64>,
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
    /// `dockerfile` or `railpack`; unset picks by looking for a Dockerfile.
    pub strategy: Option<String>,
    /// Run with a read-only root file system and a small in-memory `/tmp`. Off by default because
    /// many applications write next to their code.
    pub read_only: bool,
    /// User (and group) the container runs as, `uid` or `uid:gid`. Unset keeps the image's user.
    pub user: Option<String>,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            health: Health::default(),
            limits: Limits::default(),
            drain_seconds: 5,
            strategy: None,
            read_only: false,
            user: None,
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

impl Spec {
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
        if self.limits.memory_mb.is_some_and(|mb| !(16..=1_048_576).contains(&mb)) {
            return Err("limits.memory_mb must be between 16 and 1048576".into());
        }
        if self.limits.cpus.is_some_and(|cpus| !(0.01..=256.0).contains(&cpus)) {
            return Err("limits.cpus must be between 0.01 and 256".into());
        }
        if self.drain_seconds > 300 {
            return Err("drain_seconds must be at most 300".into());
        }
        if self.strategy.as_deref().is_some_and(|s| s != "dockerfile" && s != "railpack") {
            return Err("strategy must be dockerfile or railpack".into());
        }
        if self.user.as_deref().is_some_and(|user| !valid_user(user)) {
            return Err("user must be a numeric uid or uid:gid".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Workload {
    pub id: String,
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
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Release {
    pub id: i64,
    pub workload_id: String,
    pub status: String,
    pub source_ref: Option<String>,
    pub image: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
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

/// Plain DNS names, optionally with a leading `*.` wildcard label.
pub fn valid_host(host: &str) -> bool {
    let name = host.strip_prefix("*.").unwrap_or(host);
    !name.is_empty()
        && host.len() <= 253
        && !name.starts_with(['.', '-'])
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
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
        let unknown = Spec { strategy: Some("nixpacks".into()), ..Spec::default() };
        assert!(unknown.validate().is_err());
    }

    #[test]
    fn source_round_trips_with_the_ref_field_name() {
        let json = r#"{"kind":"git","url":"https://example.com/a.git","ref":"main"}"#;
        let source: Source = serde_json::from_str(json).unwrap();
        assert_eq!(
            source,
            Source::Git { url: "https://example.com/a.git".into(), git_ref: Some("main".into()) }
        );
        assert_eq!(serde_json::to_value(&source).unwrap()["ref"], "main");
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
}
