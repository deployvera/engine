// SPDX-License-Identifier: FSL-1.1-ALv2
//! The manual "Import from Coolify" page, pure part: what a Coolify application would become as
//! an engine workload, whether it was imported before, and the page that shows it. Nothing here
//! touches the network or the database (`import_routes.rs` does), and nothing is ever written to
//! Coolify. Every text goes through `esc`; Coolify data arrives allow-listed (`coolify::pick`).
//!
//! The mapping is deliberately small. An application becomes a workload with `replicas 0` and no
//! hosts (Coolify still owns the domains; the host moves at cutover), id `cf-<coolify uuid>`,
//! a git source, the build strategy and the first exposed port. Environment variable *names* are
//! recorded for the operator; values are never read.

use super::coolify::{Data, Item};
use contract::model::{Spec, WwwRedirect};

/// The [`SETTING_FIELDS`] of one application's own page.
pub type Raw = serde_json::Map<String, serde_json::Value>;
use super::owners::Owner;
use super::pages::{csrf_field, esc, pill};
use super::ui::{card, empty};
use contract::host::is_resource_uuid;
use contract::model::valid_workload_id;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

/// The Coolify project that holds DeployVera's own platform: listed apart, never ticked by default.
pub const PLATFORM_PROJECT: &str = "DeployVera";
/// A form body is capped at 4 KiB by the admin router; at ~27 bytes per ticked row this is safe.
pub const MAX_PER_IMPORT: usize = 100;

pub fn workload_id(uuid: &str) -> String {
    format!("{}{uuid}", contract::model::IMPORT_PREFIX)
}

/// What the import would write for one application.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub workload_id: String,
    pub url: String,
    pub git_ref: Option<String>,
    /// `dockerfile` or `railpack`.
    pub strategy: &'static str,
    pub port: Option<i32>,
    /// `Source::Git.base_directory`: unset is the repository root.
    pub base_directory: Option<String>,
    /// `Source::Git.dockerfile`: unset is `Dockerfile` at the base directory.
    pub dockerfile: Option<String>,
    /// `spec.publish_directory`: set for a static site (Coolify's static build pack or its "is
    /// static" switch).
    pub publish_directory: Option<String>,
    /// `spec.spa`.
    pub spa: bool,
    pub settings: Settings,
    /// Coolify did not give the commands to this token (or the application's page did not load).
    pub commands_hidden: bool,
    /// SHA-256 of the mapped fields; a different one later means Coolify changed.
    pub hash: String,
    pub notes: Vec<String>,
}

