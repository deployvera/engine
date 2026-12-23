// SPDX-License-Identifier: FSL-1.1-ALv2
//! The allowlist for Docker Compose files, and the engine-owned file that comes out of it.
//!
//! The input is the file **after** Compose resolved it (`docker compose config --format json`:
//! interpolation, anchors and merge keys, `extends`, `include`, profiles and `env_file` are
//! already applied), so a field that looked harmless in the YAML cannot turn into something else
//! afterwards. Everything not named here is refused, with the service and the key in the message:
//! keys a later Compose version adds are refused, not missed. Nothing from the repository's own
//! file is run; the output is a new document built from the accepted values plus the engine's own
//! hardening (capabilities, limits, logging, labels, networks).
//!
//! Design reference only (nothing copied): the allowlist idea of backmeupplz/tugport
//! `src/compose.rs` (MIT) and the check catalogue of gotempsh/temps
//! `docs/features/compose-security-policies.md` (Apache-2.0).

use contract::model::{is_engine_image, valid_service_name, within};
use serde_json::{Map, Value, json};

/// Capabilities every service keeps; everything else is dropped.
pub const KEPT_CAPABILITIES: [&str; 6] =
    ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETGID", "SETUID", "NET_BIND_SERVICE"];
/// The network the edge reaches routed services on (the one the engine's other workloads use).
pub const EDGE_NETWORK: &str = "engine";
pub const MAX_SERVICES: usize = 20;
const MAX_SERVICE_MEMORY_MB: u64 = 4096;
const MIN_SERVICE_MEMORY_MB: u64 = 64;
const MAX_SHM_BYTES: u64 = 512 << 20;
const MAX_TMPFS_BYTES: u64 = 256 << 20;
const MAX_ENV_VARS: usize = 512;
const MAX_ENV_VALUE: usize = 64 * 1024;
const MAX_ERRORS: usize = 20;

/// What the policy needs to know about the workload and the checkout.
pub struct Policy<'a> {
    /// Compose project name, `dv-<workload>`; volumes and networks must carry it.
    pub project: &'a str,
    pub workload: &'a str,
    pub release: i64,
    /// Where the sandbox that resolved the file saw the checkout (`/p`).
    pub mount_root: &'a str,
    /// Where the checkout really is on this host (bind mounts and build contexts are rewritten).
    pub checkout: &'a str,
    /// Services with a route: they join the edge network, the others never do.
    pub routed: &'a [String],
    /// The workload's limits, shared by its services.
    pub memory_total_mb: Option<u64>,
    pub cpus_total: Option<f64>,
    /// Memory of a service that asks for none and has no workload limit to share.
    pub default_memory_mb: u64,
    pub pids_limit: i64,
    /// The file is a text stored in the engine: there is no repository, so builds and bind mounts
    /// (whose data would be lost with the release's directory) are refused as well.
    pub stored_text: bool,
}

/// An operator's file, written by the controller at `source` on this host.
pub struct FileMount {
    pub service: String,
    pub target: String,
    pub source: String,
}

/// Mounts the files read-only into their services of an accepted (sanitized) file. The host side
/// is always a path the controller made up; the caller's part is only the path in the container,
/// which `contract::files::check` judged.
pub fn mount_files(file: &mut Value, mounts: &[FileMount]) -> Result<(), String> {
    for mount in mounts {
        let FileMount { service, target, source } = mount;
        let Some(service) = file["services"].get_mut(service).and_then(Value::as_object_mut) else {
            return Err(format!("file {target}: the Compose file has no service {service}"));
        };
        let list = service.entry("volumes").or_insert_with(|| json!([]));
        let list = list.as_array_mut().ok_or("volumes is not a list")?;
        if let Some(other) = list
            .iter()
            .filter_map(|other| other["target"].as_str())
            .find(|other| within(other.trim_end_matches('/'), target))
        {
            return Err(format!("file {target}: the service already mounts {other}"));
        }
        list.push(json!({
            "type": "bind", "source": source, "target": target, "read_only": true,
            "bind": { "create_host_path": false },
        }));
    }
    Ok(())
}

/// A service to build from the repository (the engine builds it, Compose never does).
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceBuild {
    pub service: String,
    /// Build context relative to the checkout (`None`: its root).
    pub context: Option<String>,
    /// Dockerfile relative to the context.
    pub dockerfile: Option<String>,
    pub args: Vec<(String, String)>,
    pub target: Option<String>,
    /// Tag the image gets; the sanitized file refers to it.
    pub image: String,
}

