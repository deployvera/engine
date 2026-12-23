// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Yedek hedefi": the bucket that copies of backups go to (`contract::offsite`), and the button
//! that queues the copy of one backup. The secret key is only ever sent in.

use super::backups_view::size;
use super::ops::Confirm;
use super::ops_routes::{finish, gate};
use super::ops_view::form;
use super::pages::esc;
use super::settings_routes::{Done, admin_only, done, flash};
use super::ui::{card, dialog, dot};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use axum::Router;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use builder::s3::{self, Bucket};
use contract::model::valid_workload_id;
use contract::offsite::{self, Failing, Target};
use contract::store::Error;
use serde::Deserialize;
use std::fmt::Write;
use std::time::Duration;

pub(super) const PAGE: &str = "/settings/backup-target";
const NO_KEY: &str = "Sunucuda şifreleme anahtarı (ENGINE_SECRET_KEY_FILE) tanımlı değil. Kopyalar \
                      bu anahtarla şifrelenir, gizli anahtar da onunla saklanır. Önce anahtarı \
                      tanımla, sonra bu sayfayı doldur.";
const NO_TARGET: &str = "Önce yedek hedefini kaydet.";
/// Of the whole test, its retries included.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) fn routes() -> Router<Admin> {
    Router::new()
        .route(PAGE, get(show).post(save))
        .route("/settings/backup-target/{verb}", post(verb))
        .route("/workloads/{id}/backups/{backup}/copy", post(copy))
}

/// What the page shows beside the form.
struct Look<'a> {
    target: Option<&'a Target>,
    /// Copies in the bucket, their bytes, copies still to be made.
    totals: (i64, i64, i64),
    failing: Option<&'a Failing>,
    has_key: bool,
}

fn status(shown: &Look) -> String {
    let (copies, bytes, open) = shown.totals;
    let mut out = String::new();
    if let Some(failing) = shown.failing {
        let _ = write!(
            out,
            "<p class=\"bad\" role=\"alert\">{} uygulamanın son yedeği uzağa kopyalanamadı: {}</p>",
            failing.count,
            esc(&failing.error)
        );
    }
    let state = if copies == 0 {
        dot("mute", "Henüz uzakta kopya yok")
    } else {
        format!("{} {copies} kopya, {}", dot("ok", "Uzakta"), size(bytes))
    };
    let _ = write!(out, "<p>{state}</p>");
    if open > 0 {
        let _ = write!(out, "<p>{open} yedek kopyalanmayı bekliyor.</p>");
    }
    out
}

fn fields(target: Option<&Target>) -> String {
    let of = |get: fn(&Target) -> &str| esc(target.map_or("", get));
    let (required, hint) = match target {
        None => ("required", ""),
        Some(_) => ("", " placeholder=\"Değişmeyecekse boş bırak\""),
    };
    format!(
        "<label>Adres (endpoint)<input name=\"endpoint\" value=\"{}\" required maxlength=\"260\" \
         autocomplete=\"off\" spellcheck=\"false\" placeholder=\"https://...\"></label>\
         <p class=\"hint\">Cloudflare R2: <code>https://HESAP_NO.r2.cloudflarestorage.com</code>. \
         Backblaze B2: <code>https://s3.BÖLGE.backblazeb2.com</code>. \
         AWS: <code>https://s3.BÖLGE.amazonaws.com</code>.</p>\
         <label>Bölge<input name=\"region\" value=\"{}\" required maxlength=\"64\" \
         autocomplete=\"off\" spellcheck=\"false\"></label>\
         <p class=\"hint\">R2 için <code>auto</code>, MinIO için <code>us-east-1</code>. \
         Diğerlerinde adresteki bölge.</p>\
         <label>Kova (bucket)<input name=\"bucket\" value=\"{}\" required maxlength=\"63\" \
         autocomplete=\"off\" spellcheck=\"false\"></label>\
         <label>Klasör (boş kalabilir)<input name=\"prefix\" value=\"{}\" maxlength=\"200\" \
         autocomplete=\"off\" spellcheck=\"false\"></label>\
         <label>Erişim anahtarı kimliği<input name=\"access_key\" value=\"{}\" required \
         maxlength=\"256\" autocomplete=\"off\" spellcheck=\"false\"></label>\
         <label>Gizli anahtar<input type=\"password\" name=\"secret_key\" maxlength=\"256\" \
         autocomplete=\"new-password\" {required}{hint}></label>\
         <p class=\"hint\">Yalnız bu kova için okuma, yazma ve silme izni olan bir anahtar aç.</p>\
         <label>Uzakta kaç gün kalsın<input name=\"keep_days\" value=\"{}\" required \
         inputmode=\"numeric\" autocomplete=\"off\"></label>\
         <p class=\"hint\">0: hiç silinmez. Başka bir sayı yazarsan daha eski kopyalar kovadan \
         kalıcı olarak silinir, her uygulamanın en yeni kopyası yine de kalır.</p>\
         <button class=\"primary\">Kaydet</button>",
        of(|t| &t.endpoint),
        of(|t| &t.region),
        of(|t| &t.bucket),
        of(|t| &t.prefix),
        of(|t| &t.access_key),
        target.map_or(0, |t| t.keep_days),
    )
}

