// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Trafik" tab of a workload (maintenance mode, traffic figures, redirects, response headers)
//! and its forms. Every change is a `PATCH` of the spec through `workloads::update`, the only place
//! that validates it; the edge is told by the database and applies it within seconds.

use super::ops_routes::{finish, gate, typed};
use super::ops_view::{Can, form};
use super::pages::esc;
use super::ui::{card, dialog, dot, empty};
use super::verify::utc_text;
use super::{Admin, Signed, inventory_routes, not_found, ops};
use crate::access::Scope;
use crate::error::ApiError;
use crate::workloads;
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::response::{IntoResponse, Redirect, Response};
use contract::edge::{MAX_HEADERS, MAX_REDIRECTS, Maintenance, Redirect as Rule, ResponseHeader};
use contract::model::{Workload, valid_workload_id};
use contract::traffic::Bucket;
use serde::Deserialize;
use serde_json::json;
use std::fmt::Write;
use tokio_postgres::Client;

const HOUR: i64 = 3600;

pub async fn clip_js() -> Response {
    (
        [
            (CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        include_str!("clip.js"),
    )
        .into_response()
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RuleForm {
    message: String,
    allow: String,
    from: String,
    to: String,
    status: String,
    name: String,
    value: String,
}

/// Puts `verb` on a copy of the workload's edge options; the notice code.
fn apply(workload: &mut Workload, verb: &str, typed: &RuleForm) -> Result<&'static str, ApiError> {
    let edge = &mut workload.spec.edge;
    Ok(match verb {
        "maintenance-on" => {
            let allow = typed
                .allow
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|range| !range.is_empty())
                .map(str::to_owned)
                .collect();
            let message = typed.message.replace("\r\n", "\n").trim().to_owned();
            edge.maintenance = Some(Maintenance { message, allow });
            "maintenance_on"
        }
        "maintenance-off" => {
            edge.maintenance = None;
            "maintenance_off"
        }
        "redirect-add" => {
            let status = typed
                .status
                .parse()
                .map_err(|_| ApiError::bad_request("yönlendirme türünü seç"))?;
            let rule =
                Rule { from: typed.from.trim().to_owned(), to: typed.to.trim().to_owned(), status };
            edge.redirects.push(rule);
            "rule_saved"
        }
        "redirect-remove" => {
            edge.redirects.retain(|rule| rule.from != typed.from);
            "rule_removed"
        }
        "header-add" => {
            let name = typed.name.trim().to_owned();
            edge.headers.retain(|header| !header.name.eq_ignore_ascii_case(&name));
            edge.headers.push(ResponseHeader { name, value: typed.value.trim().to_owned() });
            "rule_saved"
        }
        "header-remove" => {
            edge.headers.retain(|header| header.name != typed.name);
            "rule_removed"
        }
        _ => return Err(ApiError::not_found("böyle bir işlem yok".to_owned())),
    })
}

/// `POST /workloads/{id}/rules/{verb}`.
pub async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(String, String)>,
    Form(typed_form): Form<RuleForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/rules/{verb}");
    // Looking again changes nothing, so anyone signed in may ask.
    let scope = if verb == "recheck" { Scope::Read } else { Scope::Write };
    if scope == Scope::Write
        && let Err(response) = gate(&admin, &me, &id, scope, ops::Confirm::NotNeeded, &path).await
    {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let mut current = workloads::load(&client, &id).await?;
        drop(client);
        if verb == "recheck" {
            admin.dns.forget(&super::domains::hosts_of(&current));
            return Ok("rechecked");
        }
        let code = apply(&mut current, &verb, &typed_form)?;
        let body = Json(typed(json!({ "spec": current.spec }))?);
        let update = workloads::update(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Path(id.clone()),
            body,
        );
        let _ = update.await?;
        Ok::<_, ApiError>(code)
    }
    .await;
    match outcome {
        Ok("rechecked") => Redirect::to(&format!("/workloads/{id}?done=rechecked")).into_response(),
        outcome => finish(&admin, &me, &id, &path, outcome).await,
    }
}