#[derive(Debug)]
pub struct Sanitized {
    /// The engine-owned Compose file (builds are done: services refer to images).
    pub file: Value,
    pub builds: Vec<ServiceBuild>,
    /// Services that pull a registry image: `(service, reference)`.
    pub pulls: Vec<(String, String)>,
}

#[derive(Default)]
struct Errors(Vec<String>);

impl Errors {
    fn add(&mut self, message: String) {
        if self.0.len() < MAX_ERRORS {
            self.0.push(message);
        }
    }
}

/// Image tag of a service built from the repository.
pub fn built_image(workload: &str, service: &str, release: i64) -> String {
    format!("engine/{workload}-{service}:{release}")
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Array(list) => list.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.contains('\0'))
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).filter(|n| n.is_finite() && *n >= 0.0)
}

/// `268435456`, `"268435456"`, `"256m"`, `"1g"`: bytes.
fn bytes(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    let text = value.as_str()?.trim().to_ascii_lowercase();
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit: u64 = match &text[digits.len()..] {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// A path inside the checkout, as the sandbox saw it: relative to the checkout, `None` for its
/// root. Same character rules as every other repository path of the engine, no `.git`.
fn inside(root: &str, path: &str) -> Result<Option<String>, String> {
    let rest = path
        .strip_prefix(root)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .ok_or_else(|| format!("{path:?} is outside the repository"))?;
    builder::clean_relative_path(rest)
}

fn host_path(checkout: &str, relative: Option<&str>) -> String {
    relative.map_or_else(|| checkout.to_owned(), |relative| format!("{checkout}/{relative}"))
}

/// Judges the resolved model and builds the engine's file. All problems are reported together
/// (at most [`MAX_ERRORS`]).
pub fn sanitize(model: &Value, policy: &Policy) -> Result<Sanitized, Vec<String>> {
    let mut errors = Errors::default();
    let Some(root) = model.as_object() else {
        return Err(vec!["the resolved Compose file is not an object".into()]);
    };
    for key in root.keys() {
        match key.as_str() {
            "name" | "services" | "networks" | "volumes" => {}
            key if key.starts_with("x-") => {}
            key => errors.add(format!(
                "{key}: not supported (top level allows services, networks and volumes; \
                 include, secrets, configs and models are refused)"
            )),
        }
    }
    let empty_map = Map::new();
    let services = root.get("services").and_then(Value::as_object).unwrap_or(&empty_map);
    if services.is_empty() {
        errors.add("the Compose file defines no service".into());
    }
    if services.len() > MAX_SERVICES {
        errors.add(format!("at most {MAX_SERVICES} services"));
    }
    for name in services.keys() {
        if !valid_service_name(name) {
            errors.add(format!("service {name:?}: the name is not a lowercase DNS-style name"));
        }
    }
    for route in policy.routed {
        if !services.contains_key(route) {
            errors.add(format!("spec.compose.routes names service {route}, which the file lacks"));
        }
    }
    let user_networks = check_networks(root.get("networks"), policy, &mut errors);
    let volume_keys = check_volumes(root.get("volumes"), policy, &mut errors);

    let mut out_services = Map::new();
    let (mut builds, mut pulls) = (Vec::new(), Vec::new());
    for (name, service) in services {
        let ctx = ServiceCtx {
            name,
            policy,
            siblings: services,
            user_networks: &user_networks,
            volume_keys: &volume_keys,
        };
        if let Some((value, build)) = check_service(&ctx, service, &mut errors) {
            match build {
                Some(build) => builds.push(build),
                None => {
                    if let Some(image) = value["image"].as_str() {
                        pulls.push((name.clone(), image.to_owned()));
                    }
                }
            }
            out_services.insert(name.clone(), value);
        }
    }
    if !errors.0.is_empty() {
        return Err(errors.0);
    }
    let mut networks = Map::new();
    networks.insert(
        "default".into(),
        json!({ "name": format!("{}_default", policy.project), "driver": "bridge" }),
    );
    if !policy.routed.is_empty() {
        networks.insert(EDGE_NETWORK.into(), json!({ "name": EDGE_NETWORK, "external": true }));
    }
    let volumes: Map<String, Value> = volume_keys
        .iter()
        .map(|key| (key.clone(), json!({ "name": format!("{}_{key}", policy.project) })))
        .collect();
    let mut file = Map::new();
    file.insert("name".into(), json!(policy.project));
    file.insert("services".into(), Value::Object(out_services));
    file.insert("networks".into(), Value::Object(networks));
    if !volumes.is_empty() {
        file.insert("volumes".into(), Value::Object(volumes));
    }
    Ok(Sanitized { file: Value::Object(file), builds, pulls })
}

/// User networks are plain bridges; they all become the project's one network.
fn check_networks(networks: Option<&Value>, policy: &Policy, errors: &mut Errors) -> Vec<String> {
    let mut names = Vec::new();
    for (name, net) in networks.and_then(Value::as_object).into_iter().flatten() {
        names.push(name.clone());
        let Some(net) = net.as_object() else { continue };
        for (key, value) in net {
            let fine = match key.as_str() {
                "name" => value.as_str() == Some(&format!("{}_{name}", policy.project)),
                "ipam" => empty(value),
                "driver" => {
                    value.as_str().is_none_or(|driver| driver.is_empty() || driver == "bridge")
                }
                key if key.starts_with("x-") => true,
                _ => false,
            };
            if !fine {
                errors.add(format!(
                    "network {name}: {key} is not allowed (external networks, custom names, \
                     drivers, driver options and address plans are refused)"
                ));
            }
        }
    }
    names
}

/// Named volumes of the project: only `name`, and it must be the project's own.
fn check_volumes(volumes: Option<&Value>, policy: &Policy, errors: &mut Errors) -> Vec<String> {
    let mut keys = Vec::new();
    for (key, volume) in volumes.and_then(Value::as_object).into_iter().flatten() {
        keys.push(key.clone());
        let Some(volume) = volume.as_object() else { continue };
        for (field, value) in volume {
            let fine = match field.as_str() {
                "name" => value.as_str() == Some(&format!("{}_{key}", policy.project)),
                field if field.starts_with("x-") => true,
                _ => false,
            };
            if !fine {
                errors.add(format!(
                    "volume {key}: {field} is not allowed (external volumes, custom names, \
                     drivers, driver options and labels are refused)"
                ));
            }
        }
    }
    keys
}

struct ServiceCtx<'a> {
    name: &'a str,
    policy: &'a Policy<'a>,
    siblings: &'a Map<String, Value>,
    user_networks: &'a [String],
    volume_keys: &'a [String],
}

impl ServiceCtx<'_> {
    fn refuse(&self, errors: &mut Errors, key: &str, why: &str) {
        errors.add(format!("service {}: {key} is not allowed ({why})", self.name));
    }
}

