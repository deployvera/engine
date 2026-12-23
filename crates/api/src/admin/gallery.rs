// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Hazır servisler": well-known open-source services, installed from a name and a domain. Each one
//! is a folder of `templates/` (a Compose text and what to ask), built into the binary. Installing
//! makes an ordinary stored-text Compose workload through the same handler as the raw form, with
//! its variables in one statement, and queues a deploy.

use super::ops::Confirm;
use super::ops_routes::{audit, finish, gate, refusal, typed};
use super::pages::{alert, csrf_field, esc};
use super::ui::{card, empty};
use super::{Admin, Signed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::{lifecycle, workloads};
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use contract::model::{ComposeRoute, valid_host, valid_workload_id};
use contract::secret;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::LazyLock;

/// The first line of an installed text, so the Servis tab finds the notes again.
const MARKER: &str = "# hazır servis: ";
const CATEGORIES: [&str; 7] = [
    "Web sitesi",
    "Ekip çalışması",
    "Veri ve analiz",
    "İzleme",
    "Otomasyon",
    "Yazılım",
    "Güvenlik",
];
const NO_KEY: &str = "Sunucuda şifreleme anahtarı (ENGINE_SECRET_KEY_FILE) tanımlı değil. Bu \
    servisin parolaları yalnız şifreli saklanır; önce anahtarı tanımla.";
/// Said after every installation: volume backups do not cover Compose workloads.
const NO_BACKUP: &str = "Motorun yedek özelliği bu servisin disklerini kapsamıyor: aşağıda \
    yazan verileri ayrıca yedeklemen gerekir.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    name: String,
    category: String,
    summary: String,
    site: String,
    service: String,
    port: u16,
    vars: Vec<Var>,
    notes: Vec<String>,
    licence: Option<String>,
    /// Where the image, tag, port, volumes, variables and health check were read, and when.
    #[cfg_attr(not(test), allow(dead_code))]
    sources: Vec<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    checked: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "lowercase")]
enum Var {
    /// Random, made here, never shown.
    Generated { name: String },
    /// What only a person knows; `input` is the field's type.
    Asked { name: String, label: String, input: String, min: usize },
    /// Stored as a variable so it can be changed later; `{domain}` is filled in.
    Fixed { name: String, value: String },
}

pub struct Template {
    key: &'static str,
    compose: &'static str,
    meta: Meta,
}

macro_rules! templates {
    ($($key:literal),* $(,)?) => {
        [$(($key,
            include_str!(concat!("templates/", $key, "/compose.yml")),
            include_str!(concat!("templates/", $key, "/meta.json")))),*]
    };
}

static TEMPLATES: LazyLock<Vec<Template>> = LazyLock::new(|| {
    let files = templates![
        "wordpress",
        "ghost",
        "directus",
        "listmonk",
        "nextcloud",
        "mattermost",
        "nocodb",
        "memos",
        "umami",
        "plausible",
        "metabase",
        "uptime-kuma",
        "glitchtip",
        "grafana",
        "n8n",
        "gitea",
        "meilisearch",
        "vaultwarden",
    ];
    files
        .into_iter()
        .map(|(key, compose, meta)| Template {
            key,
            compose,
            // Embedded files, parsed by a test: cannot fail in a released binary.
            meta: serde_json::from_str(meta).expect(key),
        })
        .collect()
});

pub fn find(key: &str) -> Option<&'static Template> {
    TEMPLATES.iter().find(|t| t.key == key)
}

/// The sum of the services' `mem_limit` lines, in MB.
fn memory_mb(compose: &str) -> u64 {
    let limits = compose.lines().filter_map(|line| line.trim().strip_prefix("mem_limit: "));
    limits
        .filter_map(|limit| {
            let (number, unit) = limit.split_at(limit.len().checked_sub(1)?);
            Some(number.parse::<u64>().ok()? * if unit == "g" { 1024 } else { 1 })
        })
        .sum()
}

fn memory_word(mb: u64) -> String {
    if mb < 1024 {
        format!("{mb} MB")
    } else {
        format!("{} GB", format!("{:.1}", mb as f64 / 1024.0).replace(".0", "").replace('.', ","))
    }
}

