// SPDX-License-Identifier: FSL-1.1-ALv2
//! Handlers of the Workloads table, the Coolify resource detail page and the Erişim page. None of
//! them waits for Coolify or the traffic endpoint: a cold cache shows a loading note with a 3 s
//! reload while the fetch runs in the background (see `coolify::get_now`, `traffic::get_now`).

use super::bulk;
use super::host_routes::{RELOAD_WHILE_LOADING, coolify_data, coolify_notes, current};
use super::organize::{chips, query_value};
use super::pages::{self, esc};
use super::traffic::{self, Fetched as Traffic};
use super::{Admin, Signed, access, failed, inventory, not_found, page};
use axum::extract::{Extension, Path, Query, State};
use axum::response::Response;
use contract::store;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
pub struct ListQuery {
    customer: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    q: Option<String>,
    sort: Option<String>,
    dir: Option<String>,
    tag: Option<String>,
    pick: Option<String>,
}

pub(super) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn capped(text: Option<String>, max: usize) -> String {
    text.unwrap_or_default().chars().filter(|c| !c.is_control()).take(max).collect()
}

pub(super) fn resource_uuids(data: &super::coolify::Data) -> Vec<String> {
    data.applications
        .iter()
        .chain(&data.databases)
        .chain(&data.services)
        .filter_map(|item| item.get("uuid").cloned())
        .collect()
}

/// Apps and services answer HTTP; databases have no request traffic.
pub(super) fn web_uuids(data: &super::coolify::Data) -> Vec<String> {
    data.applications
        .iter()
        .chain(&data.services)
        .filter_map(|item| item.get("uuid").cloned())
        .collect()
}

fn loading_body(notes: &[String], loading: bool) -> String {
    let mut html: String =
        notes.iter().map(|n| format!("<p class=\"note\">{}</p>", esc(n))).collect();
    if loading {
        html.push_str(RELOAD_WHILE_LOADING);
    }
    html
}

/// Engine workloads and every Coolify resource in one table.
pub async fn workloads(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<ListQuery>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = store::list_applications(&client).await.map_err(failed)?;
    let shadow = store::list_shadow(&client, pages::SHADOW_ROWS, pages::SHADOW_LOG_CHARS)
        .await
        .map_err(failed)?;
    drop(client);
    let found = admin.coolify.get_now(false).await;
    let data = coolify_data(&found);
    let mut notes = coolify_notes(&found);
    let (owners, traffic) = match &data {
        Some(data) => {
            let resolved = admin.owners.resolve(&resource_uuids(data)).await;
            let report = match admin.traffic.get_now(&web_uuids(data), 1) {
                Traffic::Ok(report) => {
                    notes.extend(report.note(now()));
                    Some(report)
                }
                Traffic::Loading => {
                    notes.push("Trafik sayıları yükleniyor.".to_owned());
                    None
                }
                Traffic::Failed(error) => {
                    notes.push(format!("Trafik sayıları alınamadı: {error}."));
                    None
                }
                Traffic::Disabled => None,
            };
            (resolved.owners, report)
        }
        None => (HashMap::new(), None),
    };
    let rows = inventory::rows(&list, data.as_deref(), &owners, traffic.as_deref());
    let customers = rows.iter().map(|r| r.customer.clone()).filter(|c| !c.is_empty()).collect();
    let filter = inventory::Filter {
        customer: capped(query.customer, 40),
        kind: capped(query.kind, 10),
        status: capped(query.status, 10),
        q: capped(query.q, 80),
        sort: capped(query.sort, 10),
        desc: query.dir.as_deref() == Some("desc"),
        tag: capped(query.tag, 40),
    };
    let base = format!(
        "/workloads?kind={}&status={}&q={}&customer={}&",
        query_value(&filter.kind),
        query_value(&filter.status),
        query_value(&filter.q),
        query_value(&filter.customer),
    );
    let chips = chips(list.iter().flat_map(|w| &w.spec.tags), &filter.tag, &base);
    let picks = me.actor.allows(crate::access::Scope::Deploy).then(|| {
        bulk::Picks::new(list.iter(), query.pick.as_deref() == Some("all"), &admin.protected)
    });
    let shown = inventory::apply(rows, &filter);
    let mut body = loading_body(&notes, matches!(found, super::coolify::Fetched::Loading));
    if me.actor.allows(crate::access::Scope::Write) {
        body.push_str(
            "<p><a class=\"btn primary\" href=\"/workloads/new\">Yeni uygulama</a> \
             <a class=\"btn\" href=\"/workloads/new/database\">Yeni veritabanı</a></p>",
        );
    }
    body.push_str(&chips);
    body.push_str(&inventory::workloads_page(
        &shown,
        &customers,
        &filter,
        now(),
        traffic.is_some(),
        picks.as_ref().map(|picks| (me.csrf.as_str(), picks)),
    ));
    body.push_str(&pages::shadow_section(&shadow));
    Ok(page(&me, "workloads", "Tüm kaynaklar", &body))
}

