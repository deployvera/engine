// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Alan adları" on a workload page: what each stored host resolves to, asked from this server.
//! Only hosts stored on the workload are looked up, and nothing is sent to the host itself. The
//! engine records neither its public address nor certificates (Caddy keeps those), so neither is
//! shown.

use super::lock;
use super::pages::esc;
use super::ui::{card, dot};
use contract::model::Workload;
use futures_util::future::join_all;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_HOSTS: usize = 10;
const TIMEOUT: Duration = Duration::from_secs(2);
const KEPT: Duration = Duration::from_secs(60);

/// `None`: the lookup failed or took too long.
type Answer = Option<Vec<IpAddr>>;

#[derive(Default)]
pub struct Dns(Mutex<HashMap<String, (Instant, Answer)>>);

async fn resolve(host: &str) -> Answer {
    let found = tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host, 443))).await;
    let mut addresses: Vec<IpAddr> = found.ok()?.ok()?.map(|address| address.ip()).collect();
    addresses.sort();
    addresses.dedup();
    (!addresses.is_empty()).then_some(addresses)
}

/// The workload's own hosts and the routed ones of a Compose file.
fn hosts_of(w: &Workload) -> Vec<String> {
    let routed = w.spec.compose.as_ref().map(|compose| compose.hosts()).unwrap_or_default();
    let mut hosts: Vec<String> = Vec::new();
    for host in w.hosts.iter().chain(&routed) {
        if !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    hosts
}

impl Dns {
    async fn answer(&self, host: &str) -> Answer {
        if let Some((at, answer)) = lock(&self.0).get(host)
            && at.elapsed() < KEPT
        {
            return answer.clone();
        }
        let answer = resolve(host).await;
        let mut cache = lock(&self.0);
        cache.retain(|_, (at, _)| at.elapsed() < KEPT);
        cache.insert(host.to_owned(), (Instant::now(), answer.clone()));
        answer
    }

    /// The card, or nothing for a workload without a host.
    pub async fn card(&self, w: &Workload) -> String {
        let hosts = hosts_of(w);
        // A wildcard name cannot be looked up.
        let answers = join_all(hosts.iter().take(MAX_HOSTS).map(|host| async move {
            if host.starts_with("*.") { None } else { self.answer(host).await }
        }))
        .await;
        render(&hosts, &answers)
    }
}

fn render(hosts: &[String], answers: &[Answer]) -> String {
    if hosts.is_empty() {
        return String::new();
    }
    let mut out = String::from("<ul class=\"rows\">");
    for (host, answer) in hosts.iter().zip(answers) {
        let (state, addresses) = match answer {
            Some(found) => {
                let list: Vec<String> = found.iter().map(IpAddr::to_string).collect();
                (dot("ok", "Çözülüyor"), list.join(", "))
            }
            None => (dot("mute", "bilinmiyor"), String::new()),
        };
        out.push_str(&format!(
            "<li><span class=\"mono grow\">{}</span><span class=\"mono\">{}</span>{state}</li>",
            esc(host),
            esc(&addresses)
        ));
    }
    out.push_str("</ul>");
    if hosts.len() > answers.len() {
        out.push_str(&format!(
            "<p class=\"hint\">{} alan adı daha var; yalnız ilk {MAX_HOSTS} tanesi aranır.</p>",
            hosts.len() - answers.len()
        ));
    }
    card(
        "Alan adları",
        "DNS kaydı bu sunucudan sorulur, yanıt 60 saniye saklanır. Adresin bu sunucuya ait olup \
         olmadığı ve TLS sertifikasının durumu motorda tutulmadığı için gösterilmez.",
        &out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_host_shows_its_addresses_or_that_they_are_unknown() {
        assert_eq!(render(&[], &[]), "");
        let hosts: Vec<String> = (0..12).map(|i| format!("h{i}.example.com")).collect();
        let mut answers = vec![None; MAX_HOSTS];
        answers[0] = Some(vec!["203.0.113.7".parse().unwrap()]);
        let html = render(&hosts, &answers);
        assert!(html.contains("203.0.113.7") && html.contains("bilinmiyor"));
        assert!(html.contains("h9.example.com") && !html.contains("h10.example.com"));
        assert!(html.contains("2 alan adı daha"));
    }

    #[tokio::test]
    async fn an_answer_is_reused_and_a_wildcard_is_not_looked_up() {
        let dns = Dns::default();
        let kept = Some(vec!["203.0.113.9".parse().unwrap()]);
        lock(&dns.0).insert("kept.invalid".into(), (Instant::now(), kept.clone()));
        assert_eq!(dns.answer("kept.invalid").await, kept);
        assert_eq!(dns.answer("127.0.0.1").await, Some(vec!["127.0.0.1".parse().unwrap()]));
    }
}
