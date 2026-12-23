// SPDX-License-Identifier: FSL-1.1-ALv2
//! "İmaj depoları": logins for private image registries. Every change goes through the `/v1`
//! handlers of `crate::registries`; the password is only ever sent in.

use super::ops_view::form;
use super::pages::esc;
use super::parts_view::plain;
use super::settings_routes::{Done, admin_only, done, flash};
use super::ui::{card, dialog, empty, icon};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::registries as v1;
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::response::Response;
use contract::registries::{self, Registry};
use serde::Deserialize;
use std::fmt::Write;

const REGISTRIES: &str = "/settings/registries";
const NO_KEY: &str = "Sunucuda şifreleme anahtarı (ENGINE_SECRET_KEY_FILE) tanımlı değil. Parola \
                      şifresiz saklanmasın diye giriş kaydedilmez. Önce anahtarı tanımla.";

fn view(csrf: &str, can: bool, has_key: bool, list: &[Registry]) -> String {
    let mut out = String::new();
    if can && has_key {
        let inner = "<label>Adres<input name=\"host\" required maxlength=\"260\" autocomplete=\"off\" \
             placeholder=\"ghcr.io\"></label>\
             <label>Kullanıcı adı<input name=\"username\" required maxlength=\"255\" autocomplete=\"off\"></label>\
             <label>Parola veya erişim anahtarı<input type=\"password\" name=\"password\" required \
             autocomplete=\"new-password\"></label>\
             <label class=\"tick\"><input type=\"checkbox\" name=\"for_customers\"> Müşteri \
             uygulamalarında da kullan</label>\
             <p>Coolify'dan aktarılanlar ve deneme derlemeleri de müşteri uygulamasıdır. Müşteriler kendi derleme dosyasını yazar. Bunu işaretlersen her müşteri bu girişin \
             açtığı bütün özel imajları kullanabilir.</p>\
             <button class=\"primary\">Kaydet</button>";
        let add = dialog(
            "registry-new",
            "primary",
            &format!("{} Giriş ekle", icon("plus")),
            "Giriş ekle",
            &format!(
                "<p>Docker Hub için adres docker.io. Aynı adres varsa girişi değişir. Parola bir \
                 daha gösterilmez.</p>{}",
                form(csrf, REGISTRIES, inner)
            ),
        );
        let _ = write!(out, "<div class=\"acts\">{add}</div>");
    } else if can {
        let _ = write!(out, "<p class=\"note\">{NO_KEY}</p>");
    }
    if list.is_empty() {
        out.push_str(&empty("Kayıtlı giriş yok. Herkese açık imajlar için gerekmez."));
    } else {
        out.push_str("<ul class=\"rows\">");
    }
    for (index, one) in list.iter().enumerate() {
        let mut buttons = String::new();
        if can {
            let act = |verb: &str| format!("{REGISTRIES}/{}/{verb}", esc(&one.host));
            buttons = form(csrf, &act("test"), "<button class=\"quiet\">Dene</button>");
            buttons.push_str(&dialog(
                &format!("registry-del-{index}"),
                "quiet",
                "Sil",
                &format!("{} girişi silinsin mi?", one.host),
                &format!(
                    "<p>Çalışan uygulamalar etkilenmez. Buradaki özel imajları kullanan \
                     uygulamaların sonraki yayını başarısız olur.</p>{}",
                    form(csrf, &act("delete"), "<button class=\"danger\">Sil</button>")
                ),
            ));
        }
        let who = if one.for_customers { "müşteriler dahil" } else { "müşterilere kapalı" };
        let _ = write!(
            out,
            "<li><span class=\"grow\"><b class=\"mono\">{}</b> <span class=\"tag\">{who}</span><br>\
             <small>{} \u{b7} {} UTC</small></span>{buttons}</li>",
            esc(&one.host),
            esc(&one.username),
            super::appinfo::when(&one.updated_at),
        );
    }
    if !list.is_empty() {
        out.push_str("</ul>");
    }
    card(
        "Özel imaj depoları",
        "Özel imajlar bu girişlerle indirilir: hazır imajla çalışan uygulamalar ve Dockerfile'daki FROM satırları. Parola şifreli saklanır.",
        &out,
    )
}

/// `GET /settings/registries`. Hosts and user names are for `admin` only, as in `/v1`.
pub async fn list(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<Done>,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Admin) {
        let body = "<p>Bu sayfa için admin yetkisi gerekir.</p>";
        let mut response = page(&me, "registries", "İmaj depoları", body);
        *response.status_mut() = axum::http::StatusCode::FORBIDDEN;
        return Ok(response);
    }
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = registries::list(&client).await.map_err(failed)?;
    let body = flash(&query) + &view(&me.csrf, true, contract::secret::has_key(), &list);
    Ok(page(&me, "registries", "İmaj depoları", &body))
}

/// No `Debug`: it holds the password.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct LoginForm {
    host: String,
    username: String,
    password: String,
    /// Not empty: ticked.
    for_customers: String,
}

pub async fn add(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<LoginForm>,
) -> Response {
    if let Err(response) = admin_only(&admin, &me, REGISTRIES).await {
        return response;
    }
    let input = v1::LoginInput {
        username: fields.username.trim().to_owned(),
        password: fields.password.trim().to_owned(),
        for_customers: !fields.for_customers.is_empty(),
    };
    let outcome = if contract::secret::has_key() {
        v1::put(State(admin.app.clone()), Path(fields.host), Json(input)).await
    } else {
        Err(ApiError::conflict(NO_KEY))
    };
    done(&admin, &me, REGISTRIES, REGISTRIES, outcome.map(|_| "registry_saved")).await
}

/// `POST /settings/registries/{host}/{test|delete}`.
pub async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((host, verb)): Path<(String, String)>,
) -> Response {
    let known = ["test", "delete"].contains(&verb.as_str());
    if !known || registries::check(&host, "x", "x").is_err() {
        return not_found(&me);
    }
    let path = format!("{REGISTRIES}/{host}/{verb}");
    if let Err(response) = admin_only(&admin, &me, &path).await {
        return response;
    }
    let app = State(admin.app.clone());
    let outcome = if verb == "test" {
        v1::test(app, Path(host)).await.map(|_| "registry_works")
    } else {
        v1::remove(app, Path(host)).await.map(|_| "registry_removed")
    };
    done(&admin, &me, &path, REGISTRIES, outcome.map_err(plain)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_key_there_is_no_form_and_the_reason_is_shown() {
        let html = view("tok", true, false, &[]);
        assert!(!html.contains("<form") && html.contains("ENGINE_SECRET_KEY_FILE"));
        assert!(view("tok", true, true, &[]).contains("name=\"password\""));
        assert!(!view("tok", false, true, &[]).contains("<form"));
    }
}