fn view(csrf: &str, shown: &Look) -> String {
    let mut out = String::new();
    if shown.target.is_some() {
        let test = form(
            csrf,
            &format!("{PAGE}/test"),
            "<button class=\"primary\">Bağlantıyı dene</button>",
        );
        let delete = dialog(
            "backup-target-delete",
            "quiet",
            "Hedefi kaldır",
            "Yedek hedefi kaldırılsın mı?",
            &format!(
                "<p>Bundan sonra uzağa kopya alınmaz. Kovadaki kopyalar silinmez, ama aynı hedefi \
                 yeniden kaydetmeden buradan geri yüklenemez.</p>{}",
                form(csrf, &format!("{PAGE}/delete"), "<button class=\"danger\">Kaldır</button>")
            ),
        );
        let _ = write!(out, "{}<div class=\"acts\">{test}{delete}</div>", status(shown));
    }
    if !shown.has_key {
        let _ = write!(out, "<p class=\"note\">{NO_KEY}</p>");
        return card("Yedek hedefi", INTRO, &out);
    }
    let _ = write!(
        out,
        "<p class=\"note\"><b>Şifreleme anahtarını sunucunun dışında da sakla.</b> Kopyalar \
         ENGINE_SECRET_KEY_FILE dosyasındaki anahtarla şifrelenir. Sunucu kaybolur ve o dosyanın \
         başka yerde kopyası olmazsa kovadaki yedekler açılamaz. Dosyayı bir parola yöneticisine \
         koy, kovanın içine koyma.</p>{}",
        form(csrf, PAGE, &fields(shown.target))
    );
    card("Yedek hedefi", INTRO, &out)
}

const INTRO: &str = "Alınan her yedek şifrelenip S3 uyumlu bir depoya da kopyalanır: AWS S3, \
                     Cloudflare R2, Backblaze B2, MinIO. Kaydettikten sonra alınan yedekler \
                     kendiliğinden gider; eskiler için uygulamanın Yedekler sekmesinde “Uzağa \
                     kopyala” düğmesi var.";

/// `GET /settings/backup-target`, for `admin` only: it names the bucket and the key.
async fn show(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<Done>,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Admin) {
        let body = "<p>Bu sayfa için admin yetkisi gerekir.</p>";
        let mut response = page(&me, "backup-target", "Yedek hedefi", body);
        *response.status_mut() = axum::http::StatusCode::FORBIDDEN;
        return Ok(response);
    }
    let client = admin.app.pool.get().await.map_err(failed)?;
    let target = offsite::shown(&client).await.map_err(failed)?;
    let failing = offsite::failing(&client).await.map_err(failed)?;
    let shown = Look {
        target: target.as_ref(),
        totals: offsite::totals(&client).await.map_err(failed)?,
        failing: failing.as_ref(),
        has_key: contract::secret::has_key(),
    };
    let body = flash(&query) + &view(&me.csrf, &shown);
    Ok(page(&me, "backup-target", "Yedek hedefi", &body))
}

/// No `Debug`: it holds the secret key.
#[derive(Default, Deserialize)]
#[serde(default)]
struct TargetForm {
    endpoint: String,
    region: String,
    bucket: String,
    prefix: String,
    access_key: String,
    /// Empty: the stored one stays.
    secret_key: String,
    keep_days: String,
}

/// The stored target with its secret, in words when the key does not open it.
async fn stored(client: &tokio_postgres::Client) -> Result<Option<Target>, ApiError> {
    offsite::target(client).await.map_err(|error| match error {
        Error::Data(_) => ApiError::conflict(
            "Kayıtlı gizli anahtar açılamadı: şifreleme anahtarı değişmiş. Gizli anahtarı yeniden \
             yaz.",
        ),
        other => other.into(),
    })
}

