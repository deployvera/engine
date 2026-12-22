// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Doğrulama": what Coolify says, set against what the host really runs. Computed on demand from
//! the Coolify data, the latest container snapshot and (when it is configured and answered) the
//! owner lookup. It only reports; nothing is fixed automatically.

use super::coolify::{Data, Item};
use super::host::state_look;
use super::owners::Owner;
use super::pages::{esc, pill};
use super::ui::empty;
use contract::host::{Container, Kind, Snapshot};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

/// A database whose last successful backup is older than this is reported.
const BACKUP_MAX_AGE_SECS: i64 = 26 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub resource: String,
    pub link: String,
    pub text: String,
}

/// `YYYY-MM-DD[T ]HH:MM:SS` (anything after the seconds is ignored) as seconds since the epoch, UTC.
pub fn parse_utc(text: &str) -> Option<i64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // days from civil (Howard Hinnant)
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The way back: seconds since the epoch as `YYYY-MM-DD HH:MM`, UTC.
pub fn utc_text(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    let minutes = secs.div_euclid(60);
    let (hour, minute) = (minutes.div_euclid(60).rem_euclid(24), minutes.rem_euclid(60));
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

pub struct Inputs<'a> {
    pub data: &'a Data,
    pub snapshot: &'a Snapshot,
    /// `Some` only when the owner lookup is configured and answered.
    pub owners: Option<&'a HashMap<String, Owner>>,
    pub now: i64,
}

fn status_of(item: &Item) -> &str {
    item.get("status").map_or("", String::as_str)
}

/// Coolify statuses look like `running:healthy`; only the part before the colon is the state.
fn state_of(status: &str) -> &str {
    status.split(':').next().unwrap_or("")
}

fn is_running(status: &str) -> bool {
    state_of(status) == "running"
}

fn is_stopped(status: &str) -> bool {
    matches!(state_of(status), "exited" | "stopped")
}

fn find(severity: Severity, resource: String, link: String, text: String) -> Finding {
    Finding { severity, resource, link, text }
}

