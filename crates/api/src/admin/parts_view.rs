// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Parçalar" tab of a Compose workload: every service with its container, its log and its
//! buttons. The work is done by the `/v1` handlers of `crate::node`.

use super::ops::{self, Confirm};
use super::ops_routes::{finish, gate};
use super::ops_view::{Can, confirm_input, form};
use super::pages::esc;
use super::ui::{card, dialog, dot, empty};
use super::{Admin, Signed, inventory, not_found};
use crate::access::Scope;
use crate::error::ApiError;
use crate::{node, workloads};
use axum::extract::{Extension, Form, Path, State};
use axum::response::Response;
use contract::model::{Workload, valid_service_name, valid_workload_id};
use contract::requests::{self, Part, PartAction};
use serde::Deserialize;
use std::fmt::Write;

/// The controller's and the API's refusals in the operator's language; others as they came.
pub(super) fn plain(error: ApiError) -> ApiError {
    let words = match error.detail() {
        node::NO_ANSWER => "Motor cevap vermedi, hiçbir şey yapılmadı. Biraz sonra yeniden dene.",
        node::TOO_SLOW => {
            "İşlem çok uzun sürdü. Yine de tamamlanmış olabilir: biraz sonra sayfaya yeniden bak."
        }
        node::TOO_MANY => "Şu an bekleyen çok istek var. Biraz sonra yeniden dene.",
        requests::NOT_FOUND => "Böyle bir dosya veya klasör yok.",
        requests::LINK => "Bu bir kısayol (link). Güvenlik için kısayollar açılmaz.",
        requests::NOT_A_FILE => "Yalnız sıradan dosyalar indirilebilir.",
        requests::TOO_LARGE => "Dosya 5 MB'tan büyük, buradan indirilemez.",
        requests::NO_CONTAINER => "Bu parça hiç çalışmamış. Önce uygulamayı yayınla.",
        requests::STOPPED => "Uygulama durdurulmuş. Önce uygulamayı başlat.",
        requests::DEPLOYING => "Şu an bir yayın sürüyor. Bitince yeniden dene.",
        _ => return error,
    };
    error.with_detail(words)
}

fn look(part: &Part) -> (&'static str, String) {
    match (part.state.as_str(), part.health.as_deref()) {
        ("running", Some("unhealthy")) => ("bad", "Çalışıyor ama sağlıksız".into()),
        ("running", Some("starting")) => ("warn", "Başlıyor".into()),
        ("running", _) => ("ok", "Çalışıyor".into()),
        ("restarting", _) => ("bad", "Kapanıp yeniden açılıyor".into()),
        ("exited", _) => match part.exit_code {
            // 143: it ended because it was asked to.
            None | Some(0 | 143) => ("mute", "Durmuş".into()),
            Some(code) => ("bad", format!("Durmuş, çıkış kodu {code}")),
        },
        ("created", _) => ("mute", "Hiç başlamadı".into()),
        ("absent", _) => ("mute", "Konteyneri yok".into()),
        (other, _) => ("warn", other.to_owned()),
    }
}

fn hosts_of(w: &Workload, service: &str) -> Vec<String> {
    let routes = w.spec.compose.iter().flat_map(|compose| &compose.routes);
    routes.filter(|route| route.service == service).flat_map(|route| route.hosts.clone()).collect()
}

