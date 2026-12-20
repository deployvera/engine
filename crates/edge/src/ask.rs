// SPDX-License-Identifier: AGPL-3.0-only
//! The permission endpoint of on-demand TLS: Caddy asks `GET /ask?domain=NAME` before it requests
//! a certificate for a name nobody has seen yet. Without this check anyone could point a DNS
//! record at the server and make it request certificates for any name (and hit the CA's rate
//! limits). Answer: 200 for a name served by a valid route, 404 for anything else.
//!
//! The answer comes from a copy of the host names that the sync loop refreshes after every load,
//! so a handshake never waits for the database.

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// The host names that currently have a valid route.
#[derive(Clone, Default)]
pub struct Hosts(Arc<RwLock<HashSet<String>>>);

impl Hosts {
    pub fn replace(&self, hosts: HashSet<String>) {
        *self.0.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = hosts;
    }

    /// True for a registered name, or for a name one label below a registered `*.` wildcard.
    pub fn allows(&self, domain: &str) -> bool {
        let domain = domain.trim_end_matches('.').to_ascii_lowercase();
        let hosts = self.0.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        if hosts.contains(&domain) {
            return true;
        }
        domain.split_once('.').is_some_and(|(label, parent)| {
            !label.is_empty() && hosts.contains(&format!("*.{parent}"))
        })
    }
}

async fn ask(
    State(hosts): State<Hosts>,
    Query(query): Query<HashMap<String, String>>,
) -> StatusCode {
    match query.get("domain") {
        Some(domain) if hosts.allows(domain) => StatusCode::OK,
        _ => StatusCode::NOT_FOUND,
    }
}

pub fn router(hosts: Hosts) -> Router {
    Router::new().route("/ask", get(ask)).with_state(hosts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(names: &[&str]) -> Hosts {
        let hosts = Hosts::default();
        hosts.replace(names.iter().map(|name| name.to_string()).collect());
        hosts
    }

    #[test]
    fn allows_registered_names_and_one_label_below_a_wildcard() {
        let hosts = hosts(&["app.example.com", "*.apps.example.com"]);
        assert!(hosts.allows("app.example.com"));
        assert!(hosts.allows("APP.example.com."), "case and a trailing dot do not matter");
        assert!(hosts.allows("shop.apps.example.com"));
        assert!(!hosts.allows("a.b.apps.example.com"), "a wildcard covers one label");
        assert!(!hosts.allows("apps.example.com"), "the wildcard does not cover its own parent");
        assert!(!hosts.allows("other.example.com"));
        assert!(!hosts.allows(""));
        assert!(!hosts.allows(".apps.example.com"), "an empty label is no label");
    }

    #[test]
    fn replacing_forgets_removed_names() {
        let hosts = hosts(&["a.example.com"]);
        hosts.replace(HashSet::new());
        assert!(!hosts.allows("a.example.com"));
    }
}