/// Spec fields Coolify owns: `Some` sets one, `None` clears it, a field that is not listed is
/// left as it is. Commands may hold secrets, so `Debug` shows the names only.
#[derive(Clone, PartialEq, Default)]
pub struct Settings(pub BTreeMap<&'static str, Option<String>>);

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl Settings {
    /// The values as `spec` stores them.
    pub fn spec_values(&self) -> serde_json::Map<String, serde_json::Value> {
        self.0
            .iter()
            .filter_map(|(name, value)| {
                let value = value.clone()?;
                let value = match *name {
                    "pre_deploy" | "post_deploy" => serde_json::json!({"command": value}),
                    _ => value.into(),
                };
                Some(((*name).to_owned(), value))
            })
            .collect()
    }
}

/// Engine field, Coolify field and the word the page uses.
const COMMANDS: [(&str, &str, &str); 5] = [
    ("install_command", "install_command", "kurulum komutu"),
    ("build_command", "build_command", "derleme komutu"),
    ("start_command", "start_command", "başlatma komutu"),
    ("pre_deploy", "pre_deployment_command", "yayın öncesi komut"),
    ("post_deploy", "post_deployment_command", "yayın sonrası komut"),
];

/// The fields of an application's own page that the import reads and the inventory copy never
/// holds (commands may carry secrets).
pub const SETTING_FIELDS: [&str; 7] = [
    "install_command",
    "build_command",
    "start_command",
    "pre_deployment_command",
    "post_deployment_command",
    "redirect",
    "dockerfile_target_build",
];

/// What Coolify's `fqdn` list names, without scheme, port and path.
fn domain_names(item: &Item) -> Vec<String> {
    item.get("fqdn")
        .map_or("", String::as_str)
        .split(',')
        .filter_map(|url| {
            let rest = url.trim().split_once("://").map_or(url.trim(), |(_, rest)| rest);
            let host = rest.split(['/', ':']).next()?.to_ascii_lowercase();
            (!host.is_empty()).then_some(host)
        })
        .collect()
}

/// `raw` holds the [`SETTING_FIELDS`] Coolify returned: a key that is there with `null` or an
/// empty text clears the engine's field, a missing key leaves it.
fn settings_of(
    item: &Item,
    raw: &Raw,
    strategy: &'static str,
    publish: Option<&str>,
    notes: &mut Vec<String>,
) -> Settings {
    let mut out = Settings::default();
    let dockerfile = strategy == "dockerfile";
    // A value the engine's own validation refuses is not carried over.
    let fits = |name: &str, value: &str| {
        let mut spec = serde_json::json!({"strategy": strategy});
        if let Some(publish) = publish {
            spec["publish_directory"] = publish.into();
        }
        spec[name] = match name {
            "pre_deploy" | "post_deploy" => serde_json::json!({"command": value}),
            _ => value.into(),
        };
        serde_json::from_value::<Spec>(spec).is_ok_and(|spec| spec.validate().is_ok())
    };
    let text = |key: &str| raw.get(key).map(|value| value.as_str().unwrap_or("").trim());
    let mut carried = Vec::new();
    for (name, theirs, word) in COMMANDS {
        // Commands the engine never runs for this kind of application.
        if (dockerfile && matches!(name, "install_command" | "build_command"))
            || (publish.is_some() && name == "start_command")
        {
            out.0.insert(name, None);
            continue;
        }
        let Some(value) = text(theirs) else { continue };
        // Coolify runs a deploy command as one line (`sh -c`, newlines turned into spaces).
        let value = value.replace("\r\n", " ").replace(['\r', '\n'], " ");
        if value.is_empty() {
            out.0.insert(name, None);
        } else if dockerfile && name == "start_command" {
            // Coolify does not use it here; carrying a leftover would replace the image's CMD.
            notes.push(format!("{word} var ama Dockerfile uygulamasında aktarılmaz"));
        } else if fits(name, &value) {
            out.0.insert(name, Some(value));
            carried.push(word);
        } else {
            notes.push(format!("{word} motorun sınırlarına uymuyor, aktarılmaz"));
        }
    }
    if !carried.is_empty() {
        notes.push(format!("aktarılacak: {}", carried.join(", ")));
    }
    if out.0.get("pre_deploy").is_some_and(Option::is_some) {
        notes.push(
            "yayın öncesi komut motorda yeni imajla ayrı konteynerde çalışır (Coolify eski \
             konteynerde çalıştırır)"
                .into(),
        );
    }
    if let Some(mode) = text("redirect") {
        let hosts = domain_names(item);
        let paired = serde_json::from_value::<WwwRedirect>(mode.into())
            .ok()
            .filter(|mode| hosts.iter().any(|host| mode.target(host, &hosts).is_some()));
        if paired.is_some() {
            notes.push(format!("yönlendirme: {mode}"));
        }
        out.0.insert("www_redirect", paired.map(|_| mode.to_owned()));
    }
    if !dockerfile {
        out.0.insert("dockerfile_target", None);
    } else if let Some(target) = text("dockerfile_target_build") {
        if target.is_empty() {
            out.0.insert("dockerfile_target", None);
        } else if fits("dockerfile_target", target) {
            notes.push(format!("Dockerfile hedef aşaması: {target}"));
            out.0.insert("dockerfile_target", Some(target.to_owned()));
        } else {
            notes.push("Dockerfile hedef aşamasının adı kabul edilmiyor, aktarılmaz".into());
        }
    }
    out
}

/// Why an application cannot be imported, with a short code the page and tests can match on.
#[derive(Debug, Clone, PartialEq)]
pub struct Unsupported {
    pub code: &'static str,
    pub reason: String,
}

fn no(code: &'static str, reason: impl Into<String>) -> Unsupported {
    Unsupported { code, reason: reason.into() }
}

fn hash_of(
    url: &str,
    git_ref: Option<&str>,
    strategy: &str,
    port: Option<i32>,
    base: Option<&str>,
    dockerfile: Option<&str>,
    (site, settings): (Option<(&str, bool)>, &Settings),
) -> String {
    let mut text = format!(
        "{url}\n{}\n{strategy}\n{}\n{}\n{}",
        git_ref.unwrap_or(""),
        port.map_or(0, i32::from),
        base.unwrap_or(""),
        dockerfile.unwrap_or("")
    );
    // Only for static sites: the hashes of rows imported before them stay as they are.
    if let Some((publish, spa)) = site {
        let _ = write!(text, "\n{publish}\n{spa}");
    }
    // Only what is set, for the same reason.
    for (name, value) in &settings.0 {
        if let Some(value) = value {
            let _ = write!(text, "\n{name}={value}");
        }
    }
    Sha256::digest(text.as_bytes()).iter().fold(String::with_capacity(64), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// `owner/repo` as GitHub-App sources store it.
fn is_short_repo(text: &str) -> bool {
    let plain = |part: &str| {
        !part.is_empty()
            && part.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
            && part != "."
            && part != ".."
    };
    text.split_once('/').is_some_and(|(owner, repo)| plain(owner) && plain(repo))
}

/// Coolify's base directory and Dockerfile location as the engine's `Source::Git` fields. The
/// root (`/` or empty) and, for the dockerfile strategy, the default `/Dockerfile` stay unset; a
/// value the contract validator (`builder::clean_relative_path`) refuses is unsupported with its
/// message.
fn layout(item: &Item, strategy: &str) -> Result<(Option<String>, Option<String>), Unsupported> {
    let plain = |key: &str| item.get(key).map_or("", |v| v.trim());
    let check = |name: &str, value: &str| {
        builder::clean_relative_path(value)
            .map_err(|error| no("unsupported_path", format!("{name} {value:?}: {error}")))
    };
    let base = plain("base_directory");
    let base = check("base_directory", base)?.map(|_| base.to_owned());
    let file = plain("dockerfile_location");
    let dockerfile = if strategy == "dockerfile" && !file.is_empty() {
        check("dockerfile_location", file)?
            .filter(|clean| clean != "Dockerfile")
            .map(|_| file.to_owned())
    } else {
        None
    };
    Ok((base, dockerfile))
}

/// The publish directory and SPA switch of a static site, `(None, false)` for anything else. The
/// switches (`is_static`, `is_spa`) come from the application's own page; see `import_routes`.
fn static_of(item: &Item, pack: &str) -> Result<(Option<String>, bool), Unsupported> {
    let flag = |key: &str| item.get(key).is_some_and(|v| v == "true");
    if item.contains_key("settings_unknown") {
        return Err(no("settings", "Coolify bunun statik site olup olmadığını söylemedi"));
    }
    if pack != "static" && (pack == "dockerfile" || !flag("is_static")) {
        return Ok((None, false));
    }
    let publish = item.get("publish_directory").map_or("", |v| v.trim());
    let publish = if publish.is_empty() { "/" } else { publish };
    builder::clean_relative_path(publish).map_err(|error| {
        no("unsupported_path", format!("publish_directory {publish:?}: {error}"))
    })?;
    Ok((Some(publish.to_owned()), flag("is_spa")))
}

/// The first of `ports_exposes` (`3000` or `3000,8080`) and a note when there was more or none.
fn port_of(item: &Item, notes: &mut Vec<String>) -> Option<i32> {
    let list = item.get("ports_exposes").map_or("", |v| v.trim());
    let mut ports = list.split(',').map(str::trim).filter(|p| !p.is_empty());
    let first =
        ports.next().and_then(|p| p.parse::<i32>().ok()).filter(|p| (1..=65535).contains(p));
    if first.is_none() {
        notes.push("Coolify'da kullanılabilir port yok".to_owned());
    } else if ports.next().is_some() {
        notes.push(format!("birden çok port ({list}); ilki kullanılır"));
    }
    first
}

/// Maps one Coolify application. `allow_local` is the API's own switch for `file://` sources.
pub fn propose(item: &Item, raw: &Raw, allow_local: bool) -> Result<Proposal, Unsupported> {
    let uuid = item.get("uuid").map_or("", String::as_str);
    let id = workload_id(uuid);
    if !is_resource_uuid(uuid) || !valid_workload_id(&id) {
        return Err(no("id", "Coolify uuid'sinden geçerli bir uygulama kimliği çıkmıyor"));
    }
    let pack = item.get("build_pack").map_or("", |v| v.trim()).to_ascii_lowercase();
    let strategy = match pack.as_str() {
        "dockerfile" => "dockerfile",
        "nixpacks" | "railpack" | "static" => "railpack",
        "dockercompose" => {
            return Err(no("compose", "Docker Compose uygulamaları henüz desteklenmiyor"));
        }
        "dockerimage" => {
            return Err(no(
                "image",
                "imaj uygulamaları henüz içe aktarılmıyor (registry bilgileri kopyalanmaz)",
            ));
        }
        "" => {
            return Err(no(
                "build_pack",
                "Coolify uygulamanın hangi derleme yöntemini kullandığını söylemedi",
            ));
        }
        other => return Err(no("build_pack", format!("bilinmeyen derleme yöntemi {other:?}"))),
    };
    let (base_directory, dockerfile) = layout(item, strategy)?;
    let (publish_directory, spa) = static_of(item, &pack)?;
    let mut notes = Vec::new();
    if publish_directory.is_some() {
        notes.push("statik site; özel nginx ayarı kopyalanmaz".into());
    }
    let repo = item.get("git_repository").map_or("", |v| v.trim());
    let url = if is_short_repo(repo) {
        notes.push("depo owner/repo olarak verilmiş; github.com varsayıldı".to_owned());
        format!("https://github.com/{repo}")
    } else {
        repo.to_owned()
    };
    // Coolify never shows its deploy keys, so a copied ssh address could not be cloned.
    if url.starts_with("ssh://") || builder::validate_git_url(&url, allow_local).is_err() {
        return Err(no(
            "git_url",
            "depo ssh ile bağlı; Coolify'daki anahtar kopyalanamaz. Kaynağı elle oluşturup Git \
             sekmesinden yeni bir anahtar ekleyin",
        ));
    }
    let branch = item.get("git_branch").map_or("", |v| v.trim());
    let git_ref = (!branch.is_empty()).then(|| branch.to_owned());
    if let Some(git_ref) = &git_ref {
        builder::validate_ref(git_ref).map_err(|_| no("git_ref", "dal adı kabul edilmiyor"))?;
    }
    // Coolify serves a static site on port 80 whatever `ports_exposes` says.
    let port = if publish_directory.is_some() { Some(80) } else { port_of(item, &mut notes) };
    let settings = settings_of(item, raw, strategy, publish_directory.as_deref(), &mut notes);
    let commands_hidden = COMMANDS.iter().any(|(_, theirs, _)| !raw.contains_key(*theirs));
    let hash = hash_of(
        &url,
        git_ref.as_deref(),
        strategy,
        port,
        base_directory.as_deref(),
        dockerfile.as_deref(),
        (publish_directory.as_deref().map(|publish| (publish, spa)), &settings),
    );
    Ok(Proposal {
        workload_id: id,
        url,
        git_ref,
        strategy,
        port,
        base_directory,
        dockerfile,
        publish_directory,
        spa,
        settings,
        commands_hidden,
        hash,
        notes,
    })
}

/// What `engine.coolify_import` holds for one resource.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mapping {
    pub workload_id: String,
    pub spec_hash: String,
    pub imported_at: String,
    pub imported_by: String,
    pub env_names: Vec<String>,
    /// The imported workload has replicas or hosts now: it is not the inert copy any more.
    pub serving: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    New,
    UpToDate,
    Changed,
    /// Imported earlier, and the application cannot be mapped now.
    Unmappable,
}

pub struct Row<'a> {
    pub item: &'a Item,
    pub project: String,
    pub environment: String,
    pub platform: bool,
    pub owner: Option<&'a Owner>,
    pub outcome: Result<Proposal, Unsupported>,
    pub mapping: Option<&'a Mapping>,
}

impl Row<'_> {
    pub fn uuid(&self) -> &str {
        self.item.get("uuid").map_or("", String::as_str)
    }

    pub fn state(&self) -> State {
        match (&self.outcome, self.mapping) {
            (_, None) => State::New,
            (Err(_), Some(_)) => State::Unmappable,
            (Ok(p), Some(m)) if p.hash == m.spec_hash => State::UpToDate,
            (Ok(_), Some(_)) => State::Changed,
        }
    }

    /// An import (or re-import) of this row would write something.
    pub fn actionable(&self) -> bool {
        self.outcome.is_ok() && matches!(self.state(), State::New | State::Changed)
    }

    /// Ticked when the page opens: new, mappable, not platform.
    pub fn preselected(&self) -> bool {
        self.actionable() && self.state() == State::New && !self.platform
    }
}