fn post(csrf: &str, id: &str, verb: &str, inner: &str) -> String {
    form(csrf, &format!("/workloads/{}/rules/{verb}", esc(id)), inner)
}

fn hidden(name: &str, value: &str) -> String {
    format!("<input type=\"hidden\" name=\"{name}\" value=\"{}\">", esc(value))
}

fn maintenance_card(csrf: &str, editable: bool, w: &Workload) -> String {
    let current = w.spec.edge.maintenance.as_ref();
    let message = current.map(|m| m.message.as_str()).unwrap_or_default();
    let allow = current.map(|m| m.allow.join("\n")).unwrap_or_default();
    let fields = format!(
        "<label>Ziyaretçiye not (istersen)<textarea name=\"message\" rows=\"2\" \
         maxlength=\"300\">{}</textarea></label>\
         <label>Siteyi yine görebilecek IP adresleri (her satıra bir tane)\
         <textarea name=\"allow\" rows=\"2\" maxlength=\"600\" placeholder=\"203.0.113.7\">{}\
         </textarea></label>",
        esc(message),
        esc(&allow)
    );
    let mut out = String::new();
    match current {
        Some(_) => {
            let _ = write!(
                out,
                "<p>{}</p><p>Ziyaretçiler bakım sayfasını görüyor. Uygulama arka planda çalışmaya \
                 devam ediyor.</p>",
                dot("warn", "Bakım modu açık")
            );
            if editable {
                let off = "<button class=\"primary\">Bakım modunu kapat</button>";
                out.push_str(&post(csrf, &w.id, "maintenance-off", off));
                let save = format!("{fields}<button>Notu ve adresleri kaydet</button>");
                let _ = write!(
                    out,
                    "<details class=\"more\"><summary>Notu veya izinli adresleri değiştir</summary>\
                     {}</details>",
                    post(csrf, &w.id, "maintenance-on", &save)
                );
            }
        }
        None if editable => {
            let inner = format!("{fields}<button class=\"danger\">Bakım modunu aç</button>");
            out.push_str(&dialog(
                "maintenance",
                "",
                "Bakım modunu aç…",
                "Bakım modu açılsın mı?",
                &format!(
                    "<p>Ziyaretçiler siteyi göremez, \"bakım çalışması\" sayfasını görür. API \
                     istekleri ve bildirimler (webhook) de reddedilir. Uygulama durmaz; kapatınca \
                     site hemen geri gelir.</p>{}",
                    post(csrf, &w.id, "maintenance-on", &inner)
                ),
            ));
        }
        None => out.push_str("<p>Kapalı.</p>"),
    }
    card("Bakım modu", "Uygulamayı durdurmadan siteyi ziyaretçilere kapatır.", &out)
}

/// "Sil" with its consequence written over the button that does it.
fn sure(id: &str, title: &str, consequence: &str, form: &str) -> String {
    super::ui::dialog(id, "quiet", "Sil", title, &format!("<p>{consequence}</p>{form}"))
}