#[derive(Deserialize)]
pub struct AccessQuery {
    days: Option<u32>,
    /// ISO 3166 code picked on the map: the resources list narrows to its requests.
    country: Option<String>,
}

/// The access map: where requests come from and which resources and customers take them.
pub async fn access(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<AccessQuery>,
) -> Result<Response, Response> {
    let days = query.days.filter(|d| traffic::RANGES.contains(d)).unwrap_or(1);
    if !admin.traffic.enabled() {
        let note = vec![
            "Trafik servisi tanımlı değil (adresi DEPLOYVERA_OWNER_LOOKUP_URL'den gelir)."
                .to_owned(),
        ];
        return Ok(page(&me, "access", "Ziyaretçiler", &loading_body(&note, false)));
    }
    let found = admin.coolify.get_now(false).await;
    let mut notes = coolify_notes(&found);
    let mut loading = matches!(found, super::coolify::Fetched::Loading);
    let Some(data) = coolify_data(&found) else {
        return Ok(page(&me, "access", "Ziyaretçiler", &loading_body(&notes, loading)));
    };
    let report = match admin.traffic.get_now(&web_uuids(&data), days) {
        Traffic::Ok(report) => {
            notes.extend(report.note(now()));
            report
        }
        Traffic::Loading => {
            notes.push("Coolify'dan ve istek sayaçlarından yükleniyor…".to_owned());
            return Ok(page(&me, "access", "Ziyaretçiler", &loading_body(&notes, true)));
        }
        Traffic::Failed(error) => {
            notes.push(format!("{error}."));
            loading = false;
            return Ok(page(&me, "access", "Ziyaretçiler", &loading_body(&notes, loading)));
        }
        Traffic::Disabled => return Err(not_found(&me)),
    };
    let resolved = admin.owners.resolve(&resource_uuids(&data)).await;
    let mut body = loading_body(&notes, false);
    let country = query
        .country
        .as_deref()
        .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()));
    let server = admin.server_location;
    body.push_str(&access::access_page(days, &report, &data, &resolved.owners, server, country));
    Ok(page(&me, "access", "Ziyaretçiler", &body))
}

/// Everything the customer pages join: the Coolify cache, the host snapshot, owners, traffic.
struct Joined {
    notes: Vec<String>,
    loading: bool,
    data: Option<std::sync::Arc<super::coolify::Data>>,
    snapshot: contract::host::Snapshot,
    owners: HashMap<String, super::owners::Owner>,
    day: Option<std::sync::Arc<traffic::Report>>,
}

async fn join(admin: &Admin) -> Result<Joined, Response> {
    let found = admin.coolify.get_now(false).await;
    let mut notes = coolify_notes(&found);
    let loading = matches!(found, super::coolify::Fetched::Loading);
    let data = coolify_data(&found);
    let (snapshot, _) = current(admin).await?;
    let mut uuids: Vec<String> = data.as_deref().map(resource_uuids).unwrap_or_default();
    uuids.extend(snapshot.containers.iter().filter_map(|c| c.resource_uuid.clone()));
    let owners = admin.owners.resolve(&uuids).await.owners;
    let day = match (
        &data,
        admin.traffic.get_now(&data.as_deref().map(web_uuids).unwrap_or_default(), 1),
    ) {
        (Some(_), Traffic::Ok(report)) => {
            notes.extend(report.note(now()));
            Some(report)
        }
        (Some(_), Traffic::Failed(error)) => {
            notes.push(format!("Trafik sayıları alınamadı: {error}."));
            None
        }
        _ => None,
    };
    Ok(Joined { notes, loading, data, snapshot, owners, day })
}

fn bare(text: Option<String>) -> String {
    capped(text, 80)
}

#[derive(Deserialize)]
pub struct CustomersQuery {
    q: Option<String>,
    sort: Option<String>,
    dir: Option<String>,
}

pub async fn customers(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<CustomersQuery>,
) -> Result<Response, Response> {
    let j = join(&admin).await?;
    let rows = inventory::rows(&[], j.data.as_deref(), &j.owners, j.day.as_deref());
    let all = super::customers::collect(&j.snapshot, &j.owners);
    let mut body = loading_body(&j.notes, j.loading);
    body.push_str(&super::customers::index_page(
        &all,
        &rows,
        &bare(query.q),
        &capped(query.sort, 12),
        query.dir.as_deref() == Some("desc"),
    ));
    Ok(page(&me, "customers", "Müşteriler", &body))
}