/// A Coolify resource the import does not cover at all.
pub struct Other<'a> {
    pub kind: &'static str,
    pub item: &'a Item,
    pub project: String,
    pub platform: bool,
    pub reason: String,
}

pub struct Plan<'a> {
    pub apps: Vec<Row<'a>>,
    pub others: Vec<Other<'a>>,
}

/// Coolify environment id -> project name.
fn projects_by_environment(data: &Data) -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    for project in &data.projects {
        let name = project.item.get("name").cloned().unwrap_or_default();
        for env in &project.environments {
            if let Some(id) = env.get("id") {
                let env_name = env.get("name").cloned().unwrap_or_default();
                out.insert(id.clone(), (name.clone(), env_name));
            }
        }
    }
    out
}

fn database_reason(item: &Item) -> String {
    let kind = item.get("type").map_or("veritabanı", String::as_str);
    format!("{kind}: henüz desteklenmiyor (motorda volume ve yedek yok)")
}

pub fn plan<'a>(
    data: &'a Data,
    owners: &'a HashMap<String, Owner>,
    mappings: &'a HashMap<String, Mapping>,
    raw: &HashMap<String, Raw>,
    allow_local: bool,
) -> Plan<'a> {
    let places = projects_by_environment(data);
    let place = |item: &Item| -> (String, String, bool) {
        let (project, env) =
            item.get("environment_id").and_then(|id| places.get(id)).cloned().unwrap_or_default();
        let platform = project.eq_ignore_ascii_case(PLATFORM_PROJECT);
        (project, env, platform)
    };
    let mut apps: Vec<Row> = data
        .applications
        .iter()
        .map(|item| {
            let (project, environment, platform) = place(item);
            let uuid = item.get("uuid").map_or("", String::as_str);
            Row {
                item,
                project,
                environment,
                platform,
                owner: owners.get(uuid),
                outcome: propose(item, raw.get(uuid).unwrap_or(&Raw::new()), allow_local),
                mapping: mappings.get(uuid),
            }
        })
        .collect();
    apps.sort_by_key(|row| (row.platform, row.item.get("name").cloned().unwrap_or_default()));
    let mut others = Vec::new();
    for item in &data.databases {
        let (project, _, platform) = place(item);
        others.push(Other {
            kind: "database",
            item,
            project,
            platform,
            reason: database_reason(item),
        });
    }
    for item in &data.services {
        let (project, _, platform) = place(item);
        let reason = "Coolify servisleri (compose): henüz desteklenmiyor".to_owned();
        others.push(Other { kind: "service", item, project, platform, reason });
    }
    Plan { apps, others }
}