fn redirect_card(csrf: &str, editable: bool, w: &Workload) -> String {
    let rules = &w.spec.edge.redirects;
    let mut out = String::new();
    if rules.is_empty() {
        out.push_str(&empty("Yönlendirme yok."));
    } else {
        out.push_str("<ul class=\"rows\">");
        for (index, rule) in rules.iter().enumerate() {
            let remove = if editable {
                let inner = hidden("from", &rule.from) + "<button class=\"danger\">Sil</button>";
                sure(
                    &format!("redirect-del-{index}"),
                    &format!("{} yönlendirmesi silinsin mi?", rule.from),
                    "Bu adrese gelenler artık yönlendirilmez.",
                    &post(csrf, &w.id, "redirect-remove", &inner),
                )
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{} &rarr; {}</span><span class=\"tag\">{}</span>\
                 {remove}</li>",
                esc(&rule.from),
                esc(&rule.to),
                rule.status
            );
        }
        out.push_str("</ul>");
    }
    if editable && rules.len() < MAX_REDIRECTS {
        let inner = "<label>Hangi adres<input name=\"from\" required maxlength=\"200\" \
             placeholder=\"/eski veya /blog/*\"></label>\
             <label>Nereye gitsin<input name=\"to\" required maxlength=\"500\" \
             placeholder=\"/yeni, /yeni/* veya https://ornek.com/*\"></label>\
             <label>Tür<select name=\"status\">\
             <option value=\"302\">Geçici (302)</option><option value=\"301\">Kalıcı (301)</option>\
             <option value=\"307\">Geçici, istek aynen (307)</option>\
             <option value=\"308\">Kalıcı, istek aynen (308)</option></select></label>\
             <button class=\"primary\">Ekle</button>";
        out.push_str(&post(csrf, &w.id, "redirect-add", inner));
    }
    card(
        "Yönlendirmeler",
        "Sonu /* olan kural, altındaki her adresi yakalar. Hedefin sonu da /* ise adresin geri \
         kalanı korunur (/eski/a, /yeni/a olur); değilse hepsi aynı yere gider. Üstteki kural önce \
         gelir. \
         Emin değilsen \"Geçici\" seç: tarayıcılar kalıcı yönlendirmeyi uzun süre hatırlar.",
        &out,
    )
}

fn header_card(csrf: &str, editable: bool, w: &Workload) -> String {
    let headers = &w.spec.edge.headers;
    let mut out = String::new();
    if !headers.is_empty() {
        out.push_str("<ul class=\"rows\">");
        for (index, header) in headers.iter().enumerate() {
            let remove = if editable {
                let inner = hidden("name", &header.name) + "<button class=\"danger\">Sil</button>";
                sure(
                    &format!("header-del-{index}"),
                    &format!("{} başlığı silinsin mi?", header.name),
                    "Site yanıtlarına bu başlık artık eklenmez.",
                    &post(csrf, &w.id, "header-remove", &inner),
                )
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}: {}</span>{remove}</li>",
                esc(&header.name),
                esc(&header.value)
            );
        }
        out.push_str("</ul>");
    }
    if editable && headers.len() < MAX_HEADERS {
        let inner = "<label>Başlık adı<input name=\"name\" required maxlength=\"64\" \
             placeholder=\"X-Frame-Options\"></label>\
             <label>Değeri<input name=\"value\" required maxlength=\"1024\" \
             placeholder=\"DENY\"></label><button>Ekle</button>";
        out.push_str(&post(csrf, &w.id, "header-add", inner));
    }
    let open = if headers.is_empty() { "" } else { " open" };
    format!(
        "<details class=\"more\"{open}><summary>Gelişmiş: ek yanıt başlıkları</summary>{}</details>",
        card(
            "Ek yanıt başlıkları",
            "Sitenin her yanıtına eklenir. Ne olduğunu bilmiyorsan boş bırak.",
            &out
        )
    )
}

