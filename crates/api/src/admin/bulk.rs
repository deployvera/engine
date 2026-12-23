// SPDX-License-Identifier: FSL-1.1-ALv2
//! Bulk actions on ticked engine workloads: a list with tick boxes, a confirmation page that names
//! every affected workload, and a result page with one line each. Each item goes through the same
//! check, audit row and internal call as its own button; a deploy only queues a release, so the
//! builder's slots limit what builds at once.

use super::ops::{self, Action, Confirm};
use super::ops_routes::{self, ActionForm, audit, finish, gate, refusal};
use super::organize::is_customer;
use super::pages::{csrf_field, esc};
use super::ui::{dot, empty};
use super::{Admin, Signed, failed, page};
use crate::access::Scope;
use axum::extract::{Extension, Form, State};
use axum::http::StatusCode;
use axum::response::Response;
use contract::host::{Kind, protected_reason};
use contract::model::{Workload, valid_workload_id};
use contract::store;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

/// At most this many workloads per action.
pub const MAX: usize = 20;
/// Typed to confirm a bulk stop.
const STOP_WORD: &str = "durdur";

/// The tick boxes of a list. Customers' workloads, databases and protected ones are never ticked
/// by "select all": only by hand.
pub struct Picks {
    all: bool,
    special: HashSet<String>,
}

fn is_protected(id: &str, listed: &[String]) -> bool {
    protected_reason(id, Kind::CoolifyApp, id.strip_prefix("cf-"), listed).is_some()
}

impl Picks {
    pub fn new<'a>(
        list: impl Iterator<Item = &'a Workload>,
        all: bool,
        protected: &[String],
    ) -> Self {
        let special = list
            .filter(|w| {
                is_customer(&w.id) || w.spec.database.is_some() || is_protected(&w.id, protected)
            })
            .map(|w| w.id.clone())
            .collect();
        Self { all, special }
    }

    pub fn checkbox(&self, id: &str) -> String {
        if ops::is_automation(id) {
            return String::new();
        }
        let on = if self.all && !self.special.contains(id) { " checked" } else { "" };
        format!(
            "<input type=\"checkbox\" name=\"w_{0}\" value=\"1\" aria-label=\"{0} seç\"{on}>",
            esc(id)
        )
    }
}

/// The form around a list with tick boxes; `select_all` is the same page with them ticked.
pub fn wrap(csrf: &str, select_all: &str, list: &str) -> String {
    let buttons: String = [Action::Deploy, Action::Restart, Action::Stop, Action::Start]
        .iter()
        .map(|a| {
            let class = if *a == Action::Stop { " class=\"danger\"" } else { "" };
            format!("<button name=\"verb\" value=\"{}\"{class}>{}</button>", a.name(), word(*a))
        })
        .collect();
    format!(
        "<form method=\"post\" action=\"/bulk/review\">{}\
         <div class=\"acts bulk\"><a href=\"{}\">Hepsini seç</a>{buttons}</div>\
         <p class=\"hint\">İşaretlediklerine uygulanır (en çok {MAX}). Sonraki ekranda listeyi \
         görüp onaylarsın. \"Hepsini seç\" müşteri uygulamalarını, veritabanlarını ve korumalı \
         olanları seçmez.</p>{list}</form>",
        csrf_field(csrf),
        esc(select_all)
    )
}

fn word(action: Action) -> &'static str {
    match action {
        Action::Deploy => "Yeniden yayınla",
        Action::Restart => "Yeniden başlat",
        Action::Stop => "Durdur",
        _ => "Başlat",
    }
}

fn parse(verb: Option<&String>) -> Option<Action> {
    Action::parse(verb?)
        .filter(|a| matches!(a, Action::Deploy | Action::Restart | Action::Stop | Action::Start))
}

/// The ticked ids, in order.
fn ticked(fields: &HashMap<String, String>) -> Vec<String> {
    let mut ids: Vec<String> = fields
        .keys()
        .filter_map(|key| key.strip_prefix("w_"))
        .filter(|id| valid_workload_id(id))
        .map(str::to_owned)
        .collect();
    ids.sort();
    ids
}

/// Why this action leaves a ticked workload alone.
fn left_out(action: Action, id: &str, found: Option<&Workload>) -> Option<&'static str> {
    let Some(w) = found else { return Some("böyle bir uygulama yok") };
    if ops::is_automation(id) {
        Some("deneme derlemesi kaydı, buradan değiştirilmez")
    } else if action == Action::Stop && w.spec.database.is_some() {
        Some("veritabanları toplu durdurulmaz; gerekiyorsa kendi sayfasından durdur")
    } else {
        None
    }
}

