// SPDX-License-Identifier: FSL-1.1-ALv2
//! The transparent hop: for a workload with `spec.client_ip_mode = "transparent"` Caddy does not
//! dial the container but a local HAProxy (host network, `IP_TRANSPARENT`) that connects to the
//! container *from the visitor's address*, so `getpeername` in the container shows the visitor.
//! Design and host steps: docs/prod-install.md, `ops/transparent-ip/`.
//!
//! What this module does, all of it from the route table (nothing a tenant writes reaches it):
//! - signs, per route, the exact set of container addresses the hop may dial (HMAC, below);
//! - renders HAProxy's configuration (one backend per route, fixed servers) and its token map,
//!   and writes both next to HAProxy, which reloads on the change;
//! - reads the host state file written by the root-run `apply.sh` (the policy routing and mangle
//!   rules the return path needs) and refuses to use the hop without it (fail closed);
//! - waits until HAProxy serves the configuration just written, before Caddy is pointed at it.
//!
//! Why Caddy may be trusted for the client address: it is the first hop, and with no
//! `trusted_proxies` configured it deletes the `X-Forwarded-For` the client sent and sets its own
//! (the peer address). The hop reads the last value. For the same reason `ENGINE_TRUSTED_PROXIES`
//! (`trusted.rs`) must stay empty while the hop is used; the edge refuses both together.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Header Caddy sets on the request to the hop (replacing a value of the client).
pub const SIG_HEADER: &str = "X-DV-Hop-Sig";
/// Answered by the hop with the generation of the configuration it runs.
pub const HEALTH_PATH: &str = "/__engine_hop_health";
const MIN_KEY_BYTES: usize = 32;
/// Where HAProxy's container sees the directory the edge writes to.
const MAP_PATH_IN_CONTAINER: &str = "/usr/local/etc/engine-hop/targets.map";
/// Not 19180/19181: the platform's own web IP proxy uses those on the same host.
const DEFAULT_LISTEN: &str = "127.0.0.1:19280";
const DEFAULT_HEALTH_LISTEN: &str = "127.0.0.1:19281";
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
const CONFIRM_STEP: Duration = Duration::from_millis(200);

// --- tokens ------------------------------------------------------------------------------------

/// The secret behind the tokens (`ENGINE_HOP_KEY`). Never printed.
#[derive(Clone)]
pub struct Key(Vec<u8>);

impl Key {
    pub fn from_secret(secret: &str) -> Result<Self, String> {
        let secret = secret.trim();
        if secret.len() < MIN_KEY_BYTES {
            return Err(format!("ENGINE_HOP_KEY must be at least {MIN_KEY_BYTES} characters"));
        }
        Ok(Self(secret.as_bytes().to_vec()))
    }

    fn mac(&self, targets: &[String]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(b"engine-hop|v1|");
        mac.update(targets.join(",").as_bytes());
        mac
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(redacted)")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

/// A canonical target list: sorted, no duplicates (the token does not depend on replica order).
fn canonical(targets: &[String]) -> Vec<String> {
    let mut targets = targets.to_vec();
    targets.sort();
    targets.dedup();
    targets
}

/// Lowercase hex HMAC-SHA256 over the canonical target list.
pub fn token(key: &Key, targets: &[String]) -> String {
    hex(&key.mac(&canonical(targets)).finalize().into_bytes())
}

/// Constant-time check that `presented` is the token of exactly these targets.
pub fn verify(key: &Key, targets: &[String], presented: &str) -> bool {
    unhex(presented).is_some_and(|bytes| key.mac(&canonical(targets)).verify_slice(&bytes).is_ok())
}

// --- host state --------------------------------------------------------------------------------

/// An IPv4 network such as `172.30.0.0/16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subnet {
    base: u32,
    prefix: u8,
}

impl Subnet {
    pub fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = text.split_once('/')?;
        let prefix: u8 = prefix.parse().ok().filter(|prefix| (8..=30).contains(prefix))?;
        let base = u32::from(address.parse::<Ipv4Addr>().ok()?);
        let mask = u32::MAX << (32 - prefix);
        (base & mask == base).then_some(Self { base, prefix })
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::MAX << (32 - self.prefix);
        u32::from(ip) & mask == self.base
    }
}

impl std::fmt::Display for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.base), self.prefix)
    }
}