/// Keys the engine sets itself; whatever the file says is dropped.
const OVERRIDDEN: [&str; 6] =
    ["restart", "init", "logging", "pull_policy", "cap_drop", "memswap_limit"];
/// Keys copied as they are once their type is right.
const COPIED: [&str; 12] = [
    "command",
    "entrypoint",
    "working_dir",
    "user",
    "hostname",
    "domainname",
    "tty",
    "stdin_open",
    "read_only",
    "stop_signal",
    "stop_grace_period",
    "platform",
];

fn reason(key: &str) -> &'static str {
    match key {
        "privileged" => "privileged containers reach the host",
        "cap_add" => "extra capabilities reach the host",
        "devices" | "device_cgroup_rules" | "gpus" => "host devices are refused",
        "pid" | "ipc" | "uts" | "userns_mode" | "cgroup" => "host namespaces are refused",
        "network_mode" => "only none and service:<service of this file> are allowed",
        "security_opt" => "only no-new-privileges is allowed",
        "sysctls" => "kernel parameters are refused",
        "cgroup_parent" | "runtime" | "storage_opt" => "host-level settings are refused",
        "container_name" => "container names are global on the host",
        "external_links" | "links" => "links to other containers are refused",
        "extends" | "env_file" | "provider" | "post_start" | "pre_stop" | "use_api_socket" => {
            "host-side features are refused"
        }
        "secrets" | "configs" | "volumes_from" | "extra_hosts" | "dns" | "ulimits" => {
            "not supported yet"
        }
        "ports" => "publishing to the host is refused; route through spec.compose.routes",
        "group_add" | "oom_kill_disable" | "oom_score_adj" | "mac_address" => "not allowed",
        _ => "not on the allowlist",
    }
}