fn state_pill(row: &Row) -> String {
    match row.state() {
        State::New if row.outcome.is_ok() => pill("mute", "aktarılmadı"),
        State::New => pill("warn", "desteklenmiyor"),
        State::UpToDate => pill("ok", "aktarıldı"),
        State::Changed => pill("warn", "Coolify tarafı değişti"),
        State::Unmappable => pill("bad", "aktarıldı, artık desteklenmiyor"),
    }
}

fn source_cell(proposal: &Proposal) -> String {
    let at = proposal.git_ref.as_deref().map_or(String::new(), |r| format!(" @ {}", esc(r)));
    let part = |label: &str, value: &Option<String>| {
        value.as_ref().map_or(String::new(), |v| format!("<br>{label} {}", esc(v)))
    };
    format!(
        "<span class=\"mono\">{}</span>{at}{}{}{}{}",
        esc(&proposal.url),
        part("klasör", &proposal.base_directory),
        part("Dockerfile", &proposal.dockerfile),
        part("yayın klasörü", &proposal.publish_directory),
        if proposal.spa { " (SPA)" } else { "" }
    )
}

fn short(text: &str) -> String {
    text.chars().take(12).collect()
}

fn app_row(out: &mut String, row: &Row) {
    let uuid = row.uuid();
    let name = row.item.get("name").map_or(uuid, String::as_str);
    let owner = row.owner.map_or("-".to_owned(), |o| {
        let plan =
            if o.plan.is_empty() { String::new() } else { format!(" \u{b7} {}", esc(&o.plan)) };
        format!("{}{plan}", esc(&o.customer))
    });
    let place = if row.project.is_empty() {
        "-".to_owned()
    } else {
        format!("{} / {}", esc(&row.project), esc(&row.environment))
    };
    let (id, source, strategy, port, detail) = match &row.outcome {
        Ok(p) => (
            esc(&p.workload_id),
            source_cell(p),
            p.strategy.to_owned(),
            p.port.map_or("-".to_owned(), |port| port.to_string()),
            p.notes.iter().map(|n| esc(n)).collect::<Vec<_>>().join("; "),
        ),
        Err(u) => (
            "-".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
            format!("{}: {}", esc(u.code), esc(&u.reason)),
        ),
    };
    let mut extra = String::new();
    if let Some(m) = row.mapping {
        let _ = write!(
            extra,
            "<br><span class=\"meta\">{}, {} tarafından; {} değişken adı saklandı</span>",
            esc(&m.imported_at),
            esc(&m.imported_by),
            m.env_names.len()
        );
        if m.serving && row.state() == State::Changed {
            extra.push_str("<br><span class=\"bad\">bu uygulama şu an trafik alıyor; yeniden aktarmak onu değiştirir</span>");
        }
    }
    let tick = if row.actionable() {
        let on = if row.preselected() { " checked" } else { "" };
        format!(
            "<input type=\"checkbox\" name=\"u\" value=\"{}\"{on} aria-label=\"{} içe aktarılsın\">",
            esc(uuid),
            esc(name)
        )
    } else {
        String::new()
    };
    let _ = write!(
        out,
        "<tr><td>{tick}</td><td>{}<br><span class=\"mono meta\">{}</span></td><td class=\"mono\">{id}</td><td>{owner}</td><td>{place}</td><td>{source}</td><td>{}</td><td>{}</td><td>{}</td><td>{detail}{extra}</td></tr>",
        esc(name),
        esc(&short(uuid)),
        esc(&strategy),
        esc(&port),
        state_pill(row),
    );
}