/// What `apply.sh` found and set up: the `engine` network's subnet and gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub subnet: Subnet,
    pub gateway: Ipv4Addr,
}

/// Parses the state file: `subnet=<cidr>` and `gateway=<ipv4>` lines; anything else is refused.
pub fn parse_state(text: &str) -> Result<State, String> {
    let (mut subnet, mut gateway) = (None, None);
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match line.split_once('=') {
            Some(("subnet", value)) => subnet = Subnet::parse(value),
            Some(("gateway", value)) => gateway = value.parse::<Ipv4Addr>().ok(),
            _ => return Err(format!("unexpected line in the hop state file: {line:?}")),
        }
    }
    match (subnet, gateway) {
        (Some(subnet), Some(gateway)) if subnet.contains(gateway) => Ok(State { subnet, gateway }),
        _ => Err("the hop state file has no usable subnet and gateway".into()),
    }
}

/// `ip:port` of a container on the engine network. Never the gateway (the host), never loopback.
pub fn valid_target(target: &str, state: &State) -> bool {
    let Some((ip, port)) = target.rsplit_once(':') else { return false };
    let Ok(ip) = ip.parse::<Ipv4Addr>() else { return false };
    port.parse::<u16>().is_ok_and(|port| port != 0)
        && port.bytes().all(|b| b.is_ascii_digit())
        && state.subnet.contains(ip)
        && ip != state.gateway
        && !ip.is_loopback()
        && !ip.is_unspecified()
}

// --- groups, rendering -------------------------------------------------------------------------

/// The containers one route may be handed to, with the token that names them to the hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub token: String,
    pub targets: Vec<String>,
}

impl Group {
    /// Backend name in HAProxy's configuration: derived from the token, hex only.
    fn name(&self) -> String {
        format!("g{}", &self.token[..16])
    }
}

/// The group of a route, or `None` when any of its upstreams is not a valid target (a transparent
/// route with a loopback upstream is refused, never served in header mode).
pub fn group(key: &Key, state: &State, upstreams: &[String]) -> Option<Group> {
    let targets = canonical(upstreams);
    (!targets.is_empty() && targets.iter().all(|target| valid_target(target, state)))
        .then(|| Group { token: token(key, &targets), targets })
}

/// The hop as seen by the Caddy renderer.
#[derive(Debug, Clone)]
pub struct Link {
    /// Where Caddy dials the hop, e.g. `127.0.0.1:19280`.
    pub dial: String,
    pub key: Key,
    /// `Some` only while the hop may be used: the host rules are in place and HAProxy runs the
    /// configuration written for this sync. `None`: transparent routes answer 503.
    pub state: Option<State>,
}

impl Link {
    pub fn group_for(&self, upstreams: &[String]) -> Option<Group> {
        group(&self.key, self.state.as_ref()?, upstreams)
    }
}

