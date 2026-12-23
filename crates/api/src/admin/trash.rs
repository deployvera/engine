// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Çöp kutusu": what was deleted here in the last seven days, with "Geri al" and "Kalıcı sil".

use super::ops::Confirm;
use super::ops_routes::{audit, finish, gate, refusal};
use super::ops_view::{confirm_input, form};
use super::pages::esc;
use super::settings_routes::{Done, done, flash};
use super::ui::{card, dialog, empty};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::trash as undo;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use contract::trash::{self, Entry};
use serde::Deserialize;
use std::fmt::Write;

const TRASH: &str = "/settings/trash";
const KEEPS: &str = "Silinen uygulama, servis ve veritabanları 7 gün burada durur. Geri alınca \
    ayarlar, değişkenler, görevler ve yedek planı da gelir; yayın geçmişi ve ziyaret sayıları \
    gelmez. Süre dolunca yalnız bu kayıt silinir, diskteki veriler ve alınmış yedekler kalır.";

fn kind(entry: &Entry) -> &'static str {
    match entry.kind.as_str() {
        "database" => "veritabanı",
        "service" => "servis",
        _ => "uygulama",
    }
}

fn restore_form(csrf: &str, workload: &str, entry: i64) -> String {
    form(
        csrf,
        &format!("/workloads/{}/trash/{entry}/restore", esc(workload)),
        "<button class=\"primary\">Geri al</button>",
    )
}

fn view(csrf: &str, can: bool, list: &[Entry]) -> String {
    if list.is_empty() {
        return card("Çöp kutusu", KEEPS, &empty("Çöp kutusu boş."));
    }
    let mut out = String::from("<ul class=\"rows\">");
    for entry in list {
        let blocked = if entry.taken {
            "Bu adda yeni bir uygulama var. Önce onu silmeden geri alınamaz."
        } else if entry.data_unsure() {
            "Bu ad sonradan başka bir servis için kullanılmış; veriler karışmasın diye geri alınamaz."
        } else {
            ""
        };
        let mut buttons = String::new();
        if can {
            if blocked.is_empty() {
                buttons = restore_form(csrf, &entry.workload_id, entry.id);
            }
            let purge = format!("/workloads/{}/trash/{}/purge", esc(&entry.workload_id), entry.id);
            let inner = format!(
                "{}<button class=\"danger\">Kalıcı sil</button>",
                confirm_input(&entry.workload_id)
            );
            buttons.push_str(&dialog(
                &format!("trash-{}", entry.id),
                "quiet",
                "Kalıcı sil",
                &format!("{} kalıcı silinsin mi?", entry.workload_id),
                &format!(
                    "<p>Ayarları ve değişkenleri hemen silinir, bir daha geri alınamaz. Diskteki \
                     veriler ve alınmış yedekler silinmez.</p>{}",
                    form(csrf, &purge, &inner)
                ),
            ));
        }
        let whose = if entry.is_customer() { "müşterinin" } else { "bizim" };
        let tags = entry.spec.tags.iter().fold(String::new(), |mut tags, tag| {
            let _ = write!(tags, " <span class=\"tag\">{}</span>", esc(tag));
            tags
        });
        let note = if blocked.is_empty() {
            String::new()
        } else {
            format!("<br><small>{blocked}</small>")
        };
        let _ = write!(
            out,
            "<li><span class=\"grow\"><b class=\"mono\">{}</b> <span class=\"tag\">{}</span> \
             <span class=\"tag\">{whose}</span>{tags}<br><small>{} UTC, silen: {} \u{b7} {} gün \
             kaldı</small>{note}</span>{buttons}</li>",
            esc(&entry.workload_id),
            kind(entry),
            super::appinfo::when(&entry.deleted_at),
            esc(&entry.deleted_by),
            entry.days_left,
        );
    }
    out.push_str("</ul>");
    card("Çöp kutusu", KEEPS, &out)
}

/// `GET /settings/trash`.
pub async fn list(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<Done>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = trash::list(&client).await.map_err(failed)?;
    let body = flash(&query) + &view(&me.csrf, me.actor.allows(Scope::Write), &list);
    Ok(page(&me, "trash", "Çöp kutusu", &body))
}