/// Checks the session and the ticks; the answer is the refusal page.
async fn start(
    admin: &Admin,
    me: &Signed,
    fields: &HashMap<String, String>,
    path: &str,
) -> Result<(Action, Vec<String>), Response> {
    let (status, why) = match parse(fields.get("verb")) {
        _ if !me.actor.allows(Scope::Deploy) => {
            (StatusCode::FORBIDDEN, "bu oturumun anahtarında deploy yetkisi yok".to_owned())
        }
        None => (StatusCode::BAD_REQUEST, "bilinmeyen toplu işlem".to_owned()),
        Some(action) => {
            let ids = ticked(fields);
            match ids.len() {
                0 => (StatusCode::BAD_REQUEST, "hiçbir şey seçmedin".to_owned()),
                n if n > MAX => (
                    StatusCode::BAD_REQUEST,
                    format!("{n} tane seçtin; bir seferde en çok {MAX} olur"),
                ),
                _ => return Ok((action, ids)),
            }
        }
    };
    audit(admin, me, path, status.as_u16()).await;
    Err(refusal(me, status, &why, ""))
}

async fn workloads_by_id(admin: &Admin) -> Result<BTreeMap<String, Workload>, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = store::list_workloads(&client).await.map_err(failed)?;
    Ok(list.into_iter().map(|w| (w.id.clone(), w)).collect())
}

fn kind_of(w: &Workload, protected: &[String]) -> String {
    let mut marks = Vec::new();
    if is_customer(&w.id) {
        marks.push("müşteri uygulaması");
    }
    if w.spec.database.is_some() {
        marks.push("veritabanı");
    }
    if is_protected(&w.id, protected) {
        marks.push("korumalı");
    }
    if w.replicas == 0 {
        marks.push("şu an durmuş");
    }
    marks.iter().map(|m| format!("<span class=\"tag\">{m}</span>")).collect()
}

/// `POST /bulk/review`: what would happen, and nothing else.
pub async fn review(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<HashMap<String, String>>,
) -> Result<Response, Response> {
    let (action, ids) = start(&admin, &me, &fields, "/bulk/review").await?;
    let all = workloads_by_id(&admin).await?;
    let (mut yes, mut no, mut hidden) = (String::new(), String::new(), String::new());
    let mut count = 0;
    for id in &ids {
        match left_out(action, id, all.get(id)) {
            Some(why) => {
                let _ = write!(no, "<li><span class=\"mono grow\">{}</span>{why}</li>", esc(id));
            }
            None => {
                count += 1;
                let marks = kind_of(&all[id], &admin.protected);
                let _ = write!(yes, "<li><span class=\"mono grow\">{}</span>{marks}</li>", esc(id));
                let _ =
                    write!(hidden, "<input type=\"hidden\" name=\"w_{}\" value=\"1\">", esc(id));
            }
        }
    }
    let title = word(action);
    let mut body = format!("<h1>{title}: onay</h1>");
    if !no.is_empty() {
        let _ = write!(body, "<h2>Dokunulmayacak</h2><ul class=\"rows\">{no}</ul>");
    }
    if count == 0 {
        body.push_str(&empty("Seçtiklerinin hiçbirine bu işlem uygulanamıyor."));
        body.push_str("<p><a href=\"/workloads\">&larr; Tüm kaynaklar</a></p>");
        return Ok(page(&me, "workloads", title, &body));
    }
    let consequence = match action {
        Action::Deploy => {
            "Her biri yayın sırasına girer; derlemeler sırayla yapılır. Durmuş olanlar yeniden çalışır."
        }
        Action::Restart => {
            "Her biri yayındaki sürümüyle yeniden başlatılır. Durmuş olanlar yeniden çalışır."
        }
        Action::Stop => {
            "Bu uygulamaların siteleri hemen kapanır ve sen başlatana kadar kapalı kalır."
        }
        _ => "Durmuş olanlar yeniden çalışır.",
    };
    let confirm = if action == Action::Stop {
        format!(
            "<label>Onaylamak için <b class=\"mono\">{STOP_WORD}</b> yaz\
             <input name=\"confirm\" autocomplete=\"off\" required></label>"
        )
    } else {
        String::new()
    };
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(failed)?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let class = if action == Action::Stop { "danger" } else { "primary" };
    let _ = write!(
        body,
        "<h2>{count} kaynak etkilenecek</h2><ul class=\"rows\">{yes}</ul>\
         <p class=\"note\">{consequence}</p>\
         <form method=\"post\" action=\"/bulk/run\" class=\"ops-form\">{}{hidden}\
         <input type=\"hidden\" name=\"verb\" value=\"{}\">\
         <input type=\"hidden\" name=\"nonce\" value=\"{nonce}\">{confirm}\
         <p><button class=\"{class}\">{title} ({count})</button> <a href=\"/workloads\">Vazgeç</a></p></form>",
        csrf_field(&me.csrf),
        action.name()
    );
    Ok(page(&me, "workloads", title, &body))
}

