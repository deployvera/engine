// SPDX-License-Identifier: AGPL-3.0-only
//! The Erişim (access map) page: totals, the world map with its country table (`geomap.rs`), the
//! busiest resources (of one country when one is picked) and a per-customer roll-up. A pure
//! function over data the handler already fetched; every text goes through `esc`.

use super::coolify::Data;
use super::inventory::{bar, flag};
use super::owners::Owner;
use super::pages::esc;
use super::traffic::{Report, Stat};
use std::collections::HashMap;
use std::fmt::Write;

fn rate(part: u64, whole: u64) -> String {
    if whole == 0 { "-".to_owned() } else { format!("{:.1}%", part as f64 * 100.0 / whole as f64) }
}

/// The access map: totals, the world map and countries, the busiest resources (of one country when
/// `country` is set) and a per-customer roll-up.
pub fn access_page(
    days: u32,
    report: &Report,
    data: &Data,
    owners: &HashMap<String, Owner>,
    server: Option<super::geomap::Location>,
    country: Option<&str>,
) -> String {
    let mut out = String::from("<div class=\"tabs\">");
    for d in super::traffic::RANGES {
        let label = if d == 1 { "24 h".to_owned() } else { format!("{d} d") };
        let on = if d == days { " class=\"on\"" } else { "" };
        let _ = write!(out, "<a{on} href=\"/access?days={d}\">{label}</a>");
    }
    out.push_str("</div>");
    let _ = write!(
        out,
        "<p>{} requests \u{b7} {} unique IPs</p>",
        report.totals.requests, report.totals.unique_ips
    );
    out.push_str("<h2>Countries</h2>");
    out.push_str(&super::geomap::countries_section(
        days,
        &report.totals.countries,
        report.totals.requests,
        server,
        country,
    ));
    let names: HashMap<&str, (&str, &str)> = data
        .applications
        .iter()
        .map(|i| ("app", i))
        .chain(data.services.iter().map(|i| ("service", i)))
        .filter_map(|(kind, i)| Some((i.get("uuid")?.as_str(), (i.get("name")?.as_str(), kind))))
        .collect();
    // With a country picked, a resource counts the requests that came from it (what the report
    // keeps per resource); its 4xx/5xx rates and times stay those of all its requests.
    let from = |s: &Stat| match country {
        Some(c) => s.countries.iter().find(|x| x.0 == c).map_or(0, |x| x.1),
        None => s.requests,
    };
    let mut ranked: Vec<(&String, &Stat, u64)> = report
        .traffic
        .iter()
        .map(|(u, s)| (u, s, from(s)))
        .filter(|r| country.is_none() || r.2 > 0)
        .collect();
    ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
    let top = ranked.first().map_or(0, |r| r.2);
    match country {
        Some(c) => {
            let _ = write!(
                out,
                "<h2>Busiest resources from {} {}</h2><p><a href=\"/access?days={days}\">All countries</a></p>",
                flag(c),
                esc(c)
            );
        }
        None => out.push_str("<h2>Busiest resources</h2>"),
    }
    out.push_str("<table><tr><th>Resource</th><th>Owner</th><th>Requests</th><th></th><th>4xx</th><th>5xx</th><th>Avg</th><th>Last request</th></tr>");
    for (uuid, s, n) in ranked.iter().take(20) {
        let (name, kind) = names.get(uuid.as_str()).copied().unwrap_or((uuid.as_str(), "?"));
        let owner = owners.get(*uuid).map_or("-".to_owned(), |o| o.customer.clone());
        let _ = write!(
            out,
            "<tr><td><a class=\"mono\" href=\"/workloads/coolify/{}\">{}</a> <span class=\"meta\">{}</span></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.0} ms</td><td class=\"meta\">{}</td></tr>",
            esc(uuid),
            esc(name),
            kind,
            esc(&owner),
            n,
            bar(*n, top),
            rate(s.s4xx, s.requests),
            rate(s.s5xx, s.requests),
            s.avg_ms,
            esc(s.last_request_at.as_deref().unwrap_or("-"))
        );
    }
    out.push_str("</table>");
    let mut by_customer: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for (uuid, s) in &report.traffic {
        let customer =
            owners.get(uuid).map_or_else(|| "sahibi bilinmiyor".to_owned(), |o| o.customer.clone());
        let e = by_customer.entry(customer).or_default();
        e.0 += s.requests;
        e.1 += s.s4xx;
        e.2 += s.s5xx;
    }
    let mut customers: Vec<_> = by_customer.into_iter().collect();
    customers.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let cmax = customers.first().map_or(0, |c| c.1.0);
    out.push_str("<h2>By customer</h2><table><tr><th>Customer</th><th>Requests</th><th></th><th>4xx</th><th>5xx</th></tr>");
    for (customer, (requests, s4, s5)) in customers.iter().take(50) {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{requests}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(customer),
            bar(*requests, cmax),
            rate(*s4, *requests),
            rate(*s5, *requests)
        );
    }
    out.push_str("</table>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::inventory::tests::{data, owners, report};

    #[test]
    fn the_access_page_has_countries_resources_and_a_customer_rollup() {
        let html = access_page(7, &report(), &data(), &owners(), None, None);
        assert!(
            html.contains("\u{1f1f9}\u{1f1f7}") && html.contains("\u{1f310}"),
            "flag and globe"
        );
        assert!(
            html.contains("class=\"on\" href=\"/access?days=7\"")
                && html.contains("shop &lt;b&gt;")
        );
        assert!(html.contains("<svg") && html.contains("unknown country"), "the map and its notes");
        assert!(html.contains("5.0%") && html.contains("1.0%"), "4xx and 5xx rates");
        assert!(html.contains("By customer") && html.contains("DV-1"));
        assert_eq!(flag("TR"), "\u{1f1f9}\u{1f1f7}");
        assert_eq!(flag("<b>"), "\u{1f310}");
    }

    #[test]
    fn a_picked_country_lists_the_resources_that_saw_requests_from_it() {
        let html = access_page(7, &report(), &data(), &owners(), None, Some("TR"));
        assert!(html.contains("Busiest resources from \u{1f1f9}\u{1f1f7} TR"));
        assert!(html.contains("<td>150</td>"), "its requests from there, not all 200");
        assert!(html.contains("5.0%"), "rates stay those of all the resource's requests");
        assert!(html.contains("class=\"c l5 sel\"") || html.contains("class=\"c l4 sel\""));
        let none = access_page(7, &report(), &data(), &owners(), None, Some("FR"));
        assert!(!none.contains("shop &lt;b&gt;"), "nothing came from there");
        assert!(none.contains("All countries"));
    }
}