fn ms(bucket: &Bucket, percent: u32) -> String {
    match bucket.percentile(percent) {
        Some(value) if value >= 1000.0 => format!("{:.1} sn", value / 1000.0),
        Some(value) => format!("{value:.0} ms"),
        None => "-".to_owned(),
    }
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 {
            return format!("{value:.0} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TB")
}

/// One bar per hour, oldest first: answers below 400, client errors, server errors.
fn chart(title: &str, hours: &[(i64, Bucket)], last: i64, count: i64) -> String {
    let first = last - (count - 1) * HOUR;
    let shown: Vec<&(i64, Bucket)> = hours.iter().filter(|(at, _)| *at >= first).collect();
    let top = shown.iter().map(|(_, b)| b.requests).max().unwrap_or(0).max(1);
    let mut out = format!(
        "<figure class=\"chart\"><figcaption>{title} (en yoğun saat: {top} istek)</figcaption>\
         <svg viewBox=\"0 0 {} 100\" preserveAspectRatio=\"none\" role=\"img\" \
         aria-label=\"{title}: saatlik istek sayısı\">",
        count * 10
    );
    for (at, bucket) in shown {
        let x = (at - first) / HOUR * 10;
        let mut base = 100.0;
        let fine = bucket.requests.saturating_sub(bucket.s4 + bucket.s5);
        let _ = write!(
            out,
            "<g><title>{} UTC: {} istek, {} hata</title>",
            utc_text(*at),
            bucket.requests,
            bucket.s4 + bucket.s5
        );
        for (class, value) in [("ok", fine), ("warn", bucket.s4), ("bad", bucket.s5)] {
            if value == 0 {
                continue;
            }
            let height = (value as f64 / top as f64 * 100.0).max(1.0);
            base -= height;
            let _ = write!(
                out,
                "<rect class=\"{class}\" x=\"{x}\" y=\"{base:.1}\" width=\"8\" \
                 height=\"{height:.1}\"/>"
            );
        }
        out.push_str("</g>");
    }
    out.push_str("</svg></figure>");
    out
}

/// `hours` are the rows of the last 7 days, `now` in seconds since the epoch.
fn figures(hours: &[(i64, Bucket)], now: i64) -> String {
    let last = now - now.rem_euclid(HOUR);
    let sum = |count: i64| {
        let mut total = Bucket::default();
        for (_, bucket) in hours.iter().filter(|(at, _)| *at > last - count * HOUR) {
            total.merge(bucket);
        }
        total
    };
    let ranges = [sum(2), sum(24), sum(24 * 7)];
    let hint = "İstekler saatlik sayılır ve birkaç dakika gecikmeli görünür. Süreler tahminidir. \
                Ziyaretçi IP'si tutulmaz.";
    if ranges[2].requests == 0 {
        return card("İstekler", hint, &empty("Son 7 günde sayılmış istek yok."));
    }
    let mut out = String::from(
        "<div class=\"wide-scroll\"><table><thead><tr><th></th><th>Son saat</th>\
         <th>24 saat</th><th>7 gün</th></tr></thead><tbody>",
    );
    type Cell = fn(&Bucket) -> String;
    let rows: [(&str, Cell); 8] = [
        ("İstek", |b| b.requests.to_string()),
        ("Başarılı (2xx)", |b| b.s2.to_string()),
        ("Yönlendirme (3xx)", |b| b.s3.to_string()),
        ("İstemci hatası (4xx)", |b| b.s4.to_string()),
        ("Sunucu hatası (5xx)", |b| b.s5.to_string()),
        ("Yanıt süresi, yarısı altında (p50)", |b| ms(b, 50)),
        ("Yanıt süresi, %95'i altında (p95)", |b| ms(b, 95)),
        ("Gönderilen veri", |b| size(b.bytes)),
    ];
    for (label, cell) in rows {
        let _ = write!(out, "<tr><th scope=\"row\">{label}</th>");
        for bucket in &ranges {
            let _ = write!(out, "<td>{}</td>", cell(bucket));
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    out.push_str(&chart("Son 24 saat", hours, last, 24));
    out.push_str(&chart("Son 7 gün", hours, last, 24 * 7));
    let mut failing = ranges[2].failing.clone();
    // Server errors first: they are the application's own trouble.
    failing.sort_by_key(|f| (f.status < 500, std::cmp::Reverse(f.count)));
    if !failing.is_empty() {
        out.push_str("<h3>Hata veren adresler (7 gün)</h3><ul class=\"rows\">");
        for f in failing.iter().take(10) {
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}</span><span class=\"tag\">{}</span>\
                 <span>{} kez</span></li>",
                esc(&f.path),
                f.status,
                f.count
            );
        }
        out.push_str("</ul>");
    }
    card("İstekler", hint, &out)
}

fn render(csrf: &str, can: Can, w: &Workload, hours: &[(i64, Bucket)], now: i64) -> String {
    let editable = can.write && !ops::is_automation(&w.id);
    maintenance_card(csrf, editable, w)
        + &figures(hours, now)
        + &redirect_card(csrf, editable, w)
        + &header_card(csrf, editable, w)
}

/// The content of the tab.
pub async fn section(
    client: &Client,
    csrf: &str,
    can: Can,
    w: &Workload,
) -> Result<String, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT extract(epoch FROM hour)::float8, data FROM engine.traffic
             WHERE workload_id = $1 AND hour > now() - interval '7 days' ORDER BY hour",
            &[&w.id],
        )
        .await?;
    let hours: Vec<(i64, Bucket)> = rows
        .iter()
        .filter_map(|row| {
            let bucket = serde_json::from_value(row.get(1)).ok()?;
            Some((row.get::<_, f64>(0) as i64, bucket))
        })
        .collect();
    Ok(render(csrf, can, w, &hours, inventory_routes::now()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;

    fn workload() -> Workload {
        Workload {
            last_deploy_failed: false,
            id: "app".into(),
            uid: String::new(),
            image: "engine/x:1".into(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec!["a.example.com".into()],
            spec: Spec::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: Some(1),
        }
    }

    const ALL: Can = Can { deploy: true, write: true };

    #[test]
    fn forms_change_the_edge_options_and_keep_the_rest_valid() {
        let mut w = workload();
        let on = RuleForm {
            message: "  Yarın dönüyoruz\r\n".into(),
            allow: "203.0.113.7,\n198.51.100.0/24".into(),
            ..RuleForm::default()
        };
        assert_eq!(apply(&mut w, "maintenance-on", &on).unwrap(), "maintenance_on");
        let rule = RuleForm {
            from: " /a ".into(),
            to: "/b".into(),
            status: "301".into(),
            ..RuleForm::default()
        };
        apply(&mut w, "redirect-add", &rule).unwrap();
        for value in ["DENY", "SAMEORIGIN"] {
            let header = RuleForm {
                name: "X-Frame-Options".into(),
                value: value.into(),
                ..RuleForm::default()
            };
            apply(&mut w, "header-add", &header).unwrap();
        }
        w.spec.validate().unwrap();
        assert_eq!(w.spec.edge.headers.len(), 1);
        let maintenance = w.spec.edge.maintenance.clone().unwrap();
        assert_eq!(maintenance.message, "Yarın dönüyoruz");
        assert_eq!(maintenance.allow.len(), 2);
        assert_eq!(super::super::pages::state_look(&w).1, "Bakım modunda");
        apply(&mut w, "maintenance-off", &RuleForm::default()).unwrap();
        let from = RuleForm { from: "/a".into(), ..RuleForm::default() };
        apply(&mut w, "redirect-remove", &from).unwrap();
        assert!(w.spec.edge.maintenance.is_none() && w.spec.edge.redirects.is_empty());
        assert!(apply(&mut w, "nothing", &RuleForm::default()).is_err());
    }

    #[test]
    fn the_tab_escapes_what_was_typed_and_a_reader_gets_no_form() {
        let mut w = workload();
        w.spec.edge.maintenance =
            Some(Maintenance { message: "</textarea><b>".into(), allow: Vec::new() });
        w.spec.edge.redirects = vec![Rule { from: "/a".into(), to: "/<x>".into(), status: 302 }];
        let now = 1_000_000 * HOUR + 5;
        let mut bucket = Bucket::default();
        bucket.record(500, 12.0, 2048, "/<script>?k=v");
        let hours = vec![(now - 5, bucket)];
        let html = render("tok", ALL, &w, &hours, now);
        assert!(!html.contains("<b>") && !html.contains("<x>") && !html.contains("<script>"));
        assert!(html.contains("/rules/maintenance-off") && html.contains("/rules/redirect-add"));
        assert!(html.contains("<rect class=\"bad\"") && html.contains("2 KB"));
        assert!(html.contains("Hata veren adresler") && !html.contains("k=v"));
        let read = render("tok", Can { deploy: false, write: false }, &w, &[], now);
        assert!(!read.contains("<form") && read.contains("sayılmış istek yok"));
    }
}
