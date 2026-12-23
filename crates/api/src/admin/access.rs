// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Erişim (access map) page: totals, the world map with its country table (`geomap.rs`), the
//! busiest resources (of one country when one is picked) and a per-customer roll-up. A pure
//! function over data the handler already fetched; every text goes through `esc`.

use super::coolify::Data;
use super::inventory::{bar, flag};
use super::owners::Owner;
use super::pages::esc;
use super::traffic::{Report, Stat};
use super::ui::card;
use std::collections::HashMap;
use std::fmt::Write;

fn rate(part: u64, whole: u64) -> String {
    if whole == 0 { "-".to_owned() } else { format!("%{:.1}", part as f64 * 100.0 / whole as f64) }
}

/// The owner by email, linked to the customer's page.
fn owner_link(owner: Option<&Owner>) -> String {
    let Some(o) = owner else { return "-".to_owned() };
    let shown = esc(if o.email.is_empty() { &o.customer } else { &o.email });
    if !super::customers::code_ok(&o.customer) {
        return shown;
    }
    format!("<a class=\"line\" href=\"/customers/{0}\" title=\"{0}\">{shown}</a>", esc(&o.customer))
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
        let label = if d == 1 { "24 saat".to_owned() } else { format!("{d} gün") };
        let on = if d == days { " class=\"on\"" } else { "" };
        let _ = write!(out, "<a{on} href=\"/access?days={d}\">{label}</a>");
    }
    out.push_str("</div>");
    let _ = write!(
        out,
        "<p>{} istek \u{b7} {} tekil IP</p>",
        report.totals.requests, report.totals.unique_ips
    );
    let map = super::geomap::countries_section(
        days,
        &report.totals.countries,
        report.totals.requests,
        server,
        country,
    );
    out.push_str(&card("Ülkeler", "", &map));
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
    let (title, mut busiest) = match country {
        Some(c) => (
            format!("En yoğun kaynaklar: {} {}", flag(c), esc(c)),
            format!("<p><a href=\"/access?days={days}\">Tüm ülkeler</a></p>"),
        ),
        None => ("En yoğun kaynaklar".to_owned(), String::new()),
    };
    busiest.push_str("<table><tr><th>Kaynak</th><th>Sahibi</th><th>İstek</th><th></th><th>4xx</th><th>5xx</th><th>Ortalama</th><th>Son istek (UTC)</th></tr>");
    for (uuid, s, n) in ranked.iter().take(20) {
        let (name, kind) = names.get(uuid.as_str()).copied().unwrap_or((uuid.as_str(), "?"));
        let _ = write!(
            busiest,
            "<tr><td><a class=\"mono line\" href=\"/workloads/coolify/{}\">{}</a> <span class=\"meta\">{}</span></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.0} ms</td><td class=\"meta\">{}</td></tr>",
            esc(uuid),
            esc(name),
            super::inventory::kind_label(kind),
            owner_link(owners.get(*uuid)),
            n,
            bar(*n, top),
            rate(s.s4xx, s.requests),
            rate(s.s5xx, s.requests),
            s.avg_ms,
            esc(&s
                .last_request_at
                .as_deref()
                .map_or("-".into(), |at| at.get(..16).unwrap_or(at).replace('T', " ")))
        );
    }
    busiest.push_str("</table>");
    out.push_str(&card(&title, "", &busiest));
    let mut by_customer: HashMap<String, (u64, u64, u64)> = HashMap::new();
    let mut links: HashMap<&str, &Owner> = HashMap::new();
    for (uuid, s) in &report.traffic {
        let customer =
            owners.get(uuid).map_or_else(|| "sahibi bilinmiyor".to_owned(), |o| o.customer.clone());
        if let Some(owner) = owners.get(uuid) {
            links.insert(&owner.customer, owner);
        }
        let e = by_customer.entry(customer).or_default();
        e.0 += s.requests;
        e.1 += s.s4xx;
        e.2 += s.s5xx;
    }
    let mut customers: Vec<_> = by_customer.into_iter().collect();
    customers.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let cmax = customers.first().map_or(0, |c| c.1.0);
    let mut rollup = String::from(
        "<table><tr><th>Müşteri</th><th>İstek</th><th></th><th>4xx</th><th>5xx</th></tr>",
    );
    for (customer, (requests, s4, s5)) in customers.iter().take(50) {
        let _ = write!(
            rollup,
            "<tr><td>{}</td><td>{requests}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            links.get(customer.as_str()).map_or_else(|| esc(customer), |o| owner_link(Some(o))),
            bar(*requests, cmax),
            rate(*s4, *requests),
            rate(*s5, *requests)
        );
    }
    rollup.push_str("</table>");
    out.push_str(&card("Müşteriye göre", "", &rollup));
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
        assert!(
            html.contains("<svg") && html.contains("ülkesi bilinmeyen"),
            "the map and its notes"
        );
        assert!(html.contains("%5.0") && html.contains("%1.0"), "4xx and 5xx rates");
        assert!(html.contains("Müşteriye göre") && html.contains("DV-1"));
        assert!(html.matches("title=\"DV-1\">a@example.com</a>").count() >= 2, "{html}");
        assert_eq!(flag("TR"), "\u{1f1f9}\u{1f1f7}");
        assert_eq!(flag("<b>"), "\u{1f310}");
    }

    #[test]
    fn a_picked_country_lists_the_resources_that_saw_requests_from_it() {
        let html = access_page(7, &report(), &data(), &owners(), None, Some("TR"));
        assert!(html.contains("En yoğun kaynaklar: \u{1f1f9}\u{1f1f7} TR"));
        assert!(html.contains("<td>150</td>"), "its requests from there, not all 200");
        assert!(html.contains("%5.0"), "rates stay those of all the resource's requests");
        assert!(html.contains("class=\"c l5 sel\"") || html.contains("class=\"c l4 sel\""));
        let none = access_page(7, &report(), &data(), &owners(), None, Some("FR"));
        assert!(!none.contains("shop &lt;b&gt;"), "nothing came from there");
        assert!(none.contains("Tüm ülkeler"));
    }
}
