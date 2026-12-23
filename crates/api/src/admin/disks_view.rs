// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Diskler" tab: what a workload keeps on disk, how big it is, and for an administrator a
//! read-only look inside. Sizes and directories are read when a page is opened, never on a timer.

use super::ops_routes::{can, refusal};
use super::ops_view::{Tab, shell};
use super::pages::esc;
use super::parts_view::plain;
use super::ui::{card, empty};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::{Scope, record};
use crate::error::ApiError;
use crate::node::{self, Inside, Volume};
use axum::extract::{Extension, Path, Query, State};
use axum::http::Method;
use axum::response::{IntoResponse, Response};
use contract::model::{Workload, valid_workload_id};
use contract::requests::{Listing, MAX_ENTRIES, MAX_FILE_BYTES, check_path};
use contract::store;
use std::fmt::Write;

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} bayt"),
        1024..1_048_576 => format!("{} KB", bytes / 1024),
        _ => super::host::megabytes(bytes),
    }
}

/// A value of a query string.
pub(super) fn query(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn section(look: bool, w: &Workload, volumes: &[Volume]) -> String {
    const HINT: &str = "Uygulamanın yayınlar arasında silinmeyen dosyaları. Boyutlar sayfa \
                        açılırken ölçülür.";
    if volumes.is_empty() {
        // The disks of a Compose workload are read from its live release.
        let none = if w.spec.compose.is_some() && w.current_release.is_none() {
            "Diskler ilk yayından sonra burada görünür."
        } else {
            "Bu uygulamanın kalıcı diski yok. Yazdığı dosyalar bir sonraki yayında silinir."
        };
        return card("Diskler", HINT, &empty(none));
    }
    let mut out = String::from("<ul class=\"rows\">");
    for volume in volumes {
        let bytes = volume.bytes.map_or_else(|| "boyutu ölçülemedi".to_owned(), size);
        let backup = match &volume.last_backup {
            Some(at) => format!("son yedek {} UTC", super::appinfo::when(at)),
            None if w.spec.compose.is_some() => {
                "otomatik yedeği yok (çok parçalı uygulamalarda desteklenmiyor)".to_owned()
            }
            None => format!(
                "henüz yedeği yok, <a href=\"/workloads/{}?tab=backups\">yedek al</a>",
                esc(&w.id)
            ),
        };
        let open = if look {
            let at = format!("/workloads/{}/volumes/{}", esc(&w.id), esc(&volume.name));
            format!("<a class=\"btn quiet\" href=\"{at}\">Dosyalara bak</a>")
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "<li><span class=\"grow\"><b>{}</b> <small>{bytes}</small><br><small>\
             <span class=\"mono\">{}</span> \u{b7} {backup}</small></span>{open}</li>",
            esc(&volume.name),
            esc(&volume.places.join(", ")),
        );
    }
    out.push_str("</ul>");
    card("Diskler", HINT, &out)
}

/// The path as links, each to its own directory.
fn trail(base: &str, volume: &str, path: &str) -> String {
    let mut out = format!("<p class=\"trail mono\"><a href=\"{base}\">{}</a>", esc(volume));
    let mut so_far = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if !so_far.is_empty() {
            so_far.push('/');
        }
        so_far.push_str(part);
        let _ = write!(out, " / <a href=\"{base}?path={}\">{}</a>", query(&so_far), esc(part));
    }
    out + "</p>"
}