fn container_states(containers: &[&Container]) -> String {
    containers
        .iter()
        .map(|c| format!("{} {}", c.name, state_look(c).1))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn findings(input: &Inputs) -> Vec<Finding> {
    // A stored copy against the live host would report differences that may be long gone.
    if input.data.restored {
        return vec![Finding {
            severity: Severity::Low,
            resource: "Coolify".to_owned(),
            link: "/coolify".to_owned(),
            text: format!(
                "Kontrol edilmedi: elde yalnız Coolify'ın saklanan kopyası var{}.",
                input.data.age()
            ),
        }];
    }
    let mut out = Vec::new();
    let data = input.data;
    let mut by_uuid: HashMap<&str, Vec<&Container>> = HashMap::new();
    for container in &input.snapshot.containers {
        if let Some(uuid) = container.resource_uuid.as_deref() {
            by_uuid.entry(uuid).or_default().push(container);
        }
    }
    let resources: Vec<(&str, &Item)> = data
        .applications
        .iter()
        .map(|i| ("uygulama", i))
        .chain(data.databases.iter().map(|i| ("veritabanı", i)))
        .chain(data.services.iter().map(|i| ("servis", i)))
        .collect();
    let known: HashSet<&str> =
        resources.iter().filter_map(|(_, i)| i.get("uuid").map(String::as_str)).collect();

    for (kind, item) in &resources {
        let Some(uuid) = item.get("uuid") else { continue };
        let name = item.get("name").map_or(uuid.as_str(), String::as_str);
        let resource = format!("{kind} {name}");
        let link = format!("/coolify?q={uuid}");
        let status = status_of(item);
        match by_uuid.get(uuid.as_str()) {
            None if is_running(status) => out.push(find(
                Severity::High,
                resource.clone(),
                link.clone(),
                format!("Coolify \"{status}\" diyor ama bu uuid'yi taşıyan konteyner yok"),
            )),
            None => out.push(find(
                Severity::Low,
                resource.clone(),
                link.clone(),
                format!("bu uuid için konteyner yok (Coolify durumu \"{status}\")"),
            )),
            Some(containers) => {
                let running = containers.iter().any(|c| c.state == "running");
                if is_running(status) && !running {
                    out.push(find(
                        Severity::High,
                        resource.clone(),
                        format!("/host/c/{}", containers[0].id),
                        format!(
                            "Coolify \"{status}\" diyor ama konteynerler çalışmıyor: {}",
                            container_states(containers)
                        ),
                    ));
                } else if is_stopped(status) && running {
                    out.push(find(
                        Severity::Medium,
                        resource.clone(),
                        format!("/host/c/{}", containers[0].id),
                        format!(
                            "Coolify \"{status}\" diyor ama bir konteyner çalışıyor: {}",
                            container_states(containers)
                        ),
                    ));
                }
            }
        }
        if let Some(owners) = input.owners
            && !owners.contains_key(uuid)
        {
            out.push(find(
                Severity::Medium,
                resource.clone(),
                link.clone(),
                "bu uuid için DeployVera'da sahip bulunamadı".to_owned(),
            ));
        }
    }

    for container in &input.snapshot.containers {
        if container.kind != Kind::CoolifyApp {
            continue;
        }
        if let Some(uuid) = container.resource_uuid.as_deref()
            && !known.contains(uuid)
        {
            out.push(find(
                Severity::Medium,
                format!("konteyner {}", container.name),
                format!("/host/c/{}", container.id),
                "Coolify'ın tanımadığı bir Coolify uuid'si taşıyor (sahipsiz)".to_owned(),
            ));
        }
    }

    for item in &data.databases {
        let Some(uuid) = item.get("uuid") else { continue };
        let name = item.get("name").map_or(uuid.as_str(), String::as_str);
        let (resource, link) = (format!("veritabanı {name}"), format!("/coolify?q={uuid}"));
        if item.get("is_public").is_some_and(|v| v == "true") {
            let port = item.get("public_port").map_or("?", String::as_str);
            out.push(find(
                Severity::High,
                resource.clone(),
                link.clone(),
                format!("veritabanı dışa açık (port {port})"),
            ));
        }
        let schedules: Vec<_> = data
            .backups
            .iter()
            .filter(|b| &b.database == uuid && b.item.get("enabled").is_none_or(|v| v == "true"))
            .collect();
        if schedules.is_empty() {
            out.push(find(
                Severity::Medium,
                resource,
                link,
                "açık bir zamanlanmış yedek yok".to_owned(),
            ));
            continue;
        }
        let executions: Vec<&Item> = schedules.iter().flat_map(|b| b.executions.iter()).collect();
        let stamp = |e: &Item| e.get("created_at").and_then(|t| parse_utc(t)).unwrap_or(0);
        let last = executions.iter().copied().max_by_key(|e| stamp(e));
        let last_ok = executions
            .iter()
            .copied()
            .filter(|e| e.get("status").is_some_and(|s| s == "success"))
            .max_by_key(|e| stamp(e));
        match (last, last_ok) {
            (None, _) => out.push(find(
                Severity::High,
                resource,
                link,
                "yedek zamanlanmış ama hiç çalışmamış".to_owned(),
            )),
            (Some(last), ok) => {
                let status = last.get("status").map_or("?", String::as_str);
                if status != "success" && status != "running" {
                    out.push(find(
                        Severity::High,
                        resource.clone(),
                        link.clone(),
                        format!("son yedek \"{status}\" durumuyla bitti"),
                    ));
                }
                match ok {
                    None => out.push(find(
                        Severity::High,
                        resource,
                        link,
                        "kayıtlı başarılı yedek yok".to_owned(),
                    )),
                    Some(ok) if input.now - stamp(ok) > BACKUP_MAX_AGE_SECS => out.push(find(
                        Severity::High,
                        resource,
                        link,
                        format!(
                            "son başarılı yedek {} saat önce alındı (sınır 26 saat)",
                            (input.now - stamp(ok)) / 3600
                        ),
                    )),
                    Some(_) => {}
                }
            }
        }
    }
    out.sort_by(|a, b| a.severity.cmp(&b.severity).then_with(|| a.resource.cmp(&b.resource)));
    out
}

pub fn page(findings: &[Finding], notes: &[String]) -> String {
    let mut out = String::new();
    for note in notes {
        let _ = write!(out, "<p class=\"note\">{}</p>", esc(note));
    }
    if findings.is_empty() {
        out.push_str(&empty("Sorun yok: Coolify ile sunucu aynı şeyi söylüyor."));
        return out;
    }
    out.push_str("<table><tr><th>Önem</th><th>Kaynak</th><th>Bulgu</th></tr>");
    for f in findings {
        let (class, label) = match f.severity {
            Severity::High => ("bad", "yüksek"),
            Severity::Medium => ("warn", "orta"),
            Severity::Low => ("mute", "düşük"),
        };
        let _ = write!(
            out,
            "<tr><td>{}</td><td class=\"mono\"><a href=\"{}\">{}</a></td><td>{}</td></tr>",
            pill(class, label),
            esc(&f.link),
            esc(&f.resource),
            esc(&f.text)
        );
    }
    out.push_str("</table>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_text_is_the_way_back_of_parse_utc() {
        for text in ["1970-01-01 00:00", "2024-02-29 23:59", "2026-12-31 12:05", "2027-03-01 00:00"]
        {
            assert_eq!(utc_text(parse_utc(&format!("{text}:00")).unwrap()), text);
        }
    }
    use crate::admin::coolify::Backup;

    const NOW: &str = "2026-12-21 12:00:00";
    const U1: &str = "aaaaaaaaaaaaaaaaaaaa1111";
    const U2: &str = "bbbbbbbbbbbbbbbbbbbb2222";

    fn item(pairs: &[(&'static str, &str)]) -> Item {
        pairs.iter().map(|(k, v)| (*k, (*v).to_owned())).collect()
    }

    fn container(uuid: &str, state: &str) -> Container {
        Container {
            id: "0123456789ab".into(),
            name: format!("{uuid}-1"),
            image: "i".into(),
            kind: Kind::CoolifyApp,
            resource_uuid: Some(uuid.into()),
            networks: vec![],
            ports: vec![],
            state: state.into(),
            health: None,
            restarts: 0,
            status: String::new(),
            started_at: None,
            cpu_percent: None,
            mem_bytes: None,
            mem_limit: None,
            uses: Vec::new(),
        }
    }

    fn run(
        data: &Data,
        containers: Vec<Container>,
        owners: Option<&HashMap<String, Owner>>,
    ) -> Vec<Finding> {
        let snapshot = Snapshot { containers, facts: None, detail_age_secs: None };
        findings(&Inputs { data, snapshot: &snapshot, owners, now: parse_utc(NOW).unwrap() })
    }

    fn texts(found: &[Finding]) -> String {
        found.iter().map(|f| format!("{:?}|{}|{}\n", f.severity, f.resource, f.text)).collect()
    }

    #[test]
    fn timestamps_are_parsed_as_utc() {
        assert_eq!(parse_utc("1970-01-01 00:00:00"), Some(0));
        assert_eq!(parse_utc("2026-12-21T03:00:05.000000Z"), parse_utc("2026-12-21 03:00:05"));
        assert_eq!(
            parse_utc("2026-12-21 12:00:00").unwrap() - parse_utc("2026-12-21 03:00:05").unwrap(),
            8 * 3600 + 3595
        );
        assert_eq!(parse_utc("garbage"), None);
    }

    #[test]
    fn missing_containers_orphans_and_status_mismatches_are_found() {
        let data = Data {
            applications: vec![
                item(&[("uuid", U1), ("name", "shop"), ("status", "running:healthy")]),
                item(&[("uuid", U2), ("name", "blog"), ("status", "exited:unhealthy")]),
                item(&[
                    ("uuid", "cccccccccccccccccccc3333"),
                    ("name", "gone"),
                    ("status", "exited"),
                ]),
            ],
            ..Data::default()
        };
        let orphan = "dddddddddddddddddddd4444";
        let found = run(
            &data,
            vec![container(U1, "exited"), container(U2, "running"), container(orphan, "running")],
            None,
        );
        let text = texts(&found);
        assert!(
            text.contains(
                "High|uygulama shop|Coolify \"running:healthy\" diyor ama konteynerler çalışmıyor"
            ),
            "{text}"
        );
        assert!(text.contains("Medium|uygulama blog|Coolify \"exited:unhealthy\" diyor ama bir konteyner çalışıyor"), "{text}");
        assert!(text.contains("Low|uygulama gone|bu uuid için konteyner yok"), "{text}");
        assert!(text.contains("Medium|konteyner dddddddddddddddddddd4444-1|Coolify'ın tanımadığı bir Coolify uuid'si"), "{text}");
        let none = run(&data, vec![], None);
        assert!(
            texts(&none)
                .contains("High|uygulama shop|Coolify \"running:healthy\" diyor ama bu uuid'yi")
        );
        assert_eq!(found[0].severity, Severity::High, "sorted by severity");
    }

    fn db(public: &str) -> Data {
        Data {
            databases: vec![item(&[
                ("uuid", U1),
                ("name", "main"),
                ("status", "running"),
                ("is_public", public),
                ("public_port", "5433"),
            ])],
            ..Data::default()
        }
    }

    fn with_backup(mut data: Data, enabled: &str, executions: Vec<Item>) -> Data {
        data.backups.push(Backup {
            database: U1.into(),
            item: item(&[("enabled", enabled)]),
            executions,
        });
        data
    }

    #[test]
    fn databases_are_checked_for_exposure_and_backups() {
        let live = vec![container(U1, "running")];
        assert!(
            texts(&run(&db("true"), live.clone(), None))
                .contains("High|veritabanı main|veritabanı dışa açık (port 5433)")
        );
        assert!(
            texts(&run(&db("false"), live.clone(), None))
                .contains("Medium|veritabanı main|açık bir zamanlanmış yedek yok")
        );
        let fresh = item(&[("status", "success"), ("created_at", "2026-12-21 03:00:05")]);
        assert!(
            run(&with_backup(db("false"), "true", vec![fresh.clone()]), live.clone(), None)
                .is_empty()
        );
        let old = item(&[("status", "success"), ("created_at", "2026-12-19 03:00:05")]);
        assert!(
            texts(&run(&with_backup(db("false"), "true", vec![old.clone()]), live.clone(), None))
                .contains("son başarılı yedek 56 saat önce")
        );
        let failed = item(&[("status", "failed"), ("created_at", "2026-12-21 03:00:05")]);
        let text =
            texts(&run(&with_backup(db("false"), "true", vec![old, failed]), live.clone(), None));
        assert!(text.contains("son yedek \"failed\" durumuyla bitti"), "{text}");
        let none = texts(&run(&with_backup(db("false"), "true", vec![]), live.clone(), None));
        assert!(none.contains("hiç çalışmamış"));
        assert!(
            texts(&run(&with_backup(db("false"), "false", vec![fresh]), live, None))
                .contains("açık bir zamanlanmış yedek yok")
        );
    }

    #[test]
    fn owners_are_only_checked_when_the_lookup_answered() {
        let data = Data {
            applications: vec![item(&[("uuid", U1), ("name", "shop"), ("status", "running")])],
            ..Data::default()
        };
        let live = vec![container(U1, "running")];
        assert!(run(&data, live.clone(), None).is_empty());
        let none = HashMap::new();
        assert!(
            texts(&run(&data, live, Some(&none)))
                .contains("Medium|uygulama shop|bu uuid için DeployVera'da sahip bulunamadı")
        );
    }

    #[test]
    fn the_page_escapes_everything() {
        let found =
            vec![find(Severity::High, "application <b>".into(), "/x\"".into(), "<script>".into())];
        let html = page(&found, &["<i>".into()]);
        assert!(!html.contains("<b>") && !html.contains("<script>") && !html.contains("<i>"));
        assert!(page(&[], &[]).contains("Sorun yok"));
    }
}
