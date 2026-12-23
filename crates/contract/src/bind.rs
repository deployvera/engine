// SPDX-License-Identifier: FSL-1.1-ALv2
//! Where an engine service may listen. Containers reach the host through the Docker bridge
//! gateway, so a service bound to `0.0.0.0` (or `::`) is reachable from every customer container
//! and from the internet. Admin and API listeners must name one loopback or private address; the
//! only intended public listeners are the edge's `ENGINE_EDGE_LISTEN` (80 and 443).
//!
//! A private address (10/8, 172.16/12, 192.168/16, the tailnet's 100.64/10, link-local, ULA) is
//! still reachable from containers when it belongs to a bridge or the host, so it needs a host
//! firewall rule as well ([docs/operations.md](../../docs/operations.md), section 12).

use std::net::{IpAddr, SocketAddr};

/// What kind of address a listener accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// `127.0.0.0/8` or `::1` only.
    Loopback,
    /// Loopback or a private address; never unspecified and never a public one.
    Private,
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// Parses the value of the environment variable `name` and refuses what `reach` does not allow.
pub fn checked_listen(name: &str, value: &str, reach: Reach) -> Result<SocketAddr, String> {
    let address: SocketAddr = value.trim().parse().map_err(|_| {
        format!("{name} must be a socket address such as 127.0.0.1:8080, not {value:?}")
    })?;
    let ip = address.ip();
    if ip.is_unspecified() {
        return Err(format!(
            "{name}={value}: 0.0.0.0 and [::] listen on every interface, customer containers \
             and the internet included; name a loopback or private address"
        ));
    }
    match reach {
        Reach::Loopback if !ip.is_loopback() => {
            Err(format!("{name}={value} must be a loopback address (127.0.0.1 or [::1])"))
        }
        Reach::Private if !is_private(ip) => Err(format!(
            "{name}={value} is a public address; use loopback or a private (VPN) address"
        )),
        _ => Ok(address),
    }
}

/// `ENGINE_DATABASE_VPN_ADDRESS`: where a database's port may be published for the operator's
/// VPN. A private (10/8, 172.16/12, 192.168/16, ULA) or tailnet (100.64/10) address only: never
/// every interface, never a public one.
pub fn vpn_address(value: &str) -> Result<IpAddr, String> {
    let refused = || {
        format!(
            "ENGINE_DATABASE_VPN_ADDRESS must be the private address of the VPN interface \
             (10.x, 172.16-31.x, 192.168.x, 100.64-127.x or fd00::/8), not {value:?}"
        )
    };
    let ip: IpAddr = value.trim().parse().map_err(|_| refused())?;
    let link_local = match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => (ip.segments()[0] & 0xffc0) == 0xfe80,
    };
    if ip.is_unspecified() || ip.is_loopback() || link_local || !is_private(ip) {
        return Err(refused());
    }
    Ok(ip)
}

/// [`vpn_address`] of the environment. `Ok(None)`: unset, so no database port is published.
pub fn vpn_address_from_env() -> Result<Option<IpAddr>, String> {
    match std::env::var("ENGINE_DATABASE_VPN_ADDRESS") {
        Ok(value) if !value.trim().is_empty() => vpn_address(&value).map(Some),
        _ => Ok(None),
    }
}

/// The host of an `http://host[:port][/path]` URL must be loopback (`localhost`, `127.x`, `[::1]`):
/// Caddy's admin API has no authentication.
pub fn require_loopback_url(name: &str, url: &str) -> Result<(), String> {
    let authority = url.strip_prefix("http://").unwrap_or(url).split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if loopback {
        Ok(())
    } else {
        Err(format!("{name}={url}: the Caddy admin API has no login, so it must be on loopback"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_interface_is_refused_for_both_kinds() {
        for bad in ["0.0.0.0:8080", "[::]:8080", "0.0.0.0:0"] {
            for reach in [Reach::Loopback, Reach::Private] {
                let error = checked_listen("X", bad, reach).unwrap_err();
                assert!(error.contains("every interface"), "{bad}: {error}");
            }
        }
    }

    #[test]
    fn private_listeners_take_loopback_vpn_and_lan_but_not_public_addresses() {
        for good in [
            "127.0.0.1:8080",
            "[::1]:8080",
            "10.0.0.5:8081",
            "172.17.0.1:8080",
            "192.168.1.2:8080",
            "100.101.102.103:8081",
            "[fd00::5]:8081",
        ] {
            assert!(checked_listen("X", good, Reach::Private).is_ok(), "{good}");
        }
        for bad in ["203.0.113.7:8080", "100.128.0.1:8080", "[2001:db8::1]:8080", "host:80", "80"] {
            assert!(checked_listen("X", bad, Reach::Private).is_err(), "{bad}");
        }
    }

    #[test]
    fn loopback_only_listeners_refuse_everything_else() {
        assert!(checked_listen("X", "127.0.0.1:9123", Reach::Loopback).is_ok());
        assert!(checked_listen("X", "[::1]:9123", Reach::Loopback).is_ok());
        assert!(checked_listen("X", "10.0.0.5:9123", Reach::Loopback).is_err());
        assert!(checked_listen("X", "172.17.0.1:9123", Reach::Loopback).is_err());
    }

    #[test]
    fn a_database_is_published_on_a_vpn_address_only() {
        for good in ["10.0.0.5", "172.20.0.1", "192.168.1.2", "100.101.102.103", "fd00::5"] {
            assert!(vpn_address(good).is_ok(), "{good}");
        }
        for bad in [
            "0.0.0.0",
            "::",
            "127.0.0.1",
            "::1",
            "169.254.1.1",
            "fe80::1",
            "203.0.113.7",
            "100.128.0.1",
            "2001:db8::1",
            "10.0.0.5:5432",
            "vpn.local",
        ] {
            assert!(vpn_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_caddy_admin_url_must_be_loopback() {
        for good in ["http://127.0.0.1:2019", "http://localhost:2019/", "http://[::1]:2019"] {
            assert!(require_loopback_url("X", good).is_ok(), "{good}");
        }
        for bad in [
            "http://10.0.0.5:2019",
            "http://caddy:2019",
            "http://example.com/",
            "http://0.0.0.0:2019",
        ] {
            assert!(require_loopback_url("X", bad).is_err(), "{bad}");
        }
    }
}
