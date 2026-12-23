// SPDX-License-Identifier: FSL-1.1-ALv2
//! What a tenant-chosen repository must not be able to reach or read through the host-side
//! build tools (docs/security-review.md, findings 4, 7 and 8).
//!
//! - [`checked_addresses`]: `git clone` of a tenant-chosen URL runs on the host network. The host name is
//!   resolved here, refused when any address is loopback, private, link-local (cloud metadata),
//!   shared (CGNAT, which includes the tailnet) or otherwise reserved, and the checked addresses
//!   are handed to git (`http.curloptResolve`) so a second DNS answer cannot change them.
//! - [`refuse_escaping_symlinks`]: `railpack prepare` and the Dockerfile lookup read the cloned tree
//!   on the host; a symlink to a host path would make them read it (and a parse error could print
//!   it into the release log).
//! - [`host_sensitive`]: build variable names that change how a host process behaves.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Entries of a source tree walked for symlinks; a tree with more is refused (a repository that
/// large is not a customer's app, and the walk must stay bounded).
const MAX_TREE_ENTRIES: usize = 200_000;

/// An address a clone must never connect to.
pub fn blocked(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => blocked_v4(v4),
            None => blocked_v6(v6),
        },
    }
}

fn blocked_v4(a: Ipv4Addr) -> bool {
    let [o0, o1, o2, _] = a.octets();
    a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_unspecified()
        || a.is_broadcast()
        || a.is_multicast()
        || o0 == 0 // "this network"
        || (o0 == 100 && (64..=127).contains(&o1)) // shared address space, the tailnet among it
        || (o0 == 192 && o1 == 0 && o2 == 0) // IETF protocol assignments
        || (o0 == 192 && o1 == 0 && o2 == 2) // documentation
        || (o0 == 198 && (o1 == 18 || o1 == 19)) // benchmarking
        || (o0 == 198 && o1 == 51 && o2 == 100) // documentation
        || (o0 == 203 && o1 == 0 && o2 == 113) // documentation
        || o0 >= 240 // reserved
}

fn blocked_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    a.is_loopback()
        || a.is_unspecified()
        || a.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // unique local
        || (s[0] & 0xffc0) == 0xfe80 // link local
        || (s[0] & 0xffc0) == 0xfec0 // site local (deprecated)
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0]) // NAT64: the IPv4 inside
            && blocked_v4(Ipv4Addr::new(
                (s[6] >> 8) as u8,
                s[6] as u8,
                (s[7] >> 8) as u8,
                s[7] as u8,
            ))
}

/// Host and port of a repository URL (`https`, `http` or `ssh`), or `None` when the host is
/// written in a way this code would read differently from git and curl.
pub fn host_and_port(url: &str) -> Option<(String, u16)> {
    if url.contains('\\') {
        return None; // some parsers read it as a slash, ours as part of the host
    }
    let (scheme, rest) = url.split_once("://")?;
    let default = match scheme {
        "https" => 443,
        "http" => 80,
        "ssh" => 22,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return None,
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(port) => port.parse::<u16>().ok().filter(|port| *port != 0)?,
        None => default,
    };
    let plain = host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c));
    if host.is_empty() || !plain || host.starts_with('.') || host.starts_with('-') {
        return None;
    }
    if !authority.starts_with('[') && numeric_looking(host) && host.parse::<Ipv4Addr>().is_err() {
        return None; // `2130706433`, `0x7f.1`, `127.1`: curl reads these as addresses
    }
    Some((host.to_owned(), port))
}

/// Every label is a decimal or `0x` hexadecimal number: curl and getaddrinfo take such a name for
/// an IPv4 address in a form `Ipv4Addr` does not accept.
fn numeric_looking(host: &str) -> bool {
    host.split('.').all(|label| {
        !label.is_empty()
            && match label.strip_prefix("0x").or_else(|| label.strip_prefix("0X")) {
                Some(hex) => hex.chars().all(|c| c.is_ascii_hexdigit()),
                None => label.chars().all(|c| c.is_ascii_digit()),
            }
    })
}