/// HAProxy configuration and token map for `groups`, and the generation the hop reports once it
/// runs them. Every value that reaches the text is a validated IPv4 address, a port number, hex,
/// or one of the two listen addresses given by the operator (checked as loopback sockets).
pub fn render(
    listen: SocketAddr,
    health: SocketAddr,
    groups: &[Group],
) -> (String, String, String) {
    let mut groups: Vec<&Group> = groups.iter().collect();
    groups.sort_by(|a, b| a.token.cmp(&b.token));
    groups.dedup_by(|a, b| a.token == b.token);

    let mut map = String::new();
    let mut backends = String::new();
    let mut identity = format!("{listen}|{health}");
    for group in &groups {
        let name = group.name();
        let _ = writeln!(map, "{} {name}", group.token);
        let servers: String = group
            .targets
            .iter()
            .enumerate()
            .map(|(n, target)| format!("    server s{n} {target}\n"))
            .collect();
        let _ = write!(
            backends,
            "\nbackend {name}\n    balance roundrobin\n    source 0.0.0.0 usesrc hdr_ip(X-Forwarded-For,-1)\n{servers}\n\
             backend d_{name}\n    balance roundrobin\n{servers}"
        );
        let _ = write!(identity, "|{}={}", group.token, group.targets.join(","));
    }
    let generation = hex(&Sha256::digest(identity.as_bytes()))[..32].to_owned();

    let config = format!(
        "# Written by engine-edge; do not edit. Generation {generation}.\n\
global\n    maxconn 4000\n    # Default is SO_REUSEPORT: another HAProxy could share these ports. A clash must fail instead.\n    noreuseport\n    log stdout format raw local0 notice\n\n\
defaults\n    mode http\n    log global\n    option dontlognull\n    maxconn 4000\n    \
timeout connect 5s\n    timeout client 5m\n    timeout server 5m\n    timeout http-request 30s\n    \
timeout http-keep-alive 60s\n    timeout tunnel 1h\n    \
# A connection is never shared between visitors: its source address is the visitor's.\n    \
http-reuse never\n\n\
frontend health\n    bind {health}\n    \
http-request return status 200 content-type text/plain string \"{generation}\" if {{ path {HEALTH_PATH} }}\n    \
http-request deny\n\n\
frontend hop_in\n    bind {listen}\n    tcp-request connection reject unless {{ src 127.0.0.0/8 }}\n    \
# The visitor is the last X-Forwarded-For value, which Caddy sets itself.\n    \
http-request deny deny_status 400 unless {{ req.hdr_ip(X-Forwarded-For,-1) -m found }}\n    \
http-request deny deny_status 403 unless {{ req.hdr_cnt({SIG_HEADER}) eq 1 }} {{ req.hdr({SIG_HEADER}) -m reg ^[0-9a-f]{{64}}$ }}\n    \
http-request set-var(txn.group) req.hdr({SIG_HEADER}),map({MAP_PATH_IN_CONTAINER},none)\n    \
http-request del-header {SIG_HEADER}\n    \
http-request deny deny_status 403 if {{ var(txn.group) -m str none }}\n    \
http-request set-header X-Real-IP %[req.hdr_ip(X-Forwarded-For,-1)]\n    \
# IPv6 and private visitors cannot be bound as a source: the container sees the host instead.\n    \
acl client_v4 req.hdr_ip(X-Forwarded-For,-1) -m ip 0.0.0.0/0\n    \
acl client_local req.hdr_ip(X-Forwarded-For,-1) -m ip 0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.0.0.0/24 192.168.0.0/16 198.18.0.0/15 224.0.0.0/3\n    \
use_backend d_%[var(txn.group)] if !client_v4 || client_local\n    \
use_backend %[var(txn.group)]\n    \
default_backend refuse\n\n\
backend refuse\n    http-request deny deny_status 503\n{backends}"
    );
    (config, map, generation)
}

// --- running it --------------------------------------------------------------------------------

/// Operator settings (`ENGINE_HOP*`, read once at start-up).
#[derive(Debug, Clone)]
pub struct Settings {
    pub key: Key,
    /// Directory HAProxy reads `haproxy.cfg` and `targets.map` from (mounted read-only there).
    pub dir: PathBuf,
    /// Written by `apply.sh` after it verified the host rules; the edge never trusts an old one.
    pub state_file: PathBuf,
    pub max_state_age: Duration,
    pub listen: SocketAddr,
    pub health: SocketAddr,
    /// How long a sync waits for the hop to run the configuration it was just given.
    pub confirm_timeout: Duration,
}

impl Settings {
    /// `None` unless `ENGINE_HOP=true`.
    pub fn from_env() -> Result<Option<Self>, String> {
        use contract::bind::{Reach, checked_listen};
        if std::env::var("ENGINE_HOP").as_deref() != Ok("true") {
            return Ok(None);
        }
        let get =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let key = std::env::var("ENGINE_HOP_KEY")
            .map_err(|_| "ENGINE_HOP=true needs ENGINE_HOP_KEY (32+ characters)".to_owned())
            .and_then(|secret| Key::from_secret(&secret))?;
        let max_age = get("ENGINE_HOP_STATE_MAX_AGE_SECS", "300")
            .parse::<u64>()
            .ok()
            .filter(|seconds| *seconds > 0)
            .ok_or("ENGINE_HOP_STATE_MAX_AGE_SECS must be a positive number")?;
        Ok(Some(Self {
            key,
            dir: get("ENGINE_HOP_DIR", "/var/lib/engine/hop").into(),
            state_file: get("ENGINE_HOP_STATE", "/run/engine-hop/ready").into(),
            max_state_age: Duration::from_secs(max_age),
            confirm_timeout: CONFIRM_TIMEOUT,
            listen: checked_listen(
                "ENGINE_HOP_LISTEN",
                &get("ENGINE_HOP_LISTEN", DEFAULT_LISTEN),
                Reach::Loopback,
            )?,
            health: checked_listen(
                "ENGINE_HOP_HEALTH_LISTEN",
                &get("ENGINE_HOP_HEALTH_LISTEN", DEFAULT_HEALTH_LISTEN),
                Reach::Loopback,
            )?,
        }))
    }