const APP_HEAD: &str = "<table><tr><th></th><th>Uygulama</th><th>Motor kimliği</th><th>Sahibi</th><th>Proje / ortam</th><th>Kaynak</th><th>Yöntem</th><th>Port</th><th>Durum</th><th>Notlar</th></tr>";

fn other_table(out: &mut String, others: &[&Other]) {
    out.push_str(
        "<table><tr><th>Tür</th><th>Ad</th><th>Proje</th><th>Durum</th><th>Sebep</th></tr>",
    );
    for o in others {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}<br><span class=\"mono meta\">{}</span></td><td>{}</td><td>{}</td><td>{}</td></tr>",
            super::inventory::kind_label(if o.kind == "database" { "db" } else { o.kind }),
            esc(o.item.get("name").map_or("-", String::as_str)),
            esc(&short(o.item.get("uuid").map_or("", String::as_str))),
            esc(&o.project),
            esc(o.item.get("status").map_or("-", String::as_str)),
            esc(&o.reason),
        );
    }
    out.push_str("</table>");
}

/// The dry run: summary, the import form (workloads), platform resources, unsupported resources.
pub fn page(plan: &Plan, csrf: &str, can_write: bool, notes: &[String]) -> String {
    let mut out: String =
        notes.iter().map(|n| format!("<p class=\"note\">{}</p>", esc(n))).collect();
    let count = |f: &dyn Fn(&Row) -> bool| plan.apps.iter().filter(|r| f(r)).count();
    let _ = write!(
        out,
        "<p>Coolify'daki <b class=\"mono\">uygulama tanımlarını</b> elle motora kopyalar; böylece projeler sonra tek tek taşınabilir. \
         Coolify'da hiçbir şey değişmez (salt okunur anahtar, yalnız GET) ve hiçbir şey başlamaz: oluşan uygulamanın <b class=\"mono\">kopyası ve alan adı yoktur</b> \
         (geçişe kadar alan adları Coolify'da kalır). Ortam değişkenlerinin yalnız <b class=\"mono\">adları</b> kaydedilir, değerleri asla. \
         Sen içe aktarana kadar bu sayfa yalnız önizlemedir.</p>\
         <p class=\"meta\">{} uygulama: {} aktarılmadı, {} aktarımdan sonra Coolify'da değişmiş, {} güncel, {} desteklenmiyor. \
         {} veritabanı ve servis aşağıda listeli, henüz desteklenmiyor.</p>",
        plan.apps.len(),
        count(&|r| r.state() == State::New && r.outcome.is_ok()),
        count(&|r| r.state() == State::Changed),
        count(&|r| r.state() == State::UpToDate),
        count(&|r| r.outcome.is_err()),
        plan.others.len(),
    );
    let (platform, customers): (Vec<&Row>, Vec<&Row>) = plan.apps.iter().partition(|r| r.platform);
    let apps_table = |rows: &[&Row]| {
        let mut table = APP_HEAD.to_owned();
        rows.iter().for_each(|row| app_row(&mut table, row));
        table.push_str("</table>");
        table
    };
    if plan.apps.iter().any(|r| r.outcome.as_ref().is_ok_and(|p| p.commands_hidden)) {
        out.push_str(
            "<p class=\"note\">Coolify bu belirtece bazı uygulamaların komutlarını (kurulum, derleme, \
             başlatma, yayın öncesi ve sonrası) vermiyor. Coolify'da varsa aktarımdan sonra elle gir.</p>",
        );
    }
    let _ = write!(out, "<form method=\"post\" action=\"/import\">{}", csrf_field(csrf));
    let body = if customers.is_empty() {
        empty("Müşteri uygulaması yok.")
    } else {
        apps_table(&customers)
    };
    out.push_str(&card("Uygulamalar", "", &body));
    if !platform.is_empty() {
        out.push_str(&card(
            &format!("Platform kaynakları (Coolify projesi {})", esc(PLATFORM_PROJECT)),
            "DeployVera'nın kendi servisleri. Varsayılan olarak hiçbiri işaretli gelmez.",
            &apps_table(&platform),
        ));
    }
    if can_write {
        let _ = write!(
            out,
            "<p>İşaretli satırlar oluşturulur (Coolify'da değiştiyse güncellenir: yalnız kaynak, port, yöntem, komutlar, yönlendirme ve hedef aşaması; kopya sayısı, alan adları ve diğer ayarlar kalır). \
             Bir seferde en fazla {MAX_PER_IMPORT} satır. Onaylamak için <code>import N</code> yaz; N işaretli satır sayısıdır.</p>\
             <p><input name=\"confirm\" autocomplete=\"off\" required placeholder=\"import N\"> <button>İşaretlileri içe aktar</button></p>"
        );
    } else {
        out.push_str("<p class=\"meta\">İçe aktarmak için <code>write</code> yetkili anahtar gerekir; bu oturum yalnız bakabilir.</p>");
    }
    out.push_str("</form>");
    if !plan.others.is_empty() {
        let (platform, rest): (Vec<&Other>, Vec<&Other>) =
            plan.others.iter().partition(|o| o.platform);
        let table = |others: &[&Other]| {
            let mut html = String::new();
            other_table(&mut html, others);
            html
        };
        out.push_str(&card("Henüz desteklenmeyenler", "", &table(&rest)));
        if !platform.is_empty() {
            out.push_str(&card(
                "Henüz desteklenmeyenler: platform kaynakları",
                "",
                &table(&platform),
            ));
        }
    }
    out
}

/// What happened to one submitted row.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Created,
    Updated,
    Skipped(String),
    Failed(String),
}

pub struct Done {
    pub uuid: String,
    pub name: String,
    pub workload_id: String,
    pub outcome: Outcome,
    pub note: String,
}

