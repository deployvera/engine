// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Diski ne dolduruyor" on the Sunucu page: images, build cache, volumes with their owner,
//! container logs and free space, from the facts the controller collects while the page is open
//! (each command has a timeout there). No button of its own: the two prunes are under "Bakım".

use super::Admin;
use super::pages::esc;
use super::ui::{self, empty};
use contract::host::{Container, Facts, resource_uuid};
use std::collections::HashMap;
use std::fmt::Write;

/// Names for volumes and containers that carry no engine label.
#[derive(Default)]
pub struct Names {
    /// Coolify resource uuid to name.
    resources: HashMap<String, String>,
    /// Short container id to container name.
    containers: HashMap<String, String>,
}

pub async fn names(admin: &Admin, containers: &[Container]) -> Names {
    let data = if admin.coolify.enabled() {
        super::host_routes::coolify_data(&admin.coolify.get_now(false).await)
    } else {
        None
    };
    let resources = data.map_or_else(HashMap::new, |data| {
        data.applications
            .iter()
            .chain(&data.databases)
            .chain(&data.services)
            .filter_map(|item| Some((item.get("uuid")?.clone(), item.get("name")?.clone())))
            .collect()
    });
    let containers = containers.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
    Names { resources, containers }
}

fn size(bytes: u64) -> String {
    match bytes {
        1_000_000_000.. => format!("{:.1} GB", bytes as f64 / 1e9),
        _ => format!("{} MB", bytes / 1_000_000),
    }
}

fn kind(word: &str) -> &str {
    match word {
        "Images" => "İmajlar (uygulamaların derlenmiş hâli)",
        "Containers" => "Konteynerlerin yazdıkları",
        "Local Volumes" => "Kalıcı veriler (volume)",
        "Build Cache" => "Derleme önbelleği",
        other => other,
    }
}

fn owner(name: &str, workload: Option<&str>, names: &Names) -> String {
    if let Some(id) = workload {
        return format!("<a href=\"/workloads/{0}\">{0}</a>", esc(id));
    }
    match resource_uuid(name) {
        Some(uuid) => {
            let label = names.resources.get(&uuid).map_or(uuid.as_str(), String::as_str);
            format!("<a href=\"/workloads/coolify/{}\">{}</a>", esc(&uuid), esc(label))
        }
        None => "bilinmiyor".to_owned(),
    }
}

pub fn card(f: &Facts, names: &Names) -> String {
    let free: Vec<String> = f
        .disks
        .iter()
        .map(|d| format!("{}: {} boş", esc(&d.mount), size(d.size.saturating_sub(d.used))))
        .collect();
    let mut out = format!("<p>{}</p>", free.join(" \u{b7} "));
    if f.docker_df.is_empty() {
        out.push_str(&empty(
            "Docker'ın kullandığı yer henüz ölçülmedi. Biraz sonra sayfayı yenile.",
        ));
    } else {
        out.push_str("<table><tr><th>Ne</th><th>Boyut</th><th>Silinebilir</th></tr>");
        for r in &f.docker_df {
            let _ = write!(
                out,
                "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(kind(&r.kind)),
                esc(&r.size),
                esc(&r.reclaimable)
            );
        }
        let logs = f.log_bytes.map_or_else(|| "ölçülemedi".to_owned(), size);
        let _ = write!(
            out,
            "<tr><td>Konteyner kayıtları (log)</td><td>{logs}</td><td></td></tr></table>"
        );
    }
    if !f.volumes.is_empty() {
        out.push_str("<h3>En büyük kalıcı veriler</h3><table><tr><th>Sahibi</th><th>Boyut</th><th>Volume</th></tr>");
        for v in &f.volumes {
            let _ = write!(
                out,
                "<tr><td>{}</td><td>{}</td><td class=\"mono\">{}</td></tr>",
                owner(&v.name, v.workload.as_deref(), names),
                size(v.bytes),
                esc(&v.name)
            );
        }
        out.push_str("</table><p class=\"hint\">Kalıcı veriler müşterinin dosyaları ve veritabanlarıdır; buradan silinmez.</p>");
    }
    let big: Vec<String> = f
        .logs
        .iter()
        .filter(|(_, bytes)| *bytes >= 50_000_000)
        .map(|(id, bytes)| {
            let name = names.containers.get(id).unwrap_or(id);
            format!("<li><span class=\"grow\">{}</span>{}</li>", esc(name), size(*bytes))
        })
        .collect();
    if !big.is_empty() {
        let _ =
            write!(out, "<h3>Büyük kayıt dosyaları</h3><ul class=\"rows\">{}</ul>", big.concat());
    }
    format!("<div id=\"disk\">{}</div>", ui::card("Diski ne dolduruyor", "", &out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::host::{DfRow, VolumeUse};

    #[test]
    fn a_volume_names_its_owner_and_nothing_is_trusted() {
        let uuid = "flbawvnseg5zj0zlpcwlxphh";
        let facts = Facts {
            docker_df: vec![DfRow {
                kind: "Images".into(),
                size: "<b>".into(),
                ..DfRow::default()
            }],
            volumes: vec![
                VolumeUse {
                    name: "dv-shop-data".into(),
                    bytes: 2_000_000_000,
                    workload: Some("shop".into()),
                },
                VolumeUse { name: format!("{uuid}-pg"), bytes: 1_000_000, workload: None },
            ],
            logs: vec![("abc".into(), 90_000_000)],
            ..Facts::default()
        };
        let mut names = Names::default();
        names.resources.insert(uuid.into(), "<db>".into());
        let html = card(&facts, &names);
        assert!(html.contains("href=\"/workloads/shop\"") && html.contains("2.0 GB"));
        assert!(
            html.contains("&lt;db&gt;") && html.contains("&lt;b&gt;") && !html.contains("<db>")
        );
        assert!(
            html.contains("ölçülemedi") && html.contains("90 MB") && html.contains("id=\"disk\"")
        );
    }
}