    /// Reads and checks the state file; an old or unreadable one means the rules may be gone.
    fn read_state(&self) -> Result<State, String> {
        let age = std::fs::metadata(&self.state_file)
            .and_then(|meta| meta.modified())
            .map_err(|error| format!("{}: {error}", self.state_file.display()))?;
        match SystemTime::now().duration_since(age) {
            Ok(age) if age > self.max_state_age => {
                return Err(format!(
                    "the host rules were last verified {} s ago (limit {} s)",
                    age.as_secs(),
                    self.max_state_age.as_secs()
                ));
            }
            _ => {}
        }
        let text = std::fs::read_to_string(&self.state_file)
            .map_err(|error| format!("{}: {error}", self.state_file.display()))?;
        parse_state(&text)
    }

    /// Prepares the hop for one sync. `wanted` holds the upstream lists of the transparent routes.
    /// The returned link is usable only when the host rules are verified and HAProxy runs what was
    /// written for these routes; otherwise `state` is `None` and the reason was logged.
    pub async fn prepare(&self, http: &reqwest::Client, wanted: &[&[String]]) -> Link {
        let mut link = Link { dial: self.listen.to_string(), key: self.key.clone(), state: None };
        if wanted.is_empty() {
            return link;
        }
        let state = match self.read_state() {
            Ok(state) => state,
            Err(reason) => {
                eprintln!("transparent client IP is off: {reason}");
                return link;
            }
        };
        let groups: Vec<Group> =
            wanted.iter().filter_map(|upstreams| group(&self.key, &state, upstreams)).collect();
        let (config, map, generation) = render(self.listen, self.health, &groups);
        if let Err(error) = write_if_changed(&self.dir, "targets.map", &map)
            .and_then(|()| write_if_changed(&self.dir, "haproxy.cfg", &config))
        {
            eprintln!("transparent client IP is off: cannot write the hop files: {error}");
            return link;
        }
        match confirmed(http, self.health, &generation, self.confirm_timeout).await {
            Ok(()) => link.state = Some(state),
            Err(reason) => {
                eprintln!("transparent client IP is off: {reason}");
                // The files are right but the hop did not take them: ask for a reload again (the
                // path unit watches this file), because an unchanged table writes nothing.
                let stamp = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos());
                if let Err(error) =
                    write_if_changed(&self.dir, "reload.trigger", &format!("{stamp}\n"))
                {
                    eprintln!("cannot ask the hop for a reload: {error}");
                }
            }
        }
        link
    }
}