fn check_service(
    ctx: &ServiceCtx,
    service: &Value,
    errors: &mut Errors,
) -> Option<(Value, Option<ServiceBuild>)> {
    let Some(service) = service.as_object() else {
        errors.add(format!("service {}: the definition is not an object", ctx.name));
        return None;
    };
    let before = errors.0.len();
    let mut out = Map::new();
    let mut build_spec = None;
    let mut labels = Map::new();
    let (mut user_mem, mut user_cpus, mut user_pids) = (None, None, None);
    let mut aliases: Vec<Value> = Vec::new();
    let mut network_mode = None;
    let mut tmpfs_mounts: Vec<Value> = Vec::new();
    for (key, value) in service {
        let key = key.as_str();
        if key.starts_with("x-") || OVERRIDDEN.contains(&key) {
            continue;
        }
        if COPIED.contains(&key) {
            check_copied(ctx, key, value, &mut out, errors);
            continue;
        }
        match key {
            "image" => match value.as_str() {
                Some(image) if image_ok(image) => {
                    out.insert("image".into(), value.clone());
                }
                _ => ctx.refuse(
                    errors,
                    key,
                    "a registry image without whitespace; images built \
                    by this engine (engine/...) and local ids are refused",
                ),
            },
            "build" if ctx.policy.stored_text => {
                ctx.refuse(errors, key, "a stored Compose text has no repository: name an image");
            }
            "build" => build_spec = check_build(ctx, value, errors),
            "environment" => {
                if let Some(env) = check_environment(ctx, value, errors) {
                    out.insert(key.into(), env);
                }
            }
            "expose" => match value.as_array() {
                Some(list) if list.iter().all(|port| port.is_string() || port.is_u64()) => {
                    out.insert(key.into(), value.clone());
                }
                _ => ctx.refuse(errors, key, "a list of ports"),
            },
            "healthcheck" => check_healthcheck(ctx, value, &mut out, errors),
            "depends_on" => check_depends(ctx, value, &mut out, errors),
            "volumes" => check_mounts(ctx, value, &mut out, errors),
            "tmpfs" => check_tmpfs(ctx, value, &mut tmpfs_mounts, errors),
            "ports" => check_ports(ctx, value, errors),
            "labels" => check_labels(ctx, value, &mut labels, errors),
            "networks" => check_service_networks(ctx, value, &mut aliases, errors),
            "network_mode" => network_mode = check_network_mode(ctx, value, errors),
            "security_opt" => {
                let fine = value.as_array().is_some_and(|list| {
                    list.iter().all(|opt| {
                        matches!(
                            opt.as_str(),
                            Some(
                                "no-new-privileges"
                                    | "no-new-privileges:true"
                                    | "no-new-privileges=true"
                            )
                        )
                    })
                });
                if !fine {
                    ctx.refuse(errors, key, reason(key));
                }
            }
            "privileged"
            | "cap_add"
            | "devices"
            | "device_cgroup_rules"
            | "gpus"
            | "pid"
            | "uts"
            | "userns_mode"
            | "sysctls"
            | "cgroup_parent"
            | "runtime"
            | "storage_opt"
            | "container_name"
            | "external_links"
            | "links"
            | "extends"
            | "env_file"
            | "provider"
            | "post_start"
            | "pre_stop"
            | "use_api_socket"
            | "secrets"
            | "configs"
            | "volumes_from"
            | "extra_hosts"
            | "dns"
            | "ulimits"
            | "group_add"
            | "oom_kill_disable"
            | "oom_score_adj"
            | "mac_address"
                if empty(value) => {}
            "ipc" | "cgroup" if matches!(value.as_str(), Some("private" | "shareable" | "")) => {}
            "mem_limit" => user_mem = bytes(value),
            "mem_reservation" | "shm_size" | "cpu_shares" => {
                let limit = if key == "shm_size" { MAX_SHM_BYTES } else { u64::MAX };
                match bytes(value).or_else(|| value.as_u64()).filter(|n| *n <= limit) {
                    Some(_) => {
                        out.insert(key.into(), value.clone());
                    }
                    None => ctx.refuse(errors, key, "a number within the allowed size"),
                }
            }
            "cpus" => user_cpus = number(value),
            "pids_limit" => user_pids = value.as_i64(),
            "scale" => {
                if value.as_u64() != Some(1) {
                    ctx.refuse(errors, key, "one copy per service");
                }
            }
            "deploy" => check_deploy(ctx, value, &mut user_mem, &mut user_cpus, errors),
            _ => ctx.refuse(errors, key, reason(key)),
        }
    }
    let is_build = build_spec.is_some();
    if !is_build && !out.contains_key("image") {
        ctx.refuse(errors, "image", "a service needs an image or a build");
    }
    if errors.0.len() > before {
        return None;
    }
    if !tmpfs_mounts.is_empty() {
        let mounts = out.entry("volumes").or_insert_with(|| json!([]));
        mounts.as_array_mut().expect("volumes is a list").extend(tmpfs_mounts);
    }
    let policy = ctx.policy;
    let routed = policy.routed.iter().any(|route| route == ctx.name);
    if routed && network_mode.is_some() {
        ctx.refuse(errors, "network_mode", "a routed service must join the project network");
        return None;
    }
    let build = build_spec.map(|spec| {
        let image = built_image(policy.workload, ctx.name, policy.release);
        out.insert("image".into(), json!(image));
        ServiceBuild { service: ctx.name.to_owned(), image, ..spec }
    });
    inject(ctx, &mut out, labels, (user_mem, user_cpus, user_pids));
    match network_mode {
        Some(mode) => {
            out.insert("network_mode".into(), json!(mode));
        }
        None => {
            let mut nets = Map::new();
            nets.insert(
                "default".into(),
                if aliases.is_empty() { Value::Null } else { json!({ "aliases": aliases }) },
            );
            if routed {
                nets.insert(EDGE_NETWORK.into(), Value::Null);
            }
            out.insert("networks".into(), Value::Object(nets));
        }
    }
    Some((Value::Object(out), build))
}