/// The delete button of a workload; the caller did the checks. The answer offers the way back.
pub(super) async fn delete(admin: &Admin, me: &Signed, id: &str, path: &str) -> Response {
    let entry = match undo::delete(&admin.app, &me.actor, id).await {
        Ok(entry) => entry,
        Err(error) => return finish(admin, me, id, path, Err(error)).await,
    };
    audit(admin, me, path, 200).await;
    let mut body = format!("<p class=\"flash good\" role=\"status\">{} silindi.</p>", esc(id));
    if let Some(entry) = entry {
        let _ = write!(
            body,
            "<p>Yanlışlıkla sildiysen şimdi geri al. 7 gün boyunca \
             <a href=\"{TRASH}\">Çöp kutusu</a> sayfasından da geri alabilirsin.</p>{}",
            restore_form(&me.csrf, id, entry)
        );
    }
    body.push_str(
        "<p>Diskteki veriler silinmedi.</p><p><a href=\"/workloads\">Tüm kaynaklar</a></p>",
    );
    page(me, "workloads", "Silindi", &body)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TrashForm {
    confirm: String,
}

/// `POST /workloads/{id}/trash/{entry}/{restore|purge}`.
pub async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, entry, verb)): Path<(String, i64, String)>,
    Form(fields): Form<TrashForm>,
) -> Response {
    let confirm = match verb.as_str() {
        "restore" => Confirm::NotNeeded,
        "purge" => Confirm::Typed(&fields.confirm),
        _ => return not_found(&me),
    };
    if !contract::model::valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/trash/{entry}/{verb}");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, confirm, &path).await {
        return response;
    }
    if verb == "purge" {
        let outcome = purge(&admin, &id, entry).await.map(|()| "trash_purged");
        return done(&admin, &me, &path, TRASH, outcome).await;
    }
    match restore(&admin, &me, &id, entry).await {
        Ok(undone) if undone.left_out.is_empty() && undone.deploying => {
            finish(&admin, &me, &id, &path, Ok("undeleted")).await
        }
        Ok(undone) => {
            audit(&admin, &me, &path, 200).await;
            page(&me, "trash", "Geri alındı", &restored(&id, &undone))
        }
        Err(error) if error.status() == StatusCode::NOT_FOUND => {
            audit(&admin, &me, &path, 404).await;
            refusal(&me, error.status(), error.detail(), "")
        }
        Err(error) => done(&admin, &me, &path, TRASH, Err(error)).await,
    }
}

async fn find(admin: &Admin, id: &str, entry: i64) -> Result<Entry, ApiError> {
    let client = admin.app.pool.get().await?;
    let found = trash::get(&client, entry).await?.filter(|found| found.workload_id == id);
    found.ok_or_else(|| ApiError::not_found(undo::GONE))
}

async fn restore(
    admin: &Admin,
    me: &Signed,
    id: &str,
    entry: i64,
) -> Result<undo::Undone, ApiError> {
    undo::restore(&admin.app, &me.actor, &find(admin, id, entry).await?).await
}

async fn purge(admin: &Admin, id: &str, entry: i64) -> Result<(), ApiError> {
    find(admin, id, entry).await?;
    let client = admin.app.pool.get().await?;
    if trash::discard(&client, entry).await? {
        Ok(())
    } else {
        Err(ApiError::not_found(undo::GONE))
    }
}

fn restored(id: &str, undone: &undo::Undone) -> String {
    let state = if undone.deploying {
        "Yeniden yayınlanıyor."
    } else {
        "Şu anda çalışmıyor. Çalıştırmak için sayfasından Başlat ya da Yayınla düğmesine bas."
    };
    let mut out =
        format!("<p class=\"flash good\" role=\"status\">{} geri alındı. {state}</p>", esc(id));
    if !undone.left_out.is_empty() {
        out.push_str("<h2>Geri gelmeyenler</h2><ul>");
        for line in &undone.left_out {
            let _ = write!(out, "<li>{}</li>", esc(line));
        }
        out.push_str("</ul>");
    }
    let _ = write!(out, "<p><a href=\"/workloads/{0}\">{0} sayfasını aç</a></p>", esc(id));
    out
}