fn buttons(csrf: &str, w: &Workload, index: usize, part: &Part) -> String {
    let action =
        |verb: &str| format!("/workloads/{}/parts/{}/{verb}", esc(&w.id), esc(&part.service));
    if part.state == "absent" {
        return String::new();
    }
    if !matches!(part.state.as_str(), "running" | "restarting" | "paused") {
        if w.replicas <= 0 {
            return String::new();
        }
        return form(csrf, &action("start"), "<button>Başlat</button>");
    }
    let hosts = esc(&hosts_of(w, &part.service).join(", "));
    let (mut again, mut ends) = (
        "Bu parça kapanıp birkaç saniye içinde yeniden açılır. Diğer parçalar çalışmaya devam eder."
            .to_owned(),
        "Bu parça durur, diğerleri çalışmaya devam eder. Başlat düğmesiyle veya bir sonraki \
         yayında yeniden açılır."
            .to_owned(),
    );
    if !hosts.is_empty() {
        let _ = write!(again, " Bu sırada {hosts} açılmaz.");
        let _ = write!(ends, " Ziyaretçiler {hosts} adresini açamaz.");
    }
    let confirm = if hosts.is_empty() { String::new() } else { confirm_input(&w.id) };
    let restart =
        form(csrf, &action("restart"), "<button class=\"primary\">Yeniden başlat</button>");
    let stop =
        form(csrf, &action("stop"), &format!("{confirm}<button class=\"danger\">Durdur</button>"));
    dialog(
        &format!("part-re-{index}"),
        "quiet",
        "Yeniden başlat",
        &format!("{} yeniden başlatılsın mı?", part.service),
        &format!("<p>{again}</p>{restart}"),
    ) + &dialog(
        &format!("part-stop-{index}"),
        "quiet",
        "Durdur",
        &format!("{} durdurulsun mu?", part.service),
        &format!("<p>{ends}</p>{stop}"),
    )
}