fn image_ok(image: &str) -> bool {
    !image.is_empty()
        && image.len() <= 256
        && !image.contains(char::is_whitespace)
        && !is_engine_image(image)
}

fn check_copied(
    ctx: &ServiceCtx,
    key: &str,
    value: &Value,
    out: &mut Map<String, Value>,
    errors: &mut Errors,
) {
    let fine = match key {
        "command" | "entrypoint" => {
            value.is_null()
                || text(value).is_some()
                || value.as_array().is_some_and(|list| list.iter().all(|part| text(part).is_some()))
        }
        "tty" | "stdin_open" | "read_only" => value.is_boolean(),
        _ => value.is_null() || text(value).is_some(),
    };
    if !fine {
        ctx.refuse(errors, key, "unexpected value type");
    } else if !value.is_null() {
        out.insert(key.into(), value.clone());
    }
}

fn check_environment(ctx: &ServiceCtx, value: &Value, errors: &mut Errors) -> Option<Value> {
    let Some(env) = value.as_object().filter(|env| env.len() <= MAX_ENV_VARS) else {
        ctx.refuse(errors, "environment", "a map of at most 512 variables");
        return None;
    };
    let mut out = Map::new();
    for (name, value) in env {
        let value = match value {
            Value::String(text) => text.clone(),
            Value::Number(_) | Value::Bool(_) => value.to_string(),
            _ => continue, // null: not set
        };
        if name.is_empty()
            || name.contains(['=', '\0'])
            || value.len() > MAX_ENV_VALUE
            || value.contains('\0')
        {
            ctx.refuse(errors, "environment", "a variable name or value is not valid");
            return None;
        }
        out.insert(name.clone(), Value::String(value));
    }
    Some(Value::Object(out))
}

fn check_healthcheck(
    ctx: &ServiceCtx,
    value: &Value,
    out: &mut Map<String, Value>,
    errors: &mut Errors,
) {
    let Some(check) = value.as_object() else {
        return ctx.refuse(errors, "healthcheck", "an object");
    };
    const KEYS: [&str; 7] =
        ["test", "interval", "timeout", "retries", "start_period", "start_interval", "disable"];
    if let Some(bad) = check.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return ctx.refuse(errors, &format!("healthcheck.{bad}"), "not on the allowlist");
    }
    out.insert("healthcheck".into(), value.clone());
}