async fn put(admin: &Admin, fields: TargetForm) -> Result<&'static str, ApiError> {
    if !contract::secret::has_key() {
        return Err(ApiError::conflict(NO_KEY));
    }
    let client = admin.app.pool.get().await?;
    let typed = fields.secret_key.trim();
    let secret_key = if typed.is_empty() {
        stored(&client).await?.map(|target| target.secret_key).unwrap_or_default()
    } else {
        typed.to_owned()
    };
    let target = Target {
        endpoint: fields.endpoint.trim().trim_end_matches('/').to_ascii_lowercase(),
        region: fields.region.trim().to_owned(),
        bucket: fields.bucket.trim().to_owned(),
        prefix: fields.prefix.trim().trim_matches('/').to_owned(),
        access_key: fields.access_key.trim().to_owned(),
        secret_key,
        keep_days: fields.keep_days.trim().parse().map_err(|_| {
            ApiError::bad_request("Uzakta saklama süresi 0 ile 3650 gün arasında bir sayı olmalı.")
        })?,
    };
    s3::check(&target, admin.database.offsite_allow_private).map_err(ApiError::bad_request)?;
    offsite::put(&client, &target).await?;
    Ok("target_saved")
}

async fn save(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<TargetForm>,
) -> Response {
    if let Err(response) = admin_only(&admin, &me, PAGE).await {
        return response;
    }
    let outcome = put(&admin, fields).await;
    done(&admin, &me, PAGE, PAGE, outcome).await
}

async fn test(admin: &Admin) -> Result<&'static str, ApiError> {
    let client = admin.app.pool.get().await?;
    let target = stored(&client).await?.ok_or_else(|| ApiError::conflict(NO_TARGET))?;
    drop(client);
    let refused = |reason: String| ApiError::conflict(format!("Bağlantı çalışmıyor. {reason}"));
    let bucket = Bucket::new(target, admin.database.offsite_allow_private)
        .map_err(|problem| refused(problem.to_string()))?;
    tokio::time::timeout(PROBE_TIMEOUT, bucket.probe())
        .await
        .map_err(|_| refused("Depolama hizmeti zamanında yanıt vermedi.".into()))?
        .map_err(refused)?;
    Ok("target_works")
}

/// `POST /settings/backup-target/{test|delete}`.
async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(verb): Path<String>,
) -> Response {
    if !["test", "delete"].contains(&verb.as_str()) {
        return not_found(&me);
    }
    let path = format!("{PAGE}/{verb}");
    if let Err(response) = admin_only(&admin, &me, &path).await {
        return response;
    }
    let outcome = async {
        if verb == "test" {
            return test(&admin).await;
        }
        match offsite::remove(&*admin.app.pool.get().await?).await? {
            true => Ok("target_removed"),
            false => Err(ApiError::conflict(NO_TARGET)),
        }
    }
    .await;
    done(&admin, &me, &path, PAGE, outcome).await
}

/// `POST /workloads/{id}/backups/{backup}/copy`: queues the copy, also after it was given up.
async fn copy(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, backup)): Path<(String, i64)>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/backups/{backup}/copy");
    let checked = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await;
    if let Err(response) = checked {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        if offsite::request_copy(&client, &id, backup).await? {
            return Ok("backup_copying");
        }
        Err(ApiError::conflict(
            "Kopyalanacak bir şey yok: yedek hedefi tanımlı değil, dosya bu sunucuda yok ya da \
             kopyası zaten var.",
        ))
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            endpoint: "https://s3.example.com".into(),
            region: "auto".into(),
            bucket: "copies".into(),
            prefix: "a/b".into(),
            access_key: "key-id".into(),
            secret_key: "must-not-be-shown".into(),
            keep_days: 30,
        }
    }

    #[test]
    fn the_secret_is_never_shown_and_the_warning_about_the_key_always_is() {
        let target = target();
        let failing = Failing { count: 2, error: "<b>".into() };
        let shown = Look {
            target: Some(&target),
            totals: (3, 5 << 20, 1),
            failing: Some(&failing),
            has_key: true,
        };
        let html = view("tok", &shown);
        assert!(!html.contains("must-not-be-shown") && !html.contains("<b><"));
        for needle in ["value=\"copies\"", "value=\"30\"", "/test", "/delete", "2 uygulamanın"] {
            assert!(html.contains(needle), "{needle}");
        }
        assert!(html.contains("sunucunun dışında da sakla"));
    }

    #[test]
    fn without_a_key_there_is_no_form() {
        let mut shown = Look { target: None, totals: (0, 0, 0), failing: None, has_key: false };
        let html = view("tok", &shown);
        assert!(!html.contains("<form") && html.contains("ENGINE_SECRET_KEY_FILE"));
        shown.has_key = true;
        let html = view("tok", &shown);
        assert!(html.contains("name=\"secret_key\"") && !html.contains("Bağlantıyı dene"));
    }
}