pub fn section(
    csrf: &str,
    can: Can,
    w: &Workload,
    parts: Result<Vec<Part>, ApiError>,
    now: i64,
) -> String {
    const HINT: &str = "Bu uygulama birlikte çalışan birkaç parçadan oluşur. Birini tek başına \
                        yeniden başlatabilirsin. Son durum için sayfayı yenile.";
    let parts = match parts.map_err(plain) {
        Ok(parts) => parts,
        Err(error) => {
            let why = format!("<p class=\"bad\" role=\"alert\">{}</p>", esc(error.detail()));
            return card("Parçalar", HINT, &why);
        }
    };
    if parts.is_empty() {
        return card(
            "Parçalar",
            HINT,
            &empty("Henüz parça yok. İlk yayından sonra burada görünür."),
        );
    }
    let editable = can.deploy && !ops::is_automation(&w.id);
    let mut out = String::from("<ul class=\"rows parts\">");
    for (index, part) in parts.iter().enumerate() {
        let (class, word) = look(part);
        let mut facts = Vec::new();
        if !part.image.is_empty() {
            facts.push(format!("<span class=\"mono\">{}</span>", esc(&part.image)));
        }
        match (part.state.as_str(), &part.started_at, &part.finished_at) {
            ("running", Some(at), _) => {
                facts.push(format!("{} süredir açık", inventory::age(at, now)));
            }
            ("exited", _, Some(at)) => {
                facts.push(format!("{} önce durdu", inventory::age(at, now)))
            }
            _ => {}
        }
        if part.restarts > 0 {
            facts.push(format!("kendiliğinden {} kez yeniden başladı", part.restarts));
        }
        let log = if part.state == "absent" {
            String::new()
        } else {
            let at = format!("/workloads/{}/logs?service={}", esc(&w.id), esc(&part.service));
            format!("<a class=\"btn quiet\" href=\"{at}\">Çalışma kaydı</a>")
        };
        let buttons = if editable { buttons(csrf, w, index, part) } else { String::new() };
        let _ = write!(
            out,
            "<li>{}<span class=\"grow\"><b>{}</b><br><small>{}</small></span>{log}{buttons}</li>",
            dot(class, &word),
            esc(&part.service),
            facts.join(" \u{b7} "),
        );
    }
    out.push_str("</ul>");
    if w.replicas <= 0 {
        out.push_str(
            "<p class=\"hint\">Uygulama durdurulmuş. Parçalar uygulamayla birlikte başlar.</p>",
        );
    }
    card("Parçalar", HINT, &out)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct PartForm {
    confirm: String,
}

/// `POST /workloads/{id}/parts/{service}/{start|stop|restart}`.
pub async fn act(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, service, verb)): Path<(String, String, String)>,
    Form(typed): Form<PartForm>,
) -> Response {
    let code = match PartAction::parse(&verb) {
        Some(PartAction::Start) => "part_start",
        Some(PartAction::Stop) => "part_stop",
        Some(PartAction::Restart) => "part_restart",
        None => return not_found(&me),
    };
    if !valid_workload_id(&id) || !valid_service_name(&service) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/parts/{service}/{verb}");
    // Who may not do it at all hears that first, and learns nothing about the workload.
    if let Err(response) = gate(&admin, &me, &id, Scope::Deploy, Confirm::NotNeeded, &path).await {
        return response;
    }
    let found = async { workloads::load(&*admin.app.pool.get().await?, &id).await }.await;
    let found = match found {
        Ok(found) => found,
        Err(error) => return finish(&admin, &me, &id, &path, Err(error)).await,
    };
    // Visitors lose the site: the same confirmation as for stopping the whole workload.
    if verb == "stop" && !hosts_of(&found, &service).is_empty() {
        let confirm = Confirm::Typed(&typed.confirm);
        if let Err(response) = gate(&admin, &me, &id, Scope::Deploy, confirm, &path).await {
            return response;
        }
    }
    let app = State(admin.app.clone());
    let outcome = node::act(app, Path((id.clone(), service, verb))).await;
    finish(&admin, &me, &id, &path, outcome.map(|_| code).map_err(plain)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;

    fn workload() -> Workload {
        let spec = serde_json::json!({"strategy": "compose", "compose": {"text": "x", "routes": [
            {"service": "web", "port": 80, "hosts": ["a.example.com"]}]}});
        Workload {
            id: "app".into(),
            uid: String::new(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec![],
            spec: serde_json::from_value::<Spec>(spec).unwrap(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: None,
            last_deploy_failed: false,
        }
    }

    fn part(service: &str, state: &str) -> Part {
        Part {
            service: service.into(),
            state: state.into(),
            image: "<i>".into(),
            ..Part::default()
        }
    }

    #[test]
    fn only_a_routed_part_wants_the_name_typed_and_buttons_follow_state_and_scope() {
        let all = Can { deploy: true, write: true };
        let draw = |can, w: &Workload, parts| section("tok", can, w, Ok(parts), 0);
        let w = workload();
        let routed = draw(all, &w, vec![part("web", "running")]);
        assert!(routed.contains("name=\"confirm\"") && routed.contains("a.example.com"));
        assert!(routed.contains("/parts/web/stop") && !routed.contains("<i>"));
        let inner = draw(all, &w, vec![part("db", "running")]);
        assert!(inner.contains("/parts/db/stop") && !inner.contains("name=\"confirm\""));
        let ended = draw(all, &w, vec![part("db", "exited")]);
        assert!(ended.contains("/parts/db/start") && !ended.contains("/stop"));
        assert!(!draw(all, &w, vec![part("db", "absent")]).contains("<form"));
        let read = Can { deploy: false, write: false };
        assert!(!draw(read, &w, vec![part("db", "running")]).contains("<form"));
        let stopped = Workload { replicas: 0, ..workload() };
        assert!(!draw(all, &stopped, vec![part("db", "exited")]).contains("<form"));
        let shadow = Workload { id: "shadow-1".into(), ..workload() };
        assert!(!draw(all, &shadow, vec![part("db", "running")]).contains("<form"));
    }

    #[test]
    fn a_failure_is_told_in_turkish() {
        let failed = Err(ApiError::unavailable(node::NO_ANSWER));
        let html = section("tok", Can { deploy: true, write: true }, &workload(), failed, 0);
        assert!(html.contains("Motor cevap vermedi"));
    }
}