fn check_depends(
    ctx: &ServiceCtx,
    value: &Value,
    out: &mut Map<String, Value>,
    errors: &mut Errors,
) {
    let Some(deps) = value.as_object() else {
        return ctx.refuse(errors, "depends_on", "an object");
    };
    for (dep, options) in deps {
        if !ctx.siblings.contains_key(dep) {
            return ctx.refuse(
                errors,
                "depends_on",
                &format!("{dep} is not a service of this file"),
            );
        }
        let fine = options.as_object().is_none_or(|options| {
            options.iter().all(|(key, value)| match key.as_str() {
                "condition" => matches!(
                    value.as_str(),
                    Some("service_started" | "service_healthy" | "service_completed_successfully")
                ),
                "required" | "restart" => value.is_boolean(),
                _ => false,
            })
        });
        if !fine {
            return ctx.refuse(errors, "depends_on", "unsupported condition or option");
        }
    }
    out.insert("depends_on".into(), value.clone());
}

/// Bind mounts only inside the checkout; named volumes only of the project; tmpfs with a size cap.
fn check_mounts(
    ctx: &ServiceCtx,
    value: &Value,
    out: &mut Map<String, Value>,
    errors: &mut Errors,
) {
    let Some(list) = value.as_array() else {
        return ctx.refuse(errors, "volumes", "a list");
    };
    let mut mounts = Vec::new();
    for mount in list {
        match check_mount(ctx, mount) {
            Ok(mount) => mounts.push(mount),
            Err(why) => ctx.refuse(errors, "volumes", &why),
        }
    }
    out.insert("volumes".into(), Value::Array(mounts));
}

fn check_mount(ctx: &ServiceCtx, mount: &Value) -> Result<Value, String> {
    let object = mount.as_object().ok_or("every mount must be in long form")?;
    let target = object.get("target").and_then(Value::as_str).filter(|t| t.starts_with('/'));
    let target = target.ok_or("a mount needs an absolute target")?;
    let kind = object.get("type").and_then(Value::as_str).unwrap_or_default();
    let allowed: &[&str] = match kind {
        "bind" => &["type", "source", "target", "read_only", "bind"],
        "volume" => &["type", "source", "target", "read_only", "volume"],
        "tmpfs" => &["type", "target", "read_only", "tmpfs"],
        other => return Err(format!("a {other:?} mount is refused")),
    };
    if let Some(bad) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("mount option {bad} is refused"));
    }
    let mut out = object.clone();
    let sub = |name: &str, fine: &[&str]| -> Result<(), String> {
        let bad = object
            .get(name)
            .and_then(Value::as_object)
            .and_then(|sub| sub.keys().find(|key| !fine.contains(&key.as_str())));
        bad.map_or(Ok(()), |bad| Err(format!("{name} option {bad} is refused")))
    };
    let source = object.get("source").and_then(Value::as_str);
    match kind {
        "bind" if ctx.policy.stored_text => {
            return Err("a stored Compose text has no repository to mount from: use a named \
                        volume, or a file of the workload"
                .into());
        }
        "bind" => {
            sub("bind", &["create_host_path"])?;
            let relative = inside(ctx.policy.mount_root, source.unwrap_or_default())
                .map_err(|why| format!("bind mounts stay inside the repository: {why}"))?;
            out.insert("source".into(), json!(host_path(ctx.policy.checkout, relative.as_deref())));
        }
        "volume" => {
            sub("volume", &["nocopy"])?;
            if let Some(source) = source
                && !ctx.volume_keys.iter().any(|key| key == source)
            {
                return Err(format!("volume {source} is not declared by this file"));
            }
        }
        _ => {
            sub("tmpfs", &["size", "mode"])?;
            let size = object.get("tmpfs").and_then(|options| options["size"].as_u64());
            if size.is_some_and(|size| size > MAX_TMPFS_BYTES) {
                return Err("tmpfs size is capped at 256 MiB".into());
            }
        }
    }
    out.insert("target".into(), json!(target));
    Ok(Value::Object(out))
}