/// `POST /bulk/run`: one after another, whatever the others did.
pub async fn run(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<HashMap<String, String>>,
) -> Result<Response, Response> {
    let (action, ids) = start(&admin, &me, &fields, "/bulk/run").await?;
    if action == Action::Stop && fields.get("confirm").map(|c| c.trim()) != Some(STOP_WORD) {
        audit(&admin, &me, "/bulk/run", 400).await;
        let why = format!("onay eksik: {STOP_WORD} yaz");
        return Err(refusal(&me, StatusCode::BAD_REQUEST, &why, ""));
    }
    // The same confirmation sent twice finds the releases of the first one instead of queueing more.
    let nonce =
        fields.get("nonce").filter(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()));
    let form = ActionForm::keyed(nonce.map(|n| format!("bulk-{n}")));
    let all = workloads_by_id(&admin).await?;
    let mut lines = String::new();
    let (mut ok, mut not) = (0, 0);
    for id in &ids {
        let path = format!("/workloads/{id}/actions/{}", action.name());
        let problem = match left_out(action, id, all.get(id)) {
            Some(why) => Some(why.to_owned()),
            None => match ops::check(id, true, action.scope(), Confirm::NotNeeded) {
                Err(refused) => {
                    let _ = gate(&admin, &me, id, action.scope(), Confirm::NotNeeded, &path).await;
                    Some(refused.why)
                }
                Ok(()) => {
                    let outcome = ops_routes::run(&admin, &me, id, action, &form).await;
                    let why = outcome.as_ref().err().map(|e| e.detail().to_owned());
                    let _ = finish(&admin, &me, id, &path, outcome.map(|()| action.name())).await;
                    why
                }
            },
        };
        let look = match &problem {
            None => {
                ok += 1;
                let done = match action {
                    Action::Deploy => "Yayın sıraya alındı",
                    Action::Restart => "Yeniden başlatma sıraya alındı",
                    Action::Stop => "Durduruldu",
                    _ => "Başlatıldı",
                };
                dot("ok", done)
            }
            Some(why) => {
                not += 1;
                dot("bad", &format!("Yapılamadı: {why}"))
            }
        };
        let _ = write!(
            lines,
            "<li><a class=\"mono grow\" href=\"/workloads/{0}\">{0}</a>{look}</li>",
            esc(id)
        );
    }
    let title = word(action);
    let body = format!(
        "<h1>{title}: sonuç</h1><p>{ok} yapıldı, {not} yapılamadı.</p><ul class=\"rows\">{lines}</ul>\
         <p><a href=\"/workloads\">&larr; Tüm kaynaklar</a> \u{b7} <a href=\"/projects\">Projeler</a></p>"
    );
    Ok(page(&me, "workloads", title, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workload(id: &str, database: bool) -> Workload {
        let spec = if database {
            serde_json::from_value(
                serde_json::json!({"database": {"engine": "postgres", "version": "18"}}),
            )
            .unwrap()
        } else {
            Default::default()
        };
        Workload {
            id: id.into(),
            uid: String::new(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec![],
            spec,
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: None,
            last_deploy_failed: false,
        }
    }

    #[test]
    fn select_all_skips_customers_databases_and_protected() {
        let protected = "aaaaaaaaaaaaaaaaaaaa1111".to_owned();
        let list = [
            workload("shop", false),
            workload("dv-0123456789ab", false),
            workload("db", true),
            workload(&format!("cf-{protected}"), false),
            workload("shadow-x", false),
        ];
        let picks = Picks::new(list.iter(), true, std::slice::from_ref(&protected));
        let checked: Vec<bool> =
            list.iter().map(|w| picks.checkbox(&w.id).contains("checked")).collect();
        assert_eq!(checked, [true, false, false, false, false]);
        assert!(picks.checkbox("shadow-x").is_empty());
        assert!(!Picks::new(list.iter(), false, &[]).checkbox("shop").contains("checked"));
        assert!(left_out(Action::Stop, "db", Some(&list[2])).is_some());
        assert!(left_out(Action::Restart, "db", Some(&list[2])).is_none());
    }
}