/// Resolves the repository host and refuses private and reserved addresses. Empty with
/// `allow_local` (tests and local trials) and for `file://`: nothing is checked then.
pub async fn checked_addresses(url: &str, allow_local: bool) -> Result<Vec<IpAddr>, String> {
    if allow_local || url.starts_with("file://") {
        return Ok(Vec::new());
    }
    let Some((host, port)) = host_and_port(url) else {
        return Err("the repository host is not written in a form that can be checked".into());
    };
    let found =
        tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((host.as_str(), port)))
            .await
            .map_err(|_| "the repository host did not resolve in time".to_owned())?
            .map_err(|_| "the repository host does not resolve".to_owned())?;
    let mut addresses: Vec<IpAddr> = found.map(|socket| socket.ip()).collect();
    addresses.sort();
    addresses.dedup();
    if addresses.is_empty() {
        return Err("the repository host does not resolve".into());
    }
    if addresses.iter().any(|address| blocked(*address)) {
        return Err("the repository host is on a private or reserved address".into());
    }
    Ok(addresses)
}

/// The git options that pin an http(s) connection to `addresses` ([`checked_addresses`]); ssh is
/// pinned by its own configuration.
pub fn clone_pins(url: &str, addresses: &[IpAddr]) -> Vec<String> {
    let Some((host, port)) = host_and_port(url).filter(|_| !addresses.is_empty()) else {
        return Vec::new();
    };
    let list: Vec<String> = addresses
        .iter()
        .map(|address| match address {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        })
        .collect();
    vec!["-c".into(), format!("http.curloptResolve={host}:{port}:{}", list.join(","))]
}

/// Refuses a source tree with a symbolic link that leaves the tree (an absolute target, or `..`
/// above the root). The links are not followed here; `.git` is skipped.
pub fn refuse_escaping_symlinks(root: &Path) -> Result<(), String> {
    let mut pending: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).map_err(|error| format!("reading the source: {error}"))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("reading the source: {error}"))?;
            seen += 1;
            if seen > MAX_TREE_ENTRIES {
                return Err("the source tree has too many files".into());
            }
            let path = entry.path();
            let kind = entry.file_type().map_err(|error| format!("reading the source: {error}"))?;
            if kind.is_symlink() {
                let target = std::fs::read_link(&path)
                    .map_err(|error| format!("reading the source: {error}"))?;
                let inside =
                    path.parent().unwrap_or(root).strip_prefix(root).unwrap_or(Path::new(""));
                if !stays_inside(inside, &target) {
                    let shown = path.strip_prefix(root).unwrap_or(&path).display();
                    return Err(format!(
                        "{shown} is a symbolic link that points outside the source"
                    ));
                }
            } else if kind.is_dir() && entry.file_name() != ".git" {
                pending.push(path);
            }
        }
    }
    Ok(())
}

/// The real path of `relative` under `root`, which must exist and be a directory (`file`: a file).
/// Links are resolved, and the result must still be under the real `root`: a link that leaves the
/// tree is refused here whatever the earlier walk saw.
pub fn resolve_inside(root: &Path, relative: &str, file: bool) -> Result<PathBuf, String> {
    let real_root = root.canonicalize().map_err(|error| format!("reading the source: {error}"))?;
    let found = real_root
        .join(relative)
        .canonicalize()
        .map_err(|_| format!("{relative} does not exist in the repository"))?;
    if !found.starts_with(&real_root) {
        return Err(format!("{relative} resolves to a path outside the repository"));
    }
    match (file, found.is_file(), found.is_dir()) {
        (true, true, _) | (false, _, true) => Ok(found),
        (true, ..) => Err(format!("{relative} is not a file")),
        (false, ..) => Err(format!("{relative} is not a directory")),
    }
}