fn check_tmpfs(ctx: &ServiceCtx, value: &Value, out: &mut Vec<Value>, errors: &mut Errors) {
    let paths = match value {
        Value::String(path) => vec![path.as_str()],
        Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    if paths.is_empty() || !paths.iter().all(|path| path.starts_with('/') && !path.contains(':')) {
        return ctx.refuse(errors, "tmpfs", "absolute paths without options");
    }
    out.extend(paths.into_iter().map(
        |path| json!({ "type": "tmpfs", "target": path, "tmpfs": { "size": MAX_TMPFS_BYTES } }),
    ));
}

/// Published ports are refused; a port that only names the container's own side is dropped.
fn check_ports(ctx: &ServiceCtx, value: &Value, errors: &mut Errors) {
    let published = value.as_array().is_none_or(|list| {
        list.iter().any(|port| port.get("published").is_some() || port.get("host_ip").is_some())
    });
    if published {
        ctx.refuse(errors, "ports", reason("ports"));
    }
}

fn check_labels(
    ctx: &ServiceCtx,
    value: &Value,
    out: &mut Map<String, Value>,
    errors: &mut Errors,
) {
    let Some(labels) = value.as_object() else {
        return ctx.refuse(errors, "labels", "a map");
    };
    for (key, value) in labels {
        let lower = key.to_ascii_lowercase();
        if lower.starts_with("com.docker.compose.") || lower.starts_with("engine.") {
            return ctx.refuse(errors, "labels", &format!("{key} is reserved for the engine"));
        }
        if let Some(value) = value.as_str() {
            out.insert(key.clone(), json!(value));
        }
    }
}

fn check_service_networks(
    ctx: &ServiceCtx,
    value: &Value,
    aliases: &mut Vec<Value>,
    errors: &mut Errors,
) {
    let Some(nets) = value.as_object() else {
        return ctx.refuse(errors, "networks", "a map");
    };
    for (net, options) in nets {
        if net != "default" && !ctx.user_networks.contains(net) {
            return ctx.refuse(errors, "networks", &format!("{net} is not a network of this file"));
        }
        let Some(options) = options.as_object() else { continue };
        for (key, value) in options {
            match (key.as_str(), value.as_array()) {
                ("aliases", Some(list))
                    if list.iter().all(|alias| alias.as_str().is_some_and(valid_service_name)) =>
                {
                    aliases.extend(list.iter().cloned());
                }
                _ => return ctx.refuse(errors, &format!("networks.{net}.{key}"), "not allowed"),
            }
        }
    }
}

/// `none`, or the network of another service of this file. Returns the accepted value.
fn check_network_mode(ctx: &ServiceCtx, value: &Value, errors: &mut Errors) -> Option<String> {
    match value.as_str() {
        Some("none") => Some("none".into()),
        Some(mode)
            if mode
                .strip_prefix("service:")
                .is_some_and(|other| other != ctx.name && ctx.siblings.contains_key(other)) =>
        {
            Some(mode.to_owned())
        }
        _ => {
            ctx.refuse(errors, "network_mode", reason("network_mode"));
            None
        }
    }
}

fn check_deploy(
    ctx: &ServiceCtx,
    value: &Value,
    memory: &mut Option<u64>,
    cpus: &mut Option<f64>,
    errors: &mut Errors,
) {
    let Some(deploy) = value.as_object() else {
        return ctx.refuse(errors, "deploy", "an object");
    };
    for (key, value) in deploy {
        let fine = match key.as_str() {
            "placement" => {
                empty(value)
                    || value.get("constraints").is_none() && value.get("preferences").is_none()
            }
            "replicas" => value.as_u64().is_none_or(|n| n == 1),
            "mode" => value.as_str().is_none_or(|mode| mode == "replicated"),
            "resources" => {
                let section =
                    |name: &str, memory: &mut Option<u64>, cpus: &mut Option<f64>| -> bool {
                        let Some(section) = value.get(name).and_then(Value::as_object) else {
                            return true;
                        };
                        section.iter().all(|(key, value)| match key.as_str() {
                            "memory" if name == "limits" => {
                                *memory = bytes(value);
                                memory.is_some()
                            }
                            "cpus" if name == "limits" => {
                                *cpus = number(value);
                                cpus.is_some()
                            }
                            "memory" | "cpus" => true,
                            _ => false, // devices, pids, generic resources
                        })
                    };
                value.as_object().is_some_and(|resources| {
                    resources.keys().all(|key| key == "limits" || key == "reservations")
                }) && section("limits", memory, cpus)
                    && section("reservations", memory, cpus)
            }
            _ => false,
        };
        if !fine {
            ctx.refuse(
                errors,
                &format!("deploy.{key}"),
                "only limits and reservations of cpus and memory are allowed",
            );
        }
    }
}

/// Context, Dockerfile, args and target only; the context stays inside the checkout.
fn check_build(ctx: &ServiceCtx, value: &Value, errors: &mut Errors) -> Option<ServiceBuild> {
    let object = value.as_object()?;
    let fail = |errors: &mut Errors, key: &str, why: &str| -> Option<ServiceBuild> {
        ctx.refuse(errors, &format!("build.{key}"), why);
        None
    };
    let mut build = ServiceBuild {
        service: ctx.name.to_owned(),
        context: None,
        dockerfile: None,
        args: Vec::new(),
        target: None,
        image: String::new(),
    };
    for (key, value) in object {
        match key.as_str() {
            "context" => match inside(ctx.policy.mount_root, value.as_str().unwrap_or_default()) {
                Ok(relative) => build.context = relative,
                Err(why) => {
                    return fail(
                        errors,
                        key,
                        &format!("a build context stays inside the repository ({why})"),
                    );
                }
            },
            "dockerfile" => match value
                .as_str()
                .filter(|path| !path.starts_with('/'))
                .map(builder::clean_relative_path)
            {
                Some(Ok(Some(path))) => build.dockerfile = Some(path),
                _ => return fail(errors, key, "a relative path inside the context"),
            },
            "target" => match text(value) {
                Some(target)
                    if target.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) =>
                {
                    build.target = Some(target.to_owned());
                }
                _ => return fail(errors, key, "a stage name"),
            },
            "args" => match value.as_object() {
                Some(args) => {
                    for (name, value) in args {
                        let value = match value {
                            Value::String(text) => text.clone(),
                            Value::Number(_) | Value::Bool(_) => value.to_string(),
                            _ => continue,
                        };
                        build.args.push((name.clone(), value));
                    }
                }
                None => return fail(errors, key, "a map"),
            },
            "network" if matches!(value.as_str(), Some("none" | "default")) => {}
            other => {
                return fail(
                    errors,
                    other,
                    "only context, dockerfile, args and target are allowed",
                );
            }
        }
    }
    Some(build)
}