impl Template {
    /// What the raw form is filled with, for someone who wants to change the text first:
    /// `(text, route without the domain, variable lines)`.
    pub fn raw(&self) -> (String, String, String) {
        let env = self.meta.vars.iter().map(|var| match var {
            Var::Generated { name } | Var::Asked { name, .. } => format!("{name}="),
            Var::Fixed { name, value } => format!("{name}={}", value.replace("{domain}", "")),
        });
        (
            self.text(),
            format!("{}:{} ", self.meta.service, self.meta.port),
            env.collect::<Vec<_>>().join("\n"),
        )
    }

    fn text(&self) -> String {
        format!("{MARKER}{}\n{}", self.key, self.compose)
    }

    fn has_secrets(&self) -> bool {
        self.meta.vars.iter().any(|var| match var {
            Var::Generated { .. } => true,
            Var::Asked { input, .. } => input == "password",
            Var::Fixed { .. } => false,
        })
    }

    /// The variables of an installation. The message names the field, never what is in it.
    fn variables(
        &self,
        domain: &str,
        typed: &BTreeMap<String, String>,
    ) -> Result<Vec<(String, String)>, ApiError> {
        let mut out = Vec::new();
        for var in &self.meta.vars {
            out.push(match var {
                Var::Generated { name } => (name.clone(), random()?),
                Var::Fixed { name, value } => (name.clone(), value.replace("{domain}", domain)),
                Var::Asked { name, label, input, min } => {
                    let value = typed.get(name).map_or("", String::as_str);
                    let wrong = if value.chars().count() < *min {
                        Some(format!("{label}: en az {min} karakter yaz"))
                    } else if value.len() > 200 || value.chars().any(char::is_control) {
                        Some(format!("{label}: çok uzun veya geçersiz karakter içeriyor"))
                    } else if input == "email" && !value.contains('@') {
                        Some(format!("{label}: geçerli bir e-posta adresi yaz"))
                    } else {
                        None
                    };
                    if let Some(wrong) = wrong {
                        return Err(ApiError::bad_request(wrong));
                    }
                    (name.clone(), value.to_owned())
                }
            });
        }
        Ok(out)
    }
}

/// 64 hex digits: needs no quoting in a connection URL, long enough for every service here.
fn random() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A domain as a person types it: a bare name with a dot, no scheme, path or wildcard.
fn domain_of(typed: &str) -> Result<String, ApiError> {
    let domain = typed.trim().trim_end_matches('.').to_ascii_lowercase();
    if valid_host(&domain) && domain.contains('.') && !domain.starts_with('*') {
        return Ok(domain);
    }
    Err(ApiError::bad_request(
        "alan adı yalnız adın kendisi olmalı (https:// ve / olmadan), örneğin n8n.sirketin.com",
    ))
}

fn fold(text: &str) -> String {
    text.chars()
        .flat_map(|c| if c == 'İ' { 'i'.to_lowercase() } else { c.to_lowercase() })
        .collect()
}

