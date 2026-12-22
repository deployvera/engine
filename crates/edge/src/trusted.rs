// SPDX-License-Identifier: FSL-1.1-ALv2
//! `ENGINE_TRUSTED_PROXIES`: the front proxies whose `X-Forwarded-For` Caddy may believe.
//!
//! For header mode only. Empty (the default) means nobody is trusted: Caddy is the first hop,
//! deletes the client's `X-Forwarded-For` and sets its own, which is what the transparent hop
//! reads (`hop.rs`). Set it only when the platform's own proxy (Traefik) forwards to this Caddy
//! over a private address, and leave it empty whenever the hop is used (`ENGINE_HOP`): a trusted
//! range would let that proxy, and anything that can reach Caddy from the range, choose the
//! address the hop acts on.

use std::net::IpAddr;

const ALLOW_WIDE: &str = "ENGINE_TRUSTED_PROXIES_ALLOW_WIDE";
const MIN_PREFIX_V4: u8 = 8;
const MIN_PREFIX_V6: u8 = 32;

/// Private, loopback and carrier-grade NAT blocks: where our own front proxy can live.
const OWN_BLOCKS: [(&str, u8); 5] = [
    ("10.0.0.0", 8),
    ("172.16.0.0", 12),
    ("192.168.0.0", 16),
    ("100.64.0.0", 10),
    ("127.0.0.0", 8),
];
const OWN_BLOCKS_V6: [(&str, u8); 2] = [("fc00::", 7), ("::1", 128)];

fn bits(addr: IpAddr) -> (u128, u8) {
    match addr {
        IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32),
        IpAddr::V6(v6) => (u128::from(v6), 128),
    }
}

fn host_mask(width: u8, prefix: u8) -> u128 {
    // the bits below the prefix; width is 32 or 128
    if prefix >= width { 0 } else { (1u128 << (width - prefix)) - 1 }
}

fn inside(addr: IpAddr, prefix: u8, block: &(&str, u8)) -> bool {
    let own: IpAddr = block.0.parse().expect("constant block");
    let (net, _) = bits(own);
    let (this, width) = bits(addr);
    own.is_ipv4() == addr.is_ipv4()
        && prefix >= block.1
        && (this & !host_mask(width, block.1)) == net
}

fn parse_one(item: &str, allow_wide: bool) -> Result<String, String> {
    let bad = |why: &str| format!("ENGINE_TRUSTED_PROXIES: {item:?} {why}");
    let (text, prefix) = match item.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (item, None),
    };
    let addr: IpAddr =
        text.parse().map_err(|_| bad("is not an IP range (use CIDR, e.g. 10.0.0.0/8)"))?;
    let (value, width) = bits(addr);
    let prefix: u8 = match prefix {
        None => width,
        Some(p) => {
            p.parse().ok().filter(|p| *p <= width).ok_or_else(|| bad("has a bad prefix length"))?
        }
    };
    if prefix == 0 {
        return Err(bad("would trust every address, which is never allowed"));
    }
    if value & host_mask(width, prefix) != 0 {
        return Err(bad("has host bits set; write the network address (e.g. 10.0.0.0/8)"));
    }
    if !allow_wide {
        let min = if addr.is_ipv4() { MIN_PREFIX_V4 } else { MIN_PREFIX_V6 };
        if prefix < min {
            return Err(bad(&format!("is wider than /{min}; set {ALLOW_WIDE}=1 to allow it")));
        }
        let own = OWN_BLOCKS.iter().chain(&OWN_BLOCKS_V6).any(|block| inside(addr, prefix, block));
        if !own {
            return Err(bad(&format!(
                "is not a private, loopback or CGNAT range; the trusted proxy must be our own \
                 front proxy (set {ALLOW_WIDE}=1 to override)"
            )));
        }
    }
    Ok(format!("{addr}/{prefix}"))
}

/// Parses a comma-separated CIDR list into the canonical ranges Caddy is given. Blank: none.
pub fn parse(list: &str, allow_wide: bool) -> Result<Vec<String>, String> {
    if list.trim().is_empty() {
        return Ok(Vec::new());
    }
    list.split(',').map(|item| parse_one(item.trim(), allow_wide)).collect()
}

/// `ENGINE_TRUSTED_PROXIES` (default: empty) with the override `ENGINE_TRUSTED_PROXIES_ALLOW_WIDE=1`.
pub fn from_env() -> Result<Vec<String>, String> {
    let allow_wide = std::env::var(ALLOW_WIDE).as_deref() == Ok("1");
    parse(&std::env::var("ENGINE_TRUSTED_PROXIES").unwrap_or_default(), allow_wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_means_nobody_is_trusted() {
        assert_eq!(parse("", false), Ok(vec![]));
        assert_eq!(parse("  ", false), Ok(vec![]));
    }

    #[test]
    fn accepts_private_loopback_and_cgnat_ranges_of_both_families() {
        let list =
            "10.0.0.0/8, 172.20.0.0/16 ,192.168.1.0/24,100.64.0.0/10,127.0.0.1,fd00::/48,::1";
        assert_eq!(
            parse(list, false).unwrap(),
            [
                "10.0.0.0/8",
                "172.20.0.0/16",
                "192.168.1.0/24",
                "100.64.0.0/10",
                "127.0.0.1/32",
                "fd00::/48",
                "::1/128"
            ]
        );
    }

    #[test]
    fn rejects_garbage() {
        for bad in [
            "nope",
            "10.0.0.0/33",
            "10.0.0.0/x",
            "10.0.0.0/",
            "/8",
            "10.0.0.0/8,",
            ",",
            "10.0.0.1/8",
            "fd00::/129",
            "10.0.0.0/8 10.1.0.0/16",
        ] {
            assert!(parse(bad, false).is_err(), "{bad}");
            assert!(parse(bad, true).is_err(), "{bad} (override)");
        }
    }

    #[test]
    fn everything_is_never_allowed_even_with_the_override() {
        for all in ["0.0.0.0/0", "::/0"] {
            assert!(parse(all, false).unwrap_err().contains("every address"));
            assert!(parse(all, true).is_err());
        }
    }

    #[test]
    fn wide_ranges_need_the_override() {
        for wide in ["10.0.0.0/7", "8.0.0.0/5", "fc00::/16", "2000::/3"] {
            assert!(parse(wide, false).is_err(), "{wide}");
        }
        assert!(parse("8.0.0.0/5", true).is_ok(), "override lifts the width and the public check");
        assert!(parse("2000::/3", true).is_ok());
        // /8 and /32 are the widest allowed without it
        assert!(parse("10.0.0.0/8", false).is_ok());
        assert!(parse("fd00::/32", false).is_ok());
    }

    #[test]
    fn public_ranges_need_the_override_even_when_narrow() {
        for public in ["203.0.113.0/24", "8.8.8.8", "2001:db8::/48", "172.32.0.0/16", "11.0.0.0/8"]
        {
            assert!(parse(public, false).unwrap_err().contains("front proxy"), "{public}");
            assert!(parse(public, true).is_ok(), "{public}");
        }
    }

    #[test]
    fn a_range_must_sit_wholly_inside_a_private_block() {
        // 172.0.0.0/11 covers 172.16/12 but also public space
        assert!(parse("172.0.0.0/11", false).is_err());
        assert!(parse("172.16.0.0/12", false).is_ok());
        assert!(parse("100.64.0.0/9", false).is_err());
    }
}