pub async fn customer(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(code): Path<String>,
) -> Result<Response, Response> {
    if !super::customers::code_ok(&code) {
        return Err(not_found(&me));
    }
    let j = join(&admin).await?;
    let all = super::customers::collect(&j.snapshot, &j.owners);
    let Some(c) = all.get(&code) else {
        return Err(not_found(&me));
    };
    let rows = inventory::rows(&[], j.data.as_deref(), &j.owners, j.day.as_deref());
    let web = j.data.as_deref().map(web_uuids).unwrap_or_default();
    let week = match admin.traffic.get_now(&web, 7) {
        Traffic::Ok(report) => Some(report),
        _ => None,
    };
    let apps = super::customers::directory(j.data.as_deref());
    let mut body = loading_body(&j.notes, j.loading);
    body.push_str(&super::customers::detail_page(
        c,
        &rows,
        &j.owners,
        &apps,
        week.as_deref(),
        now(),
    ));
    Ok(page(&me, "customers", &code, &body))
}

/// Coolify's resources and the customers for the command palette: the same join as `/search`.
pub(super) async fn palette_rows(
    admin: &Admin,
    list: &[contract::model::Workload],
) -> Result<(Vec<inventory::Row>, Vec<[String; 2]>), Response> {
    let j = join(admin).await?;
    let rows = inventory::rows(list, j.data.as_deref(), &j.owners, None);
    let customers = super::customers::collect(&j.snapshot, &j.owners)
        .into_values()
        .map(|c| [c.code, c.email])
        .collect();
    Ok((rows, customers))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
}

pub async fn search(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<SearchQuery>,
) -> Result<Response, Response> {
    let mut j = join(&admin).await?;
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = store::list_applications(&client).await.map_err(failed)?;
    drop(client);
    let imported: Vec<String> =
        list.iter().filter_map(|w| w.id.strip_prefix("cf-").map(str::to_owned)).collect();
    j.owners.extend(admin.owners.resolve(&imported).await.owners);
    let q = bare(query.q);
    let rows = inventory::rows(&list, j.data.as_deref(), &j.owners, None);
    let all = super::customers::collect(&j.snapshot, &j.owners);
    let apps = super::customers::directory(j.data.as_deref());
    let mut body = loading_body(&j.notes, j.loading);
    body.push_str(&super::customers::search_page(&q, &all, &rows, &j.snapshot, &j.owners, &apps));
    Ok(page(&me, "customers", "Ara", &body))
}

#[derive(Deserialize)]
pub struct CanvasQuery {
    customer: Option<String>,
    project: Option<String>,
}

pub struct CanvasView {
    pub value: serde_json::Value,
    pub filter: super::canvas::Filter,
    pub notes: Vec<String>,
    pub loading: bool,
}

pub fn notes_html(notes: &[String], loading: bool) -> String {
    loading_body(notes, loading)
}

/// The board's data. Never waits for Coolify or the traffic endpoint; the host snapshot being
/// unavailable only leaves containers out.
pub async fn canvas_view(
    admin: &Admin,
    entries: &[super::canvas::Entry],
    query: CanvasQuery,
) -> CanvasView {
    let found = admin.coolify.get_now(false).await;
    let mut notes = coolify_notes(&found);
    let loading = matches!(found, super::coolify::Fetched::Loading);
    let data = coolify_data(&found);
    let snapshot = match current(admin).await {
        Ok((snapshot, _)) => snapshot,
        Err(_) => {
            notes.push("Sunucu anlık görüntüsü yok: konteynerler gösterilmiyor.".to_owned());
            contract::host::Snapshot { containers: Vec::new(), facts: None, detail_age_secs: None }
        }
    };
    let mut uuids: Vec<String> = data.as_deref().map(resource_uuids).unwrap_or_default();
    uuids.extend(snapshot.containers.iter().filter_map(|c| c.resource_uuid.clone()));
    let owners = admin.owners.resolve(&uuids).await.owners;
    let web = data.as_deref().map(web_uuids).unwrap_or_default();
    let report = |days| match data.as_ref().map(|_| admin.traffic.get_now(&web, days)) {
        Some(Traffic::Ok(report)) => Some(report),
        _ => None,
    };
    let (day, week) = (report(1), report(7));
    notes.extend(day.as_ref().and_then(|report| report.note(now())));
    let filter = super::canvas::Filter {
        customer: capped(query.customer, 64),
        project: capped(query.project, 64),
    };
    let input = super::canvas::Input {
        entries,
        data: data.as_deref(),
        snapshot: &snapshot,
        owners: &owners,
        day: day.as_deref(),
        week: week.as_deref(),
    };
    CanvasView { value: super::canvas::build(&input, &filter), filter, notes, loading }
}