/// The cards, filtered by `q` and `kat` on the server; `kolay.js` also filters while typing.
pub fn list(q: &str, category: &str) -> String {
    let mut out = String::from(
        "<h1>Hazır servisler</h1><p class=\"hint\">Birini seç, adresini yaz: kurulup yayına \
         alınır. Alan adının DNS kaydı bu sunucuyu göstermeli.</p>",
    );
    let _ = write!(
        out,
        "<form method=\"get\" action=\"/workloads/new/service\">\
         <input type=\"search\" name=\"q\" value=\"{}\" maxlength=\"60\" data-filter=\"#sablon\" \
         placeholder=\"Servis ara\" aria-label=\"Servis ara\"></form><nav class=\"tabs res cats\">",
        esc(q)
    );
    for (name, label) in std::iter::once(("", "Hepsi")).chain(CATEGORIES.map(|c| (c, c))) {
        let _ = write!(
            out,
            "<a href=\"/workloads/new/service{}\"{}>{label}</a>",
            if name.is_empty() {
                String::new()
            } else {
                format!("?kat={}", super::disks_view::query(name))
            },
            if name == category { " class=\"on\"" } else { "" },
        );
    }
    out.push_str("</nav><ul class=\"tiles gallery\" id=\"sablon\">");
    let wanted = fold(q.trim());
    let mut shown = 0;
    for t in TEMPLATES.iter() {
        let m = &t.meta;
        if (!category.is_empty() && m.category != category)
            || !fold(&format!("{} {} {}", m.name, m.summary, m.category)).contains(&wanted)
        {
            continue;
        }
        shown += 1;
        let licence = m.licence.as_ref().map_or_else(String::new, |why| {
            format!("<p class=\"warn-note\"><b>Lisans:</b> {}</p>", esc(why))
        });
        let _ = write!(
            out,
            "<li class=\"tile\"><strong>{}</strong><p>{}</p>{licence}<div class=\"tf\">\
             <small>{} \u{b7} {} bellek</small>\
             <a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">Kendi sitesi</a></div>\
             <a class=\"btn primary\" href=\"/workloads/new/service?template={}\">Kur</a></li>",
            esc(&m.name),
            esc(&m.summary),
            esc(&m.category),
            memory_word(memory_mb(t.compose)),
            esc(&m.site),
            t.key,
        );
    }
    out.push_str("</ul>");
    if shown == 0 {
        out.push_str(&empty("Bu aramaya uyan hazır servis yok."));
    }
    out.push_str(
        "<p><a href=\"/workloads/new/service?template=bos\">Listede yok mu? Kendi Compose \
         metnini yaz</a></p>",
    );
    out
}

/// The short form. Passwords typed before are never drawn again.
fn install_view(
    csrf: &str,
    t: &Template,
    typed: &BTreeMap<String, String>,
    wrong: Option<&str>,
    sealing: bool,
) -> String {
    let m = &t.meta;
    let old = |name: &str| typed.get(name).map_or("", String::as_str);
    let mut out = format!(
        "<p><a href=\"/workloads/new/service\">&larr; Hazır servisler</a></p><h1>{} kur</h1>",
        esc(&m.name)
    );
    if let Some(why) = wrong {
        out.push_str(&alert(&format!("Kurulmadı: {why}")));
    } else if !sealing && t.has_secrets() {
        out.push_str(&alert(NO_KEY));
    }
    let mut fields = format!(
        "<p><label>Ad (küçük harf, rakam, tire)<input name=\"id\" value=\"{}\" required \
         maxlength=\"40\" autocomplete=\"off\"></label></p>\
         <p><label>Alan adı<input name=\"domain\" value=\"{}\" required maxlength=\"253\" \
         autocomplete=\"off\" autocapitalize=\"none\" placeholder=\"{}.sirketin.com\"></label></p>",
        esc(typed.get("id").map_or(t.key, String::as_str)),
        esc(old("domain")),
        t.key,
    );
    for var in &m.vars {
        let Var::Asked { name, label, input, min } = var else { continue };
        let value = if input == "password" { "" } else { old(name) };
        let _ = write!(
            fields,
            "<p><label>{} (en az {min} karakter)<input type=\"{}\" name=\"{}\" value=\"{}\" \
             required minlength=\"{min}\" maxlength=\"200\" autocomplete=\"new-password\">\
             </label></p>",
            esc(label),
            esc(input),
            esc(name),
            esc(value),
        );
    }
    if let Some(licence) = &m.licence {
        let _ = write!(fields, "<p class=\"warn-note\"><b>Lisans:</b> {}</p>", esc(licence));
    }
    let _ = write!(
        out,
        "<p>{} Yaklaşık {} bellek ister.</p>\
         <form method=\"post\" action=\"/workloads/new/service/{}\" class=\"ops-form wide\">{}{fields}\
         <p class=\"hint\">Diğer parolalar kendiliğinden üretilir ve hiçbir yerde gösterilmez. \
         Bu adla daha önce bir servis sildiysen başka bir ad seç: eski diskleri kalmış olabilir.\
         </p><p><button class=\"primary\">Kur ve yayınla</button></p></form>\
         <p><a href=\"/workloads/new/service?template={}&amp;metin=1\">Compose metnini kendim \
         düzenleyeceğim</a></p>",
        esc(&m.summary),
        memory_word(memory_mb(t.compose)),
        t.key,
        csrf_field(csrf),
        t.key,
    );
    out
}