fn listing(w: &str, volume: &str, path: &str, found: &Listing) -> String {
    let base = format!("/workloads/{}/volumes/{}", esc(w), esc(volume));
    let mut out = trail(&base, volume, path);
    if found.entries.is_empty() {
        out.push_str(&empty("Bu klasör boş."));
    } else {
        out.push_str("<ul class=\"rows\">");
    }
    for entry in &found.entries {
        let at =
            if path.is_empty() { entry.name.clone() } else { format!("{path}/{}", entry.name) };
        // A name the server would refuse is shown without a link.
        let reachable = check_path(&at).is_ok();
        let name = esc(&entry.name);
        let (face, note) = match entry.kind.as_str() {
            "dir" if reachable => {
                (format!("<a href=\"{base}?path={}\">{name}/</a>", query(&at)), "klasör".to_owned())
            }
            "file" if reachable && entry.bytes <= MAX_FILE_BYTES => (
                format!("<a href=\"{base}/file?path={}\" download>{name}</a>", query(&at)),
                size(entry.bytes),
            ),
            "file" => (name, format!("{}, buradan indirilemez", size(entry.bytes))),
            "link" => (name, "kısayol, açılmaz".to_owned()),
            _ => (name, "açılamaz".to_owned()),
        };
        let _ =
            write!(out, "<li><span class=\"mono grow\">{face}</span><small>{note}</small></li>");
    }
    if !found.entries.is_empty() {
        out.push_str("</ul>");
    }
    if found.more {
        let _ = write!(
            out,
            "<p class=\"note\">Klasörde {MAX_ENTRIES} öğeden fazlası var; yalnız bir kısmı görünüyor.</p>"
        );
    }
    let hint = "Salt okunur: buradan hiçbir şey değişmez. Dosyaya basınca iner (en çok 5 MB) ve \
                indirme kayıt defterine yazılır.";
    card("Dosyalar", hint, &out)
}

/// Looking into a volume needs `admin`; a refusal is an audit row like any other.
async fn admin_only(admin: &Admin, me: &Signed, id: &str, path: &str) -> Result<(), Response> {
    if !valid_workload_id(id) {
        return Err(not_found(me));
    }
    if me.actor.allows(Scope::Admin) {
        return Ok(());
    }
    let refused = ApiError::forbidden_because("Disklerin içine bakmak için admin yetkisi gerekir.");
    record(&admin.app, &me.actor.name, &Method::GET, path, refused.status().as_u16()).await;
    Err(refusal(me, refused.status(), refused.detail(), id))
}

/// `GET /workloads/{id}/volumes/{volume}?path=`.
pub async fn browse(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, volume)): Path<(String, String)>,
    Query(inside): Query<Inside>,
) -> Result<Response, Response> {
    admin_only(&admin, &me, &id, &format!("/workloads/{id}/volumes")).await?;
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    drop(client);
    let path = inside.path.clone();
    let target = Path((id.clone(), volume.clone()));
    let list = node::volume_files(State(admin.app.clone()), target, Query(inside)).await;
    let list = list.map_err(plain).map_err(|e| refusal(&me, e.status(), e.detail(), &id))?;
    let content = listing(&id, &volume, &path, &list.0);
    let body = shell(&me.csrf, can(&me), &found, Tab::Volumes, "", &content);
    Ok(page(&me, "projects", &format!("{id}: {volume}"), &body))
}

/// `GET /workloads/{id}/volumes/{volume}/file?path=`: a download, audited by the `/v1` handler.
pub async fn download(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, volume)): Path<(String, String)>,
    Query(inside): Query<Inside>,
) -> Response {
    if let Err(response) = admin_only(&admin, &me, &id, &format!("/workloads/{id}/volumes")).await {
        return response;
    }
    let target = Path((id.clone(), volume));
    let app = State(admin.app.clone());
    match node::volume_file(app, Extension(me.actor.clone()), target, Query(inside)).await {
        Ok(response) => response.into_response(),
        Err(error) => {
            let error = plain(error);
            refusal(&me, error.status(), error.detail(), &id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::requests::Entry;

    #[test]
    fn odd_names_are_escaped_and_links_and_large_files_have_no_link() {
        let entry = |name: &str, kind: &str, bytes| Entry {
            name: name.into(),
            kind: kind.into(),
            bytes,
            modified: 0,
        };
        let found = Listing {
            entries: vec![
                entry("a b", "dir", 0),
                entry("<b>&.txt", "file", 10),
                entry("big", "file", MAX_FILE_BYTES + 1),
                entry("out", "link", 3),
                entry("x\ny", "file", 1),
            ],
            more: true,
        };
        let html = listing("app", "data", "d", &found);
        assert!(html.contains("?path=d/a%20b\"") && html.contains("?path=d/%3Cb%3E%26.txt\""));
        assert!(!html.contains("<b>&.txt") && html.contains("yalnız bir kısmı"));
        assert_eq!(html.matches("/file?path=").count(), 1, "{html}");
    }
}