/// Whether a link at `dir` (relative to the root) with this target stays under the root, judged
/// by the path alone. Only leading `..` are allowed: a `..` after a name is read differently once
/// that name is itself a link (`a/l/..` with `a/l -> ../..` leaves the tree although the path
/// looks like `a`), so such a target is refused. shortcut: `a/../b` style links are refused too;
/// they are rare in a repository, loosen only with a walk that resolves links.
fn stays_inside(dir: &Path, target: &Path) -> bool {
    let mut depth = dir.components().count() as i64;
    let mut named = false;
    for part in target.components() {
        match part {
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if named || depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// A build variable whose name changes how a host process behaves: the dynamic loader, TLS, proxy,
/// Docker, git, ssh and Go runtime settings, the search path and shell start-up files. Such a name
/// may still be a build secret; only its value is kept out of the host-side `railpack prepare`.
pub fn host_sensitive(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const PREFIXES: [&str; 13] = [
        "LD_",
        "DYLD_",
        "GIT_",
        "SSH_",
        "DOCKER_",
        "CURL_",
        "SSL_",
        "XDG_",
        "MALLOC_",
        "GLIBC_",
        "LC_",
        "BUILDKIT_",
        "BUILDX_",
    ];
    const NAMES: [&str; 31] = [
        "PATH",
        "HOME",
        "LANG",
        "TZ",
        "TZDIR",
        "TMPDIR",
        "BASH_ENV",
        "ENV",
        "IFS",
        "SHELL",
        "PWD",
        "USER",
        "LOGNAME",
        "HOSTALIASES",
        "RES_OPTIONS",
        "LOCALDOMAIN",
        "NLSPATH",
        "GODEBUG",
        "GOFLAGS",
        "GOGC",
        "GOMAXPROCS",
        "GOMEMLIMIT",
        "GOPATH",
        "GOPROXY",
        "GOROOT",
        "GOTRACEBACK",
        "GOCACHE",
        "GOMODCACHE",
        "GOENV",
        "GOEXPERIMENT",
        "GOTOOLCHAIN",
    ];
    NAMES.contains(&upper.as_str())
        || upper.ends_with("_PROXY")
        || PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn private_reserved_and_embedded_addresses_are_blocked_and_public_ones_are_not() {
        for text in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "198.18.0.1",
            "192.0.0.1",
            "203.0.113.7",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b::a00:1",
        ] {
            assert!(blocked(ip(text)), "{text} must be blocked");
        }
        for text in [
            "1.1.1.1",
            "8.8.8.8",
            "140.82.121.4",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert!(!blocked(ip(text)), "{text} must be allowed");
        }
    }

    #[test]
    fn hosts_are_read_the_way_git_reads_them_or_refused() {
        let parsed = |url: &str| host_and_port(url);
        assert_eq!(parsed("https://github.com/a/b.git"), Some(("github.com".into(), 443)));
        assert_eq!(parsed("http://example.com:8080/x"), Some(("example.com".into(), 8080)));
        assert_eq!(parsed("ssh://git@example.com:2222/a.git"), Some(("example.com".into(), 2222)));
        assert_eq!(parsed("ssh://git@example.com/a.git"), Some(("example.com".into(), 22)));
        assert_eq!(parsed("https://user:pw@example.com/a"), Some(("example.com".into(), 443)));
        assert_eq!(
            parsed("https://[2606:4700::1111]:444/a"),
            Some(("2606:4700::1111".into(), 444))
        );
        assert_eq!(parsed("https://1.2.3.4/a"), Some(("1.2.3.4".into(), 443)));
        for refused in [
            "https://2130706433/a",
            "https://0x7f.1/a",
            "https://127.1/a",
            "https://0177.0.0.1/a",
            "https://exa%6dple.com/a",
            "https://example.com:0/a",
            "https://example.com:99999/a",
            "https://exa mple.com/a",
            "https://-example.com/a",
            "https://[::1/a",
            "https:///a",
            "ftp://example.com/a",
            "https://evil.com\\@good.com/a",
        ] {
            assert_eq!(parsed(refused), None, "{refused}");
        }
    }

    #[tokio::test]
    async fn clones_of_private_hosts_are_refused_before_git_runs() {
        for url in [
            "http://127.0.0.1/x.git",
            "https://localhost/x.git",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]:8080/x.git",
            "https://10.0.0.5/x.git",
            "https://100.64.1.1/x.git",
            "ssh://git@192.168.1.10/x.git",
            "https://2130706433/x.git",
        ] {
            assert!(checked_addresses(url, false).await.is_err(), "{url}");
        }
        assert_eq!(checked_addresses("http://127.0.0.1/x.git", true).await, Ok(Vec::new()));
        assert_eq!(checked_addresses("file:///srv/repo", false).await, Ok(Vec::new()));
    }

    #[tokio::test]
    async fn a_public_address_is_pinned_for_git() {
        let pins = async |url| clone_pins(url, &checked_addresses(url, false).await.unwrap());
        let found = pins("https://1.1.1.1/x.git").await;
        assert_eq!(found, ["-c", "http.curloptResolve=1.1.1.1:443:1.1.1.1"]);
        let found = pins("http://[2606:4700:4700::1111]:81/x.git").await;
        assert_eq!(
            found,
            ["-c", "http.curloptResolve=2606:4700:4700::1111:81:[2606:4700:4700::1111]"]
        );
    }

    #[test]
    fn only_links_that_leave_the_tree_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/file"), "x").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::os::unix::fs::symlink("../a/file", root.join("a/b/inside")).unwrap();
        std::os::unix::fs::symlink("file", root.join("a/same-dir")).unwrap();
        std::os::unix::fs::symlink("a/file", root.join("top")).unwrap();
        std::os::unix::fs::symlink("../..", root.join("a/b/up")).unwrap();
        // Links in .git are not looked at.
        std::os::unix::fs::symlink("/etc/passwd", root.join(".git/odd")).unwrap();
        assert_eq!(refuse_escaping_symlinks(root), Ok(()));

        for (target, at) in [
            ("/etc/passwd", "package.json"),
            ("../../../etc/passwd", "a/b/package.json"),
            ("../outside", "Dockerfile"),
            ("a/../../outside", "x"),
            ("/proc/self/environ", "a/y"),
            // Looks like `a` on paper; `a/b/up` is a link to the root, so it leaves the tree.
            ("a/b/up/../..", "m"),
            ("a/b/../file", "n"),
        ] {
            let link = root.join(at);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let refused = refuse_escaping_symlinks(root)
                .expect_err(&format!("{target} at {at} was accepted"));
            assert!(refused.contains("points outside the source"), "{target}: {refused}");
            std::fs::remove_file(&link).unwrap();
        }
        assert_eq!(refuse_escaping_symlinks(root), Ok(()));
    }

    #[test]
    fn names_that_change_how_a_host_process_behaves_are_recognised() {
        for name in [
            "PATH",
            "HOME",
            "LD_PRELOAD",
            "LD_AUDIT",
            "HTTPS_PROXY",
            "https_proxy",
            "NO_PROXY",
            "ALL_PROXY",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "DOCKER_HOST",
            "GIT_SSH_COMMAND",
            "GODEBUG",
            "GOFLAGS",
            "BASH_ENV",
            "XDG_CONFIG_HOME",
            "TMPDIR",
            "LC_ALL",
            "DYLD_INSERT_LIBRARIES",
            "BUILDKIT_HOST",
            "CURL_CA_BUNDLE",
        ] {
            assert!(host_sensitive(name), "{name}");
        }
        for name in [
            "DATABASE_URL",
            "NODE_ENV",
            "API_KEY",
            "RAILPACK_NODE_VERSION",
            "PORT",
            "SECRET_TOKEN",
            "GOOGLE_API_KEY",
            "GOLD_TOKEN",
        ] {
            assert!(!host_sensitive(name), "{name}");
        }
    }
}