pub fn install_page(me: &Signed, t: &Template) -> Response {
    let body = install_view(&me.csrf, t, &BTreeMap::new(), None, secret::enabled());
    page(me, "workloads", "Hazır servis", &body)
}

/// `POST /workloads/new/service/{template}`.
pub async fn install(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(key): Path<String>,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    let Some(t) = find(&key) else { return not_found(&me) };
    let id = form.get("id").map_or("", |id| id.trim()).to_owned();
    let path =
        format!("/workloads/{}/create", if valid_workload_id(&id) { id.as_str() } else { "-" });
    let again = |status: StatusCode, why: &str| {
        let body = install_view(&me.csrf, t, &form, Some(why), secret::enabled());
        let mut response = page(&me, "workloads", "Hazır servis", &body);
        *response.status_mut() = status;
        response
    };
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await {
        if !me.actor.allows(Scope::Admin) {
            return response;
        }
        return again(response.status(), "ad yalnız küçük harf, rakam ve tire içerebilir");
    }
    let created = async {
        let domain = domain_of(form.get("domain").map_or("", String::as_str))?;
        if t.has_secrets() && !secret::enabled() {
            return Err(ApiError::conflict(NO_KEY));
        }
        let env = t.variables(&domain, &form)?;
        let route = json!({ "service": t.meta.service, "port": t.meta.port, "hosts": [domain] });
        let body = json!({
            "id": id,
            "spec": { "strategy": "compose", "compose": { "text": t.text(), "routes": [route] } },
        });
        let _ = workloads::create_with_env(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Json(typed(body)?),
            env,
        )
        .await
        .map_err(turkish)?;
        Ok::<_, ApiError>(())
    }
    .await;
    if let Err(error) = created {
        audit(&admin, &me, &path, error.status().as_u16()).await;
        return again(error.status(), error.detail());
    }
    let queued = lifecycle::deploy(
        State(admin.app.clone()),
        Extension(me.actor.clone()),
        Path(id.clone()),
        None,
    )
    .await;
    if let Err(error) = queued {
        audit(&admin, &me, &path, error.status().as_u16()).await;
        let why = format!(
            "Servis kaydedildi ama yayın başlatılamadı: {}. Servisin sayfasından Yayınla'ya bas.",
            error.detail()
        );
        return refusal(&me, error.status(), &why, &id);
    }
    finish(&admin, &me, &id, &path, Ok("template_installed")).await
}

/// The two refusals a person can put right, in their words.
fn turkish(error: ApiError) -> ApiError {
    let detail = error.detail();
    if detail.starts_with("host ") {
        ApiError::conflict("bu alan adı başka bir uygulamada kullanılıyor")
    } else if detail.contains("id already exists") {
        ApiError::conflict("bu adda bir uygulama zaten var, başka bir ad yaz")
    } else {
        error
    }
}

/// The "after installing" card of the Servis tab, for a text that still carries the marker.
pub fn after_install(text: &str, routes: &[ComposeRoute]) -> String {
    let first = text.lines().next().unwrap_or_default();
    let Some(t) = first.strip_prefix(MARKER).and_then(|key| find(key.trim())) else {
        return String::new();
    };
    let domain = routes.first().and_then(|r| r.hosts.first()).map_or("alan-adın", String::as_str);
    let mut list = String::from("<ul>");
    for note in &t.meta.notes {
        let _ = write!(list, "<li>{}</li>", esc(&note.replace("{domain}", domain)));
    }
    let _ = write!(list, "</ul><p class=\"hint\">{NO_BACKUP}</p>");
    if let Some(licence) = &t.meta.licence {
        let _ = write!(list, "<p class=\"warn-note\"><b>Lisans:</b> {}</p>", esc(licence));
    }
    card(&format!("Kurulumdan sonra: {}", esc(&t.meta.name)), "", &list)
}

#[cfg(test)]
mod tests;