#[cfg(test)]
mod tests;

/// The engine's own settings, last so that nothing the file said can override them.
fn inject(
    ctx: &ServiceCtx,
    out: &mut Map<String, Value>,
    mut labels: Map<String, Value>,
    (user_mem, user_cpus, user_pids): (Option<u64>, Option<f64>, Option<i64>),
) {
    let policy = ctx.policy;
    let share = |total: u64| (total / ctx.siblings.len().max(1) as u64).max(MIN_SERVICE_MEMORY_MB);
    let cap = policy.memory_total_mb.unwrap_or(MAX_SERVICE_MEMORY_MB);
    let default = policy.memory_total_mb.map_or(policy.default_memory_mb, share);
    let wanted_mb =
        user_mem.map_or(default, |bytes| bytes.div_ceil(1 << 20).max(MIN_SERVICE_MEMORY_MB));
    let memory = wanted_mb.min(cap) << 20;
    out.insert("mem_limit".into(), json!(memory));
    out.insert("memswap_limit".into(), json!(memory));
    let cpus = match (user_cpus, policy.cpus_total) {
        (Some(wanted), Some(total)) => Some(wanted.min(total)),
        (None, Some(total)) => Some(total),
        (wanted, None) => wanted,
    };
    if let Some(cpus) = cpus.filter(|cpus| *cpus > 0.0) {
        out.insert("cpus".into(), json!(cpus.min(contract::model::MAX_CPUS)));
    }
    out.insert(
        "pids_limit".into(),
        json!(user_pids.filter(|n| *n > 0).map_or(policy.pids_limit, |n| n.min(policy.pids_limit))),
    );
    out.insert("cap_drop".into(), json!(["ALL"]));
    out.insert("cap_add".into(), json!(KEPT_CAPABILITIES));
    out.insert("security_opt".into(), json!(["no-new-privileges:true"]));
    out.insert("init".into(), json!(true));
    out.insert("restart".into(), json!("unless-stopped"));
    out.insert(
        "logging".into(),
        json!({ "driver": "json-file", "options": { "max-size": "10m", "max-file": "3" } }),
    );
    labels.insert("engine.compose".into(), json!("true"));
    labels.insert(contract::LABEL_WORKLOAD.into(), json!(policy.workload));
    labels.insert(contract::LABEL_RELEASE.into(), json!(policy.release.to_string()));
    out.insert("labels".into(), Value::Object(labels));
}