/// Writes `dir/name` (mode 0640) through a rename, and only when the content differs, so an
/// unchanged table does not make HAProxy reload.
fn write_if_changed(dir: &Path, name: &str, content: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let target = dir.join(name);
    if std::fs::read_to_string(&target).is_ok_and(|current| current == content) {
        return Ok(());
    }
    let temporary = dir.join(format!(".{name}.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o640)
        .open(&temporary)
        .map_err(|error| format!("{}: {error}", temporary.display()))?;
    file.write_all(content.as_bytes()).and_then(|()| file.sync_all()).map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, &target).map_err(|error| format!("{}: {error}", target.display()))
}

/// Waits (up to `timeout`, [`CONFIRM_TIMEOUT`] by default) until the hop's health endpoint reports `generation`: then
/// HAProxy has reloaded and knows every token Caddy is about to send.
async fn confirmed(
    http: &reqwest::Client,
    health: SocketAddr,
    generation: &str,
    timeout: Duration,
) -> Result<(), String> {
    let url = format!("http://{health}{HEALTH_PATH}");
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let last = match http.get(&url).timeout(Duration::from_secs(2)).send().await {
            Ok(response) if response.status().is_success() => {
                let body = response.text().await.unwrap_or_default();
                if body.trim() == generation {
                    return Ok(());
                }
                "it still runs an older configuration".to_owned()
            }
            Ok(response) => format!("it answered {}", response.status()),
            Err(error) => error.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("the hop did not load the new configuration in time ({last})"));
        }
        tokio::time::sleep(CONFIRM_STEP).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key::from_secret("0123456789abcdef0123456789abcdef-test-key").unwrap()
    }

    fn state() -> State {
        parse_state("subnet=172.30.0.0/16\ngateway=172.30.0.1\n").unwrap()
    }

    fn ups(list: &[&str]) -> Vec<String> {
        list.iter().map(|target| (*target).to_owned()).collect()
    }

    fn addrs() -> (SocketAddr, SocketAddr) {
        ("127.0.0.1:19280".parse().unwrap(), "127.0.0.1:19281".parse().unwrap())
    }

    #[test]
    fn a_token_names_exactly_one_set_of_targets() {
        let targets = ups(&["172.30.0.5:3000", "172.30.0.6:3000"]);
        let signed = token(&key(), &targets);
        assert_eq!(signed.len(), 64);
        assert!(verify(&key(), &targets, &signed));
        // order and duplicates do not matter
        assert!(verify(
            &key(),
            &ups(&["172.30.0.6:3000", "172.30.0.5:3000", "172.30.0.5:3000"]),
            &signed
        ));
        // another target, another port, a subset, another key: no
        for other in [
            ups(&["172.30.0.7:3000", "172.30.0.6:3000"]),
            ups(&["172.30.0.5:3001", "172.30.0.6:3000"]),
            ups(&["172.30.0.5:3000"]),
        ] {
            assert!(!verify(&key(), &other, &signed), "{other:?}");
        }
        let other_key = Key::from_secret("another-secret-another-secret-another-secret").unwrap();
        assert!(!verify(&other_key, &targets, &signed));
        // garbage and tampering
        let mut flipped = signed.clone();
        flipped.replace_range(0..1, if signed.starts_with('0') { "1" } else { "0" });
        for bad in ["", "zz", &signed[..62], &flipped, &signed.to_uppercase().replace('A', "G")] {
            assert!(!verify(&key(), &targets, bad), "{bad:?}");
        }
    }

    #[test]
    fn the_key_is_long_enough_and_never_printed() {
        assert!(Key::from_secret("short").is_err());
        assert!(Key::from_secret(&" ".repeat(40)).is_err());
        assert_eq!(format!("{:?}", key()), "Key(redacted)");
        let link = Link { dial: "127.0.0.1:1".into(), key: key(), state: None };
        assert!(!format!("{link:?}").contains("0123456789abcdef"));
    }

    #[test]
    fn only_container_addresses_of_the_engine_network_are_targets() {
        let state = state();
        assert!(valid_target("172.30.0.5:3000", &state));
        for bad in [
            "172.30.0.1:3000", // the host (gateway)
            "127.0.0.1:3000",  // loopback
            "10.0.0.5:3000",   // another network
            "172.31.0.5:3000", // outside the subnet
            "172.30.0.5:0",    // no port
            "172.30.0.5:99999",
            "172.30.0.5",
            "172.30.0.5:80 ",
            "172.30.0.5:80\nserver x 1.1.1.1:80",
            "web.internal:80",
            "[fd00::5]:80",
            "172.30.0.05:80",
        ] {
            assert!(!valid_target(bad, &state), "{bad:?}");
        }
        assert!(group(&key(), &state, &ups(&["172.30.0.5:3000", "127.0.0.1:40001"])).is_none());
        assert!(group(&key(), &state, &[]).is_none());
    }

    #[test]
    fn the_state_file_is_strict() {
        assert!(parse_state("subnet=172.30.0.0/16\ngateway=172.30.0.1").is_ok());
        for bad in [
            "",
            "subnet=172.30.0.0/16",
            "subnet=172.30.0.1/16\ngateway=172.30.0.1", // host bits set
            "subnet=172.30.0.0/16\ngateway=10.0.0.1",   // gateway outside
            "subnet=0.0.0.0/0\ngateway=10.0.0.1",
            "subnet=172.30.0.0/16\ngateway=172.30.0.1\nextra=1",
        ] {
            assert!(parse_state(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_configuration_has_one_backend_pair_per_route_and_only_known_targets() {
        let state = state();
        let a = group(&key(), &state, &ups(&["172.30.0.5:3000"])).unwrap();
        let b = group(&key(), &state, &ups(&["172.30.0.6:80", "172.30.0.7:80"])).unwrap();
        let (config, map, generation) =
            render(addrs().0, addrs().1, &[b.clone(), a.clone(), a.clone()]);

        assert_eq!(map.lines().count(), 2, "a duplicate route shares its entry");
        assert!(map.contains(&format!("{} {}\n", a.token, a.name())));
        assert!(map.contains(&format!("{} {}\n", b.token, b.name())));
        for group in [&a, &b] {
            assert!(config.contains(&format!("backend {}\n", group.name())));
            assert!(config.contains(&format!("backend d_{}\n", group.name())));
        }
        // every server line is one of the signed targets
        let servers: Vec<&str> =
            config.lines().filter_map(|line| line.trim().strip_prefix("server ")).collect();
        assert_eq!(
            servers.len(),
            2 * 3,
            "three targets, each in the transparent and direct backend"
        );
        for line in servers {
            let target = line.split_once(' ').unwrap().1;
            assert!(
                valid_target(target, &state) && !target.contains(char::is_whitespace),
                "{line}"
            );
        }
        assert!(!config.contains("0.0.0.0:0"), "no open target");
        assert!(!config.contains("X-DV-Hop-Dst"), "the target never comes from a request header");
        // transparent source only in the transparent backend
        assert_eq!(config.matches("usesrc").count(), 2);
        assert!(config.contains("bind 127.0.0.1:19280") && config.contains("bind 127.0.0.1:19281"));
        assert!(config.contains(&format!("string \"{generation}\"")));
        assert!(config.contains("http-reuse never"));
        assert!(config.contains("\n    noreuseport\n"), "no port shared with another HAProxy");
        assert!(!config.contains("0123456789abcdef"), "the key is nowhere in the files");
    }

    #[test]
    fn the_default_ports_leave_the_platforms_web_ip_proxy_alone() {
        for default in [DEFAULT_LISTEN, DEFAULT_HEALTH_LISTEN] {
            let port = default.parse::<SocketAddr>().unwrap().port();
            assert!(
                ![19180, 19181].contains(&port),
                "{default} is the platform's proxy or health port"
            );
        }
        assert_ne!(DEFAULT_LISTEN, DEFAULT_HEALTH_LISTEN);
    }

    #[test]
    fn rendering_is_deterministic_and_the_generation_follows_the_content() {
        let state = state();
        let a = group(&key(), &state, &ups(&["172.30.0.5:3000"])).unwrap();
        let b = group(&key(), &state, &ups(&["172.30.0.6:3000"])).unwrap();
        let first = render(addrs().0, addrs().1, &[a.clone(), b.clone()]);
        assert_eq!(first, render(addrs().0, addrs().1, &[b.clone(), a.clone()]));
        let other = render(addrs().0, addrs().1, std::slice::from_ref(&a));
        assert_ne!(first.2, other.2);
        let moved = render("127.0.0.1:19190".parse().unwrap(), addrs().1, &[a, b]);
        assert_ne!(first.2, moved.2);
        // no routes: a valid configuration that refuses everything
        let (empty, map, _) = render(addrs().0, addrs().1, &[]);
        assert!(
            map.is_empty() && empty.contains("backend refuse") && !empty.contains("    server s")
        );
    }

    #[test]
    fn files_are_written_atomically_and_only_when_they_change() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        write_if_changed(dir.path(), "targets.map", "a b\n").unwrap();
        let first = std::fs::metadata(dir.path().join("targets.map")).unwrap();
        assert_eq!(first.mode() & 0o777, 0o640);
        write_if_changed(dir.path(), "targets.map", "a b\n").unwrap();
        let second = std::fs::metadata(dir.path().join("targets.map")).unwrap();
        assert_eq!(first.ino(), second.ino(), "unchanged content is not rewritten");
        write_if_changed(dir.path(), "targets.map", "c d\n").unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("targets.map")).unwrap(), "c d\n");
        assert!(!dir.path().join(".targets.map.tmp").exists());
    }

    #[test]
    fn a_missing_or_old_state_file_means_no_hop() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            key: key(),
            dir: dir.path().to_path_buf(),
            state_file: dir.path().join("ready"),
            max_state_age: Duration::from_secs(300),
            listen: addrs().0,
            health: addrs().1,
            confirm_timeout: CONFIRM_TIMEOUT,
        };
        assert!(settings.read_state().is_err(), "missing");
        std::fs::write(&settings.state_file, "subnet=172.30.0.0/16\ngateway=172.30.0.1\n").unwrap();
        assert_eq!(settings.read_state().unwrap(), state());
        let old = Settings { max_state_age: Duration::from_nanos(1), ..settings.clone() };
        std::thread::sleep(Duration::from_millis(5));
        assert!(old.read_state().unwrap_err().contains("last verified"));
    }

    #[tokio::test]
    async fn without_rules_the_link_is_unusable_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            key: key(),
            dir: dir.path().join("hop"),
            state_file: dir.path().join("ready"), // never created
            max_state_age: Duration::from_secs(300),
            listen: addrs().0,
            health: addrs().1,
            confirm_timeout: CONFIRM_TIMEOUT,
        };
        let wanted = ups(&["172.30.0.5:3000"]);
        let link = settings.prepare(&reqwest::Client::new(), &[&wanted]).await;
        assert!(link.state.is_none() && link.group_for(&wanted).is_none());
        assert!(!dir.path().join("hop").exists());
    }

    #[tokio::test]
    async fn the_hop_is_used_only_once_it_reports_the_generation_just_written() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let hop_dir = dir.path().join("hop");
        std::fs::create_dir(&hop_dir).unwrap();
        let ready = dir.path().join("ready");
        std::fs::write(&ready, "subnet=172.30.0.0/16\ngateway=172.30.0.1\n").unwrap();

        // a stand-in for the hop's health frontend, answering whatever generation it is given
        let served = Arc::new(Mutex::new(String::new()));
        let answer = served.clone();
        let app = axum::Router::new().route(
            HEALTH_PATH,
            axum::routing::get(move || {
                let answer = answer.clone();
                async move { answer.lock().unwrap().clone() }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let health = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());

        let settings = Settings {
            key: key(),
            dir: hop_dir.clone(),
            state_file: ready,
            max_state_age: Duration::from_secs(300),
            listen: addrs().0,
            health,
            confirm_timeout: Duration::from_millis(400),
        };
        let wanted = ups(&["172.30.0.5:3000"]);
        let http = reqwest::Client::new();

        // The hop still runs an old configuration: the link is unusable, the files are written
        // and a reload is requested.
        *served.lock().unwrap() = "an-older-generation".into();
        assert!(settings.prepare(&http, &[&wanted]).await.state.is_none());
        let config = std::fs::read_to_string(hop_dir.join("haproxy.cfg")).unwrap();
        let group = group(&key(), &state(), &wanted).unwrap();
        assert!(
            std::fs::read_to_string(hop_dir.join("targets.map")).unwrap().contains(&group.token)
        );
        assert!(hop_dir.join("reload.trigger").exists());

        // Once it reports the generation of the files, the link works and names the route.
        let generation = config
            .lines()
            .next()
            .unwrap()
            .trim_end_matches('.')
            .rsplit(' ')
            .next()
            .unwrap()
            .to_owned();
        *served.lock().unwrap() = generation;
        let link = settings.prepare(&http, &[&wanted]).await;
        assert_eq!(link.state, Some(state()));
        assert_eq!(link.group_for(&wanted), Some(group));

        // No transparent routes: nothing to prepare, and nothing is asked of the hop.
        assert!(settings.prepare(&http, &[]).await.state.is_none());
    }

    /// Not a test: writes a real configuration for `ops/transparent-ip/tests/e2e.sh`
    /// (`cargo test -p edge --lib -- --ignored write_files_for_the_e2e_script`).
    #[test]
    #[ignore]
    fn write_files_for_the_e2e_script() {
        let dir = PathBuf::from(std::env::var("E2E_OUT").expect("E2E_OUT"));
        let target = std::env::var("E2E_TARGET").expect("E2E_TARGET, e.g. 172.30.0.5:8000");
        let state = parse_state(&std::env::var("E2E_STATE").expect("E2E_STATE")).unwrap();
        let key = Key::from_secret("e2e-key-e2e-key-e2e-key-e2e-key-e2e").unwrap();
        let group = group(&key, &state, &[target]).expect("a valid target");
        let (config, map, _) = render(addrs().0, addrs().1, std::slice::from_ref(&group));
        std::fs::write(dir.join("haproxy.cfg"), config).unwrap();
        std::fs::write(dir.join("targets.map"), map).unwrap();
        std::fs::write(dir.join("token"), &group.token).unwrap();
    }
}