pub fn result_page(done: &[Done]) -> String {
    let n = |f: fn(&Outcome) -> bool| done.iter().filter(|d| f(&d.outcome)).count();
    let mut out = format!(
        "<p><a href=\"/import\">&larr; İçe aktar</a></p><p>{} oluşturuldu, {} güncellendi, {} atlandı, {} başarısız. \
         Coolify'da hiçbir şey değişmedi, hiçbir şey başlatılmadı.</p><table><tr><th>Uygulama</th><th>Motor kimliği</th><th>Sonuç</th></tr>",
        n(|o| *o == Outcome::Created),
        n(|o| *o == Outcome::Updated),
        n(|o| matches!(o, Outcome::Skipped(_))),
        n(|o| matches!(o, Outcome::Failed(_))),
    );
    for d in done {
        let result = match &d.outcome {
            Outcome::Created => pill("ok", "oluşturuldu"),
            Outcome::Updated => pill("ok", "güncellendi"),
            Outcome::Skipped(why) => format!("{} {}", pill("mute", "atlandı"), esc(why)),
            Outcome::Failed(why) => format!("{} {}", pill("bad", "başarısız"), esc(why)),
        };
        let note = if d.note.is_empty() {
            String::new()
        } else {
            format!("<br><span class=\"meta\">{}</span>", esc(&d.note))
        };
        let _ = write!(
            out,
            "<tr><td>{}<br><span class=\"mono meta\">{}</span></td><td class=\"mono\">{}</td><td>{result}{note}</td></tr>",
            esc(&d.name),
            esc(&short(&d.uuid)),
            esc(&d.workload_id),
        );
    }
    out.push_str("</table>");
    out
}

/// The fields of an import form: the typed confirmation and the ticked uuids (repeated `u`),
/// in order, without duplicates. `csrf` and anything else is ignored here (the CSRF layer has
/// already checked it).
pub fn parse_form(body: &[u8]) -> (String, Vec<String>) {
    let text = String::from_utf8_lossy(body);
    let mut confirm = String::new();
    let mut uuids: Vec<String> = Vec::new();
    for pair in text.split('&') {
        match pair.split_once('=') {
            Some(("confirm", value)) if confirm.is_empty() => confirm = decode(value),
            Some(("u", value)) => {
                let value = decode(value);
                if !uuids.contains(&value) {
                    uuids.push(value);
                }
            }
            _ => {}
        }
    }
    (confirm, uuids)
}

fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                i += 2;
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "aaaaaaaaaaaaaaaaaaaa1111";

    fn app(pairs: &[(&'static str, &str)]) -> Item {
        let mut item: Item = [
            ("uuid", UUID),
            ("name", "Shop"),
            ("git_repository", "https://github.com/acme/shop.git"),
            ("git_branch", "main"),
            ("build_pack", "nixpacks"),
            ("ports_exposes", "3000"),
            ("base_directory", "/"),
            ("dockerfile_location", "/Dockerfile"),
        ]
        .into_iter()
        .map(|(k, v)| (k, v.to_owned()))
        .collect();
        for (key, value) in pairs {
            item.insert(key, (*value).to_owned());
        }
        item
    }

    fn code(pairs: &[(&'static str, &str)]) -> &'static str {
        propose(&app(pairs), &Raw::new(), false).expect_err("must be unsupported").code
    }

    #[test]
    fn nixpacks_and_railpack_become_railpack_and_dockerfile_stays() {
        for pack in ["nixpacks", "railpack", "Nixpacks"] {
            let p = propose(&app(&[("build_pack", pack)]), &Raw::new(), false).unwrap();
            assert_eq!(
                (p.strategy, p.workload_id.as_str()),
                ("railpack", "cf-aaaaaaaaaaaaaaaaaaaa1111")
            );
            assert_eq!((p.port, p.git_ref.as_deref()), (Some(3000), Some("main")));
        }
        let p = propose(&app(&[("build_pack", "dockerfile")]), &Raw::new(), false).unwrap();
        assert_eq!(p.strategy, "dockerfile");
        assert_eq!(p.url, "https://github.com/acme/shop.git");
    }

    #[test]
    fn coolify_settings_are_carried_and_their_values_never_shown() {
        let raw: Raw = serde_json::from_value(serde_json::json!({
            "install_command": "npm ci --token=SECRET", "build_command": null,
            "start_command": "", "pre_deployment_command": "a\nb",
            "post_deployment_command": "x".repeat(3000), "redirect": "non-www",
            "dockerfile_target_build": "runner"
        }))
        .unwrap();
        let fqdn = ("fqdn", "https://a.com,https://www.a.com:3000/x");
        let p = propose(&app(&[fqdn]), &raw, false).unwrap();
        let values = serde_json::Value::Object(p.settings.spec_values());
        assert_eq!(
            values,
            serde_json::json!({"install_command": "npm ci --token=SECRET",
                "pre_deploy": {"command": "a b"}, "www_redirect": "non-www"})
        );
        assert_eq!(p.settings.0.get("build_command"), Some(&None), "cleared");
        assert!(!p.settings.0.contains_key("post_deploy"), "too long: left alone");
        assert!(!p.commands_hidden && !format!("{p:?}").contains("SECRET"));
        assert!(!p.notes.join(" ").contains("SECRET"));
        // A token that gets no commands changes nothing, and the hash says nothing changed.
        let hidden = propose(&app(&[]), &Raw::new(), false).unwrap();
        assert!(hidden.commands_hidden && hidden.settings.spec_values().is_empty());
        assert_ne!(hidden.hash, p.hash);
        let file = propose(&app(&[("build_pack", "dockerfile")]), &raw, false).unwrap();
        assert_eq!(file.settings.0.get("dockerfile_target"), Some(&Some("runner".into())));
        assert_eq!(file.settings.0.get("install_command"), Some(&None));
        assert_eq!(file.settings.0.get("www_redirect"), Some(&None), "only one domain");
    }

    #[test]
    fn static_sites_map_to_a_publish_directory() {
        let plain = propose(&app(&[("build_pack", "static")]), &Raw::new(), false).unwrap();
        assert_eq!((plain.publish_directory.as_deref(), plain.spa), (Some("/"), false));
        assert_eq!((plain.strategy, plain.port), ("railpack", Some(80)));
        let built =
            app(&[("is_static", "true"), ("is_spa", "true"), ("publish_directory", "/dist")]);
        let built = propose(&built, &Raw::new(), false).unwrap();
        assert_eq!((built.publish_directory.as_deref(), built.spa), (Some("/dist"), true));
        // A publish directory left over on an app that is not static says nothing.
        let server = propose(&app(&[("publish_directory", "/dist")]), &Raw::new(), false).unwrap();
        assert_eq!(server.publish_directory, None);
        assert_eq!(server.hash, propose(&app(&[]), &Raw::new(), false).unwrap().hash);
        assert_ne!(built.hash, server.hash);
        assert_eq!(
            code(&[("is_static", "true"), ("publish_directory", "/../x")]),
            "unsupported_path"
        );
        assert_eq!(code(&[("settings_unknown", "true")]), "settings");
    }

    #[test]
    fn compose_image_and_unknown_packs_are_unsupported_with_a_reason() {
        for (pack, expected) in [
            ("dockercompose", "compose"),
            ("dockerimage", "image"),
            ("", "build_pack"),
            ("weird", "build_pack"),
        ] {
            let found = propose(&app(&[("build_pack", pack)]), &Raw::new(), false).unwrap_err();
            assert_eq!(found.code, expected, "{pack}");
            assert!(!found.reason.is_empty());
        }
    }

    #[test]
    fn base_directory_and_dockerfile_location_map_to_the_source_fields() {
        let root = propose(&app(&[]), &Raw::new(), false).unwrap();
        assert_eq!((root.base_directory, root.dockerfile), (None, None));
        let nested = propose(&app(&[("base_directory", "/apps/web")]), &Raw::new(), false).unwrap();
        assert_eq!(nested.base_directory.as_deref(), Some("/apps/web"));
        let docker = propose(
            &app(&[
                ("build_pack", "dockerfile"),
                ("base_directory", "/apps/web"),
                ("dockerfile_location", "/docker/Dockerfile.prod"),
            ]),
            &Raw::new(),
            false,
        )
        .unwrap();
        assert_eq!(docker.dockerfile.as_deref(), Some("/docker/Dockerfile.prod"));
        // The default Dockerfile and empty values stay unset; railpack ignores the location.
        for (pack, file) in
            [("dockerfile", "/Dockerfile"), ("dockerfile", ""), ("nixpacks", "/x/Dockerfile")]
        {
            let p = propose(
                &app(&[("build_pack", pack), ("dockerfile_location", file)]),
                &Raw::new(),
                false,
            )
            .unwrap();
            assert_eq!(p.dockerfile, None, "{pack} {file}");
        }
        let blank = propose(
            &app(&[("base_directory", ""), ("dockerfile_location", "")]),
            &Raw::new(),
            false,
        );
        assert_eq!(blank.unwrap().base_directory, None);
        let same = propose(&app(&[("base_directory", "/")]), &Raw::new(), false).unwrap();
        assert_eq!(same.hash, root.hash);
        assert_ne!(nested.hash, root.hash, "a directory change is detected");
        assert_ne!(docker.hash, nested.hash);
    }

    #[test]
    fn a_path_the_contract_refuses_is_unsupported_with_its_message() {
        for (key, value) in [("base_directory", "/a/../b"), ("base_directory", "/a b")] {
            let found = propose(&app(&[(key, value)]), &Raw::new(), false).unwrap_err();
            assert_eq!(found.code, "unsupported_path");
            assert!(found.reason.contains("without .."), "{}", found.reason);
        }
        let found = propose(
            &app(&[("build_pack", "dockerfile"), ("dockerfile_location", "/../x/Dockerfile")]),
            &Raw::new(),
            false,
        );
        assert_eq!(found.unwrap_err().code, "unsupported_path");
    }

    #[test]
    fn the_repository_must_be_an_https_url_or_owner_slash_repo() {
        assert_eq!(code(&[("git_repository", "git@github.com:acme/shop.git")]), "git_url");
        assert_eq!(code(&[("git_repository", "ssh://git@host/x.git")]), "git_url");
        assert_eq!(code(&[("git_repository", "")]), "git_url");
        let short = propose(&app(&[("git_repository", "acme/shop")]), &Raw::new(), false).unwrap();
        assert_eq!(short.url, "https://github.com/acme/shop");
        assert!(short.notes.iter().any(|n| n.contains("github.com varsayıldı")));
        assert_eq!(code(&[("git_branch", "--upload-pack=x")]), "git_ref");
        assert_eq!(propose(&app(&[("git_branch", "")]), &Raw::new(), false).unwrap().git_ref, None);
    }

    #[test]
    fn the_port_is_the_first_exposed_one_and_odd_values_are_noted() {
        let many = propose(&app(&[("ports_exposes", "8080, 9090")]), &Raw::new(), false).unwrap();
        assert_eq!(many.port, Some(8080));
        assert!(many.notes[0].contains("birden çok port"));
        for bad in ["", "abc", "0", "70000"] {
            let p = propose(&app(&[("ports_exposes", bad)]), &Raw::new(), false).unwrap();
            assert_eq!(p.port, None, "{bad}");
            assert!(p.notes.iter().any(|n| n.contains("kullanılabilir port yok")));
        }
    }

    #[test]
    fn a_bad_uuid_never_makes_an_id() {
        assert_eq!(code(&[("uuid", "short")]), "id");
        assert_eq!(code(&[("uuid", "UPPERCASE0000000000000")]), "id");
    }

    #[test]
    fn the_hash_follows_exactly_the_mapped_fields() {
        let base = propose(&app(&[]), &Raw::new(), false).unwrap();
        let name_only =
            propose(&app(&[("name", "Renamed"), ("status", "exited")]), &Raw::new(), false)
                .unwrap();
        assert_eq!(base.hash, name_only.hash, "names and status are not mapped");
        assert_eq!(base.hash.len(), 64);
        for (key, value) in [
            ("git_branch", "dev"),
            ("ports_exposes", "8080"),
            ("build_pack", "dockerfile"),
            ("git_repository", "https://github.com/acme/other.git"),
        ] {
            assert_ne!(
                base.hash,
                propose(&app(&[(key, value)]), &Raw::new(), false).unwrap().hash,
                "{key}"
            );
        }
    }

    fn data(apps: Vec<Item>, project: &str) -> Data {
        Data {
            projects: vec![super::super::coolify::Project {
                item: [("name", project.to_owned())].into_iter().collect(),
                environments: vec![
                    [("id", "1".to_owned()), ("name", "production".to_owned())]
                        .into_iter()
                        .collect(),
                ],
            }],
            applications: apps
                .into_iter()
                .map(|mut a| {
                    a.insert("environment_id", "1".to_owned());
                    a
                })
                .collect(),
            databases: vec![
                [
                    ("uuid", "bbbbbbbbbbbbbbbbbbbb2222".to_owned()),
                    ("name", "db".to_owned()),
                    ("type", "standalone-postgresql".to_owned()),
                ]
                .into_iter()
                .collect(),
            ],
            services: vec![
                [("uuid", "cccccccccccccccccccc3333".to_owned()), ("name", "svc".to_owned())]
                    .into_iter()
                    .collect(),
            ],
            ..Data::default()
        }
    }

    #[test]
    fn state_is_new_up_to_date_or_changed_and_only_new_customer_rows_are_ticked() {
        let item = app(&[]);
        let current = propose(&item, &Raw::new(), false).unwrap();
        let (owners, mut mappings) = (HashMap::new(), HashMap::new());
        let d = data(vec![item.clone()], "Shop");
        let p = plan(&d, &owners, &mappings, &HashMap::new(), false);
        assert_eq!((p.apps[0].state(), p.apps[0].preselected()), (State::New, true));
        let html = page(&p, "csrfcsrf", true, &[]);
        assert!(html.contains(&format!("value=\"{UUID}\" checked")));
        assert!(html.contains("name=\"csrf\"") && html.contains("henüz desteklenmiyor"));
        assert!(html.contains("standalone-postgresql") && html.contains("Coolify servisleri"));

        mappings.insert(
            UUID.to_owned(),
            Mapping {
                workload_id: current.workload_id.clone(),
                spec_hash: current.hash.clone(),
                ..Mapping::default()
            },
        );
        let p = plan(&d, &owners, &mappings, &HashMap::new(), false);
        assert_eq!((p.apps[0].state(), p.apps[0].actionable()), (State::UpToDate, false));
        assert!(!page_has_tick(&p));

        mappings.get_mut(UUID).unwrap().spec_hash = "0".repeat(64);
        let p = plan(&d, &owners, &mappings, &HashMap::new(), false);
        assert_eq!(
            (p.apps[0].state(), p.apps[0].actionable(), p.apps[0].preselected()),
            (State::Changed, true, false)
        );
        assert!(page_has_tick(&p), "a changed row can be ticked, but is not by default");
        assert!(!page(&p, "c", true, &[]).contains("checked"));

        let unsupported = app(&[("build_pack", "dockercompose")]);
        let d = data(vec![unsupported], "Shop");
        let p = plan(&d, &owners, &mappings, &HashMap::new(), false);
        assert_eq!(p.apps[0].state(), State::Unmappable);
        assert!(!p.apps[0].actionable());
    }

    fn page_has_tick(plan: &Plan) -> bool {
        page(plan, "c", true, &[]).contains("type=\"checkbox\"")
    }

    #[test]
    fn platform_resources_are_listed_apart_and_never_ticked() {
        let d = data(vec![app(&[])], "deployvera");
        let (owners, mappings) = (HashMap::new(), HashMap::new());
        let p = plan(&d, &owners, &mappings, &HashMap::new(), false);
        assert!(p.apps[0].platform && p.apps[0].actionable() && !p.apps[0].preselected());
        let html = page(&p, "c", true, &[]);
        assert!(html.contains("Platform kaynakları") && !html.contains("checked"));
        assert!(html.contains("type=\"checkbox\""), "selectable on purpose");
    }

    #[test]
    fn a_read_only_session_sees_no_import_controls_and_everything_is_escaped() {
        let d = data(vec![app(&[("name", "<script>alert(1)</script>")])], "Shop");
        let (owners, mappings) = (HashMap::new(), HashMap::new());
        let html = page(
            &plan(&d, &owners, &mappings, &HashMap::new(), false),
            "c",
            false,
            &["<b>x</b>".to_owned()],
        );
        assert!(!html.contains("<script>") && !html.contains("<b>x</b>"));
        assert!(!html.contains("name=\"confirm\"") && html.contains("write</code> yetkili"));
    }

    #[test]
    fn the_form_is_read_for_the_confirmation_and_repeated_uuids() {
        let (confirm, uuids) = parse_form(b"csrf=ab&u=one&u=two&u=one&confirm=import+2&x=1");
        assert_eq!(
            (confirm.as_str(), uuids.as_slice()),
            ("import 2", ["one".to_owned(), "two".to_owned()].as_slice())
        );
        assert_eq!(parse_form(b"confirm=import%203").0, "import 3");
        assert_eq!(parse_form(b"").1, Vec::<String>::new());
        assert_eq!(parse_form(b"confirm=%zz%").0, "%zz%");
    }
}
