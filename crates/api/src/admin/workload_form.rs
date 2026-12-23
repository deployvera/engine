// SPDX-License-Identifier: FSL-1.1-ALv2
//! The create and edit forms: what the operator types becomes the JSON body the `/v1` handlers
//! take (`workloads::create`, `workloads::update`), which stay the only place that validates it.
//! This module only turns text fields into that JSON (and refuses what is not even a number), and
//! draws the forms.

use super::git_view::branch_input;
use super::pages::{csrf_field, esc, source_line, without_userinfo};
use super::ui::crumbs;
use contract::model::{
    BasicAuth, BuildLimits, DeployStep, Edge, Health, Limits, MAX_COMMAND_BYTES, Source, Spec,
    Volume, Workload, WwwRedirect,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::fmt::Write;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct WorkloadForm {
    pub id: String,
    /// `git`, `image` or empty (no source yet).
    pub kind: String,
    pub url: String,
    pub git_ref: String,
    pub image: String,
    /// `dockerfile`, `railpack` or empty (detect).
    pub strategy: String,
    /// Static site: the directory to serve; empty means an ordinary app.
    pub publish_directory: String,
    /// `on` or empty.
    pub spa: String,
    /// Custom commands; empty means Railpack's own, or the image's.
    pub install_command: String,
    pub build_command: String,
    pub start_command: String,
    /// Deploy commands; empty means none. Textareas, so a multi-line one survives an edit.
    pub pre_deploy: String,
    pub post_deploy: String,
    /// `www`, `non-www` or empty.
    pub www_redirect: String,
    pub dockerfile_target: String,
    /// Space, comma or line separated.
    pub tags: String,
    pub port: String,
    /// Space, comma or line separated.
    pub hosts: String,
    pub replicas: String,
    pub confirm: String,
    /// Build paths of a git source.
    pub base_directory: String,
    pub dockerfile: String,
    pub health_path: String,
    pub health_timeout: String,
    pub health_interval: String,
    pub health_retries: String,
    pub health_start: String,
    pub drain_seconds: String,
    pub memory_mb: String,
    pub cpus: String,
    /// `on` or empty.
    pub read_only: String,
    pub user: String,
    pub build_memory_mb: String,
    pub build_cpus: String,
    /// One `name:/path` per line.
    pub volumes: String,
    pub auth_user: String,
    /// The password, write-only: hashed here, empty keeps the stored one, no page ever shows it.
    pub auth_password: String,
    /// `on` or empty.
    pub noindex: String,
}

fn hosts_of(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect()
}

fn number<T: std::str::FromStr>(label: &str, text: &str) -> Result<Option<T>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| format!("{label}: geçerli bir sayı yaz"))
}

/// A CPU count; `0,5` is read as `0.5`. `nan` and `inf` would be stored as "no limit".
fn cpu_count(label: &str, text: &str) -> Result<Option<f64>, String> {
    match number::<f64>(label, &text.replace(',', "."))? {
        Some(cpus) if !cpus.is_finite() => Err(format!("{label}: geçerli bir sayı yaz")),
        cpus => Ok(cpus),
    }
}

fn source_of(form: &WorkloadForm) -> Result<Option<Value>, String> {
    let filled = |text: &str| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    let source = match form.kind.as_str() {
        "git" => Source::Git {
            url: filled(&form.url).ok_or("git kaynağı için adres gerekli")?,
            git_ref: filled(&form.git_ref),
            base_directory: filled(&form.base_directory),
            dockerfile: filled(&form.dockerfile),
        },
        "image" => {
            Source::Image { image: filled(&form.image).ok_or("imaj kaynağı için imaj gerekli")? }
        }
        "" => return Ok(None),
        _ => return Err("kaynak git, imaj veya boş olmalı".to_owned()),
    };
    serde_json::to_value(source).map(Some).map_err(|error| error.to_string())
}

fn strategy_of(form: &WorkloadForm) -> Result<Option<&str>, String> {
    match form.strategy.trim() {
        "" => Ok(None),
        s @ ("dockerfile" | "railpack" | "compose") => Ok(Some(s)),
        _ => Err("yöntem dockerfile, railpack, compose veya boş olmalı".to_owned()),
    }
}

/// The static site fields as `spec` has them: the directory, and whether it is an SPA.
fn site_of(form: &WorkloadForm) -> (Option<&str>, bool) {
    let publish = form.publish_directory.trim();
    ((!publish.is_empty()).then_some(publish), form.spa == "on")
}

/// The command fields as `spec` has them.
fn commands_of(form: &WorkloadForm) -> [(&'static str, Option<&str>); 3] {
    [
        ("install_command", &form.install_command),
        ("build_command", &form.build_command),
        ("start_command", &form.start_command),
    ]
    .map(|(name, text)| (name, Some(text.trim()).filter(|text| !text.is_empty())))
}

fn current_commands(spec: &contract::model::Spec) -> [Option<&str>; 3] {
    [&spec.install_command, &spec.build_command, &spec.start_command].map(|c| c.as_deref())
}

/// A textarea's text as the command it stands for (a browser sends line breaks as CRLF).
fn command_text(text: &str) -> String {
    text.replace("\r\n", "\n").trim().to_owned()
}

/// `spec.pre_deploy` and `spec.post_deploy`, with what the form says and what is stored.
fn steps_of<'a>(
    form: &'a WorkloadForm,
    spec: &'a contract::model::Spec,
) -> [(&'static str, &'a str, Option<&'a DeployStep>); 2] {
    [
        ("pre_deploy", &form.pre_deploy, spec.pre_deploy.as_ref()),
        ("post_deploy", &form.post_deploy, spec.post_deploy.as_ref()),
    ]
    .map(|(name, text, step)| (name, text.as_str(), step))
}

fn health_of(form: &WorkloadForm) -> Result<Health, String> {
    let unset = Health::default();
    let path = form.health_path.trim();
    Ok(Health {
        path: if path.is_empty() { unset.path } else { path.to_owned() },
        timeout_seconds: number("Sağlık zaman aşımı", &form.health_timeout)?
            .unwrap_or(unset.timeout_seconds),
        interval_ms: number("Sağlık deneme aralığı", &form.health_interval)?
            .unwrap_or(unset.interval_ms),
        retries: number("Sağlık deneme sayısı", &form.health_retries)?.unwrap_or(unset.retries),
        start_period_secs: number("Başlangıç süresi", &form.health_start)?
            .unwrap_or(unset.start_period_secs),
    })
}

fn volumes_of(text: &str) -> Result<Vec<Volume>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, path) = line
                .split_once(':')
                .ok_or_else(|| format!("Kalıcı disk satırı ad:/yol olmalı: {line}"))?;
            Ok(Volume { name: name.trim().to_owned(), path: path.trim().to_owned() })
        })
        .collect()
}

/// bcrypt work factor of a password typed here. The edge computes one hash per request with
/// credentials, so it stays at the usual minimum.
const AUTH_COST: u32 = 10;

/// bcrypt reads no more than 72 bytes: a longer password would silently be cut.
fn password_hash(password: &str) -> Result<String, String> {
    if !(8..=72).contains(&password.len()) {
        return Err("Parola en az 8, en çok 72 bayt olmalı".to_owned());
    }
    bcrypt::hash(password, AUTH_COST).map_err(|_| "Parola özetlenemedi".to_owned())
}

/// `spec.edge`: what the form does not have (the hosts hidden one by one, the traffic rules) is
/// kept.
fn edge_of(form: &WorkloadForm, current: &Edge) -> Result<Edge, String> {
    let (user, password) = (form.auth_user.trim(), form.auth_password.as_str());
    let basic_auth = match (user, password, &current.basic_auth) {
        ("", "", _) => None,
        ("", _, _) => return Err("Parola için kullanıcı adı gerekli".to_owned()),
        (_, "", None) => return Err("Şifreli giriş için parola gerekli".to_owned()),
        (_, "", Some(stored)) => Some(stored.password_hash.clone()),
        _ => Some(password_hash(password)?),
    }
    .map(|password_hash| BasicAuth { username: user.to_owned(), password_hash });
    Ok(Edge { noindex: form.noindex == "on", basic_auth, ..current.clone() })
}

/// The other settings as `spec` has them; `Null` is unset. An untouched command keeps the stored
/// text and its timeout.
fn settings_of(form: &WorkloadForm, current: &Spec) -> Result<Vec<(&'static str, Value)>, String> {
    let text = |value: &str| {
        let value = value.trim();
        if value.is_empty() { Value::Null } else { json!(value) }
    };
    let list = |empty: bool, value: Value| if empty { Value::Null } else { value };
    let mut out: Vec<_> = steps_of(form, current)
        .into_iter()
        .map(|(name, typed, step)| {
            let typed = command_text(typed);
            let value = match step {
                Some(step) if command_text(&step.command) == typed => json!(step),
                _ if typed.is_empty() => Value::Null,
                Some(step) => {
                    json!({"command": typed, "timeout_seconds": step.timeout_seconds})
                }
                None => json!({"command": typed}),
            };
            (name, value)
        })
        .collect();
    out.push(("www_redirect", text(&form.www_redirect)));
    out.push(("dockerfile_target", text(&form.dockerfile_target)));
    let tags = hosts_of(&form.tags);
    out.push(("tags", list(tags.is_empty(), json!(tags))));
    out.push(("health", json!(health_of(form)?)));
    let limits = Limits {
        memory_mb: number("Bellek sınırı", &form.memory_mb)?,
        cpus: cpu_count("İşlemci sınırı", &form.cpus)?,
    };
    out.push(("limits", json!(limits)));
    let drain = number::<u64>("Kapanış bekleme süresi", &form.drain_seconds)?;
    out.push(("drain_seconds", json!(drain.unwrap_or(Spec::default().drain_seconds))));
    out.push(("read_only", json!(form.read_only == "on")));
    out.push(("user", text(&form.user)));
    let build = BuildLimits {
        memory_mb: number("Derleme belleği", &form.build_memory_mb)?,
        cpus: cpu_count("Derleme işlemcisi", &form.build_cpus)?,
    };
    out.push(("build", json!(build)));
    let volumes = volumes_of(&form.volumes)?;
    out.push(("volumes", list(volumes.is_empty(), json!(volumes))));
    out.push(("edge", json!(edge_of(form, &current.edge)?)));
    Ok(out)
}

/// The `POST /v1/workloads` body. Replicas default to 1 as in the API; the id is passed through
/// untouched for the API to check.
pub fn create_body(form: &WorkloadForm) -> Result<Value, String> {
    let mut body = Map::new();
    body.insert("id".into(), json!(form.id.trim()));
    if let Some(source) = source_of(form)? {
        body.insert("source".into(), source);
    }
    if let Some(port) = number::<i64>("Port", &form.port)? {
        body.insert("port".into(), json!(port));
    }
    body.insert("hosts".into(), json!(hosts_of(&form.hosts)));
    let mut spec = Map::new();
    if let Some(strategy) = strategy_of(form)? {
        spec.insert("strategy".into(), json!(strategy));
    }
    let (publish, spa) = site_of(form);
    if let Some(publish) = publish {
        spec.insert("publish_directory".into(), json!(publish));
    }
    if spa {
        spec.insert("spa".into(), json!(true));
    }
    for (name, command) in commands_of(form) {
        if let Some(command) = command {
            spec.insert(name.into(), json!(command));
        }
    }
    let unset = serde_json::to_value(Spec::default()).map_err(|error| error.to_string())?;
    for (name, value) in settings_of(form, &Default::default())? {
        if !value.is_null() && value != unset[name] {
            spec.insert(name.into(), value);
        }
    }
    if !spec.is_empty() {
        body.insert("spec".into(), Value::Object(spec));
    }
    if let Some(replicas) = number::<i64>("Kopya sayısı", &form.replicas)? {
        body.insert("replicas".into(), json!(replicas));
    }
    Ok(Value::Object(body))
}

/// What an edit changes, as the `PATCH /v1/workloads/{id}` body (only the fields that differ from
/// `current`), and whether it touches hosts (which asks for the typed confirmation). Replicas are
/// not part of the form: start and stop are their own buttons.
pub struct Edit {
    pub patch: Value,
    pub changes_hosts: bool,
}

pub fn edit_body(form: &WorkloadForm, current: &Workload) -> Result<Edit, String> {
    let mut patch = Map::new();
    let port = number::<i64>("Port", &form.port)?;
    if port.is_some() && port != current.port.map(i64::from) {
        patch.insert("port".into(), json!(port));
    }
    let mut wanted = hosts_of(&form.hosts);
    wanted.sort();
    wanted.dedup();
    let mut have = current.hosts.clone();
    have.sort();
    let changes_hosts = wanted != have;
    if changes_hosts {
        patch.insert("hosts".into(), json!(wanted));
    }
    if let Some(mut source) = source_of(form)? {
        // The form shows a URL without credentials; submitting it unchanged must not strip them,
        // also when a build path or the ref next to it changed.
        if let Some(Source::Git { url, .. }) = &current.source
            && form.kind == "git"
            && without_userinfo(form.url.trim()) == without_userinfo(url)
        {
            source["url"] = json!(url);
        }
        let unchanged = form_matches_source(form, current.source.as_ref());
        if !unchanged {
            patch.insert("source".into(), source);
        }
    }
    let site = (current.spec.publish_directory.as_deref(), current.spec.spa);
    let commands = commands_of(form);
    let settings = settings_of(form, &current.spec)?;
    let stored = serde_json::to_value(&current.spec).map_err(|error| error.to_string())?;
    let changed = settings.iter().any(|(name, value)| stored[*name] != *value);
    if changed
        || strategy_of(form)? != current.spec.strategy.as_deref()
        || site_of(form) != site
        || commands.map(|(_, command)| command) != current_commands(&current.spec)
    {
        // PATCH replaces the whole spec, so start from the current one.
        let mut spec = stored;
        for (name, value) in settings {
            // `tags` and `volumes` are lists: they are left out, not set to null.
            match spec.as_object_mut() {
                Some(map) if value.is_null() => {
                    map.remove(name);
                }
                Some(map) => {
                    map.insert(name.into(), value);
                }
                None => {}
            }
        }
        spec["strategy"] = strategy_of(form)?.map_or(Value::Null, |s| json!(s));
        let (publish, spa) = site_of(form);
        spec["publish_directory"] = publish.map_or(Value::Null, |p| json!(p));
        spec["spa"] = json!(spa);
        for (name, command) in commands {
            spec[name] = json!(command);
        }
        patch.insert("spec".into(), spec);
    }
    Ok(Edit { patch: Value::Object(patch), changes_hosts })
}

fn form_matches_source(form: &WorkloadForm, current: Option<&Source>) -> bool {
    let shown = |text: &str| without_userinfo(text.trim());
    match current {
        Some(Source::Git { url, git_ref, base_directory, dockerfile }) => {
            let same = |typed: &str, stored: &Option<String>| {
                typed.trim() == stored.as_deref().unwrap_or("")
            };
            form.kind == "git"
                && shown(&form.url) == without_userinfo(url)
                && same(&form.git_ref, git_ref)
                && same(&form.base_directory, base_directory)
                && same(&form.dockerfile, dockerfile)
        }
        Some(Source::Image { image }) => {
            form.kind == "image" && shown(&form.image) == without_userinfo(image)
        }
        None => false,
    }
}

impl WorkloadForm {
    /// What the edit page starts with: the stored values, without any secret.
    fn of(workload: &Workload) -> Self {
        let spec = &workload.spec;
        let own = |text: &Option<String>| text.clone().unwrap_or_default();
        let shown = |number: Option<String>| number.unwrap_or_default();
        let on = |flag: bool| if flag { "on".to_owned() } else { String::new() };
        let step = |step: &Option<DeployStep>| {
            step.as_ref().map(|step| step.command.clone()).unwrap_or_default()
        };
        let mut form = Self {
            id: workload.id.clone(),
            strategy: own(&spec.strategy),
            publish_directory: own(&spec.publish_directory),
            spa: on(spec.spa),
            install_command: own(&spec.install_command),
            build_command: own(&spec.build_command),
            start_command: own(&spec.start_command),
            pre_deploy: step(&spec.pre_deploy),
            post_deploy: step(&spec.post_deploy),
            www_redirect: match spec.www_redirect {
                Some(WwwRedirect::Www) => "www".into(),
                Some(WwwRedirect::NonWww) => "non-www".into(),
                None => String::new(),
            },
            dockerfile_target: own(&spec.dockerfile_target),
            tags: spec.tags.join(" "),
            port: shown(workload.port.map(|port| port.to_string())),
            hosts: workload.hosts.join(" "),
            health_path: spec.health.path.clone(),
            health_timeout: spec.health.timeout_seconds.to_string(),
            health_interval: spec.health.interval_ms.to_string(),
            health_retries: spec.health.retries.to_string(),
            health_start: spec.health.start_period_secs.to_string(),
            drain_seconds: spec.drain_seconds.to_string(),
            memory_mb: shown(spec.limits.memory_mb.map(|mb| mb.to_string())),
            cpus: shown(spec.limits.cpus.map(|cpus| cpus.to_string())),
            read_only: on(spec.read_only),
            user: own(&spec.user),
            build_memory_mb: shown(spec.build.memory_mb.map(|mb| mb.to_string())),
            build_cpus: shown(spec.build.cpus.map(|cpus| cpus.to_string())),
            volumes: spec
                .volumes
                .iter()
                .map(|volume| format!("{}:{}", volume.name, volume.path))
                .collect::<Vec<_>>()
                .join("\n"),
            auth_user: spec
                .edge
                .basic_auth
                .as_ref()
                .map(|a| a.username.clone())
                .unwrap_or_default(),
            noindex: on(spec.edge.noindex),
            ..Self::default()
        };
        match &workload.source {
            Some(Source::Git { url, git_ref, base_directory, dockerfile }) => {
                form.kind = "git".into();
                form.url = without_userinfo(url);
                form.git_ref = own(git_ref);
                form.base_directory = own(base_directory);
                form.dockerfile = own(dockerfile);
            }
            Some(Source::Image { image }) => {
                form.kind = "image".into();
                form.image = without_userinfo(image);
            }
            None => {}
        }
        form
    }
}

fn field(label: &str, name: &str, value: &str, hint: &str) -> String {
    format!(
        "<p><label>{label}<br><input name=\"{name}\" value=\"{}\" placeholder=\"{}\" \
         autocomplete=\"off\" maxlength=\"300\"></label></p>",
        esc(value),
        esc(hint)
    )
}

fn choice(name: &str, label: &str, current: &str, options: &[(&str, &str)]) -> String {
    let rows: String = options
        .iter()
        .map(|(value, text)| {
            let on = if *value == current { " selected" } else { "" };
            format!("<option value=\"{value}\"{on}>{}</option>", esc(text))
        })
        .collect();
    format!("<p><label>{label}<br><select name=\"{name}\">{rows}</select></label></p>")
}

const STRATEGIES: [(&str, &str); 3] = [
    ("", "otomatik (Dockerfile varsa o, yoksa Railpack)"),
    ("dockerfile", "dockerfile"),
    ("railpack", "railpack"),
];

fn site_fields(publish: &str, spa: bool) -> String {
    let mut out = field(
        "Statik site: yayın klasörü (uygulama için boş, deponun tamamı için /)",
        "publish_directory",
        publish,
        "dist",
    );
    out.push_str(&choice(
        "spa",
        "Statik sitede bilinmeyen yollar",
        if spa { "on" } else { "" },
        &[("", "404 döner"), ("on", "index.html döner (tek sayfa uygulaması)")],
    ));
    out
}

/// Like [`field`], as long as a command may be.
fn command_fields(form: &WorkloadForm) -> String {
    let fields = [
        ("Kurulum komutu (yalnız Railpack; boş: otomatik)", "install_command", "npm ci"),
        ("Derleme komutu (yalnız Railpack; boş: otomatik)", "build_command", "npm run build"),
        (
            "Başlatma komutu (/bin/sh -c ile çalışır; boş: imajın komutu)",
            "start_command",
            "node server.js",
        ),
    ];
    fields
        .iter()
        .zip(commands_of(form))
        .map(|((label, name, hint), (_, value))| {
            format!(
                "<p><label>{label}<br><input name=\"{name}\" value=\"{}\" placeholder=\"{hint}\" \
                 autocomplete=\"off\" maxlength=\"{MAX_COMMAND_BYTES}\"></label></p>",
                esc(value.unwrap_or(""))
            )
        })
        .collect()
}

fn area(label: &str, name: &str, value: &str) -> String {
    format!(
        "<p><label>{label}<br><textarea name=\"{name}\" rows=\"2\" autocomplete=\"off\" \
         spellcheck=\"false\" maxlength=\"{MAX_COMMAND_BYTES}\">\n{}</textarea></label></p>",
        esc(value)
    )
}

/// The deploy commands, redirect and tags.
fn setting_fields(form: &WorkloadForm) -> String {
    let mut out = area(
        "Yayın öncesi komut (yeni imajla ayrı konteynerde, birimler bağlı değil; boş: yok)",
        "pre_deploy",
        &form.pre_deploy,
    );
    out.push_str(&area(
        "Yayın sonrası komut (yeni konteynerde, trafik taşınmadan önce; boş: yok)",
        "post_deploy",
        &form.post_deploy,
    ));
    out.push_str(&choice(
        "www_redirect",
        "www yönlendirmesi (iki alan adı da aşağıda olmalı)",
        &form.www_redirect,
        &[
            ("", "yok: ikisi de uygulamayı açar"),
            ("www", "www'li adrese yönlendir"),
            ("non-www", "www'siz adrese yönlendir"),
        ],
    ));
    out.push_str(&field(
        "Etiketler (en çok 10; boşluk veya virgülle ayır)",
        "tags",
        &form.tags,
        "prod api",
    ));
    out
}

/// The settings that are rarely touched, closed by topic; all open after a refusal.
fn advanced_fields(form: &WorkloadForm, open: bool) -> String {
    let section = |title: &str, hint: &str, fields: String| {
        let open = if open { " open" } else { "" };
        format!(
            "<details class=\"more\"{open}><summary>{title}</summary>\
             <p class=\"hint\">{hint}</p>{fields}</details>"
        )
    };
    let health = [
        field("Kontrol yolu", "health_path", &form.health_path, "/"),
        field("Zaman aşımı (sn, 1-600)", "health_timeout", &form.health_timeout, "60"),
        field("Deneme aralığı (ms, 100-10000)", "health_interval", &form.health_interval, "1000"),
        field(
            "Üst üste başarısız deneme sınırı (0: yalnız zaman aşımı)",
            "health_retries",
            &form.health_retries,
            "0",
        ),
        field("Başlangıç süresi (sn, en çok 600)", "health_start", &form.health_start, "0"),
        field(
            "Kapanış bekleme süresi: eski konteyner (sn, en çok 300)",
            "drain_seconds",
            &form.drain_seconds,
            "5",
        ),
    ];
    let limits = [
        field("Bellek (MB)", "memory_mb", &form.memory_mb, "512"),
        field("İşlemci (çekirdek)", "cpus", &form.cpus, "0.5"),
        choice(
            "read_only",
            "Kök dosya sistemi",
            &form.read_only,
            &[("", "yazılabilir"), ("on", "salt okunur (/tmp bellekte)")],
        ),
        field("Kullanıcı (uid veya uid:gid; boş: imajınki)", "user", &form.user, "1000:1000"),
    ];
    let build = [
        field("Alt klasör (boş: deponun kökü)", "base_directory", &form.base_directory, "apps/web"),
        field("Dockerfile yolu (alt klasöre göre)", "dockerfile", &form.dockerfile, "Dockerfile"),
        field(
            "Dockerfile hedef aşaması (yalnız Dockerfile; boş: son aşama)",
            "dockerfile_target",
            &form.dockerfile_target,
            "runner",
        ),
        field("Derleme belleği (MB, en az 256)", "build_memory_mb", &form.build_memory_mb, "2048"),
        field("Derleme işlemcisi (çekirdek)", "build_cpus", &form.build_cpus, "2"),
    ];
    let access = [
        field("Şifreli giriş: kullanıcı adı", "auth_user", &form.auth_user, "kullanici"),
        "<p><label>Parola (en az 8 karakter; boş bırakılırsa mevcut parola kalır)<br>\
         <input type=\"password\" name=\"auth_password\" autocomplete=\"new-password\" \
         maxlength=\"72\"></label></p>"
            .to_owned(),
        choice(
            "noindex",
            "Arama motorları",
            &form.noindex,
            &[("", "dizine ekleyebilir"), ("on", "dizine eklemesin (noindex)")],
        ),
    ];
    [
        section(
            "Sağlık kontrolü",
            "Yeni konteyner yanıt verene kadar trafik taşınmaz. 500'den küçük her yanıt sağlıklı sayılır.",
            health.concat(),
        ),
        section("Kaynak sınırları", "Boş: motorun varsayılanı.", limits.concat()),
        section("Derleme", "Yalnız git kaynağında. Boş sınır: motorun ayarı.", build.concat()),
        section(
            "Kalıcı diskler",
            "Her satıra bir tane: ad:/yol. Diski olan uygulama yayında önce durur, sonra yenisi açılır. \
             Satır silmek veriyi silmez: disk sunucuda kalır, aynı adla eklersen geri bağlanır.",
            area("Diskler", "volumes", &form.volumes),
        ),
        section(
            "Erişim",
            "Parolayı değil özetini yapıştır: htpasswd -nBC 10 kullanici çıktısında ':' sonrası. \
             Kayıtlı özet gösterilmez, boş bırakırsan aynı kalır. Kullanıcı adını silersen şifre kalkar.",
            access.concat(),
        ),
    ]
    .concat()
}

fn source_fields(form: &WorkloadForm) -> String {
    let kinds = [("", "henüz yok"), ("git", "git deposu"), ("image", "hazır imaj")];
    let mut out = choice("kind", "Kaynak", &form.kind, &kinds);
    // A refused form is shown again: a password typed inside an address is not written back.
    let (url, image) = (without_userinfo(&form.url), without_userinfo(&form.image));
    out.push_str(&field(
        "Git adresi (https://... veya git@...)",
        "url",
        &url,
        "https://github.com/org/app.git",
    ));
    let _ = write!(
        out,
        "<div class=\"d5git-ref\">{}</div>",
        branch_input(&form.id, "branches", "Dal, etiket veya commit (isteğe bağlı)", &form.git_ref)
    );
    out.push_str(&field("İmaj (imaj kaynağı için)", "image", &image, "ghcr.io/org/app:1.2"));
    out
}

/// Everything between the id and the buttons, filled with `form`.
fn body_fields(form: &WorkloadForm, open: bool) -> String {
    let mut out = source_fields(form);
    out.push_str(&choice("strategy", "Derleme yöntemi", &form.strategy, &STRATEGIES));
    out.push_str(&site_fields(&form.publish_directory, form.spa == "on"));
    out.push_str(&command_fields(form));
    out.push_str(&setting_fields(form));
    out.push_str(&field("Uygulamanın dinlediği port", "port", &form.port, "3000"));
    out.push_str(&field(
        "Alan adları (boşluk veya virgülle ayır)",
        "hosts",
        &form.hosts,
        "app.example.com",
    ));
    out.push_str(&advanced_fields(form, open));
    out
}

/// Why the last attempt changed nothing, and what has to be typed again.
fn refused(form: &WorkloadForm, what: &str, wrong: Option<&str>) -> String {
    let Some(why) = wrong else { return String::new() };
    let mut why = why.to_owned();
    if !form.auth_password.is_empty() {
        why.push_str(". Parolayı yeniden yaz");
    }
    if [&form.url, &form.image].into_iter().any(|text| without_userinfo(text) != *text) {
        why.push_str(". Adresteki kullanıcı ve parolayı yeniden yaz");
    }
    format!("<p class=\"bad\" role=\"alert\">{what}: {}</p>", esc(&why))
}

/// The empty form, or the refused one with what was typed.
pub fn create_form(csrf: &str, form: &WorkloadForm, wrong: Option<&str>) -> String {
    let mut out = format!(
        "{}<form method=\"post\" action=\"/workloads/new\" class=\"ops-form\">{}",
        refused(form, "Uygulama oluşturulmadı", wrong),
        csrf_field(csrf)
    );
    out.push_str(&field("Kimlik (küçük harf, rakam, tire)", "id", &form.id, "my-app"));
    out.push_str(&body_fields(form, wrong.is_some()));
    out.push_str(&choice(
        "replicas",
        "Kopya sayısı",
        &form.replicas,
        &[("1", "1 (çalışsın)"), ("0", "0 (durmuş)")],
    ));
    out.push_str("<p><button class=\"primary\">Uygulama oluştur</button></p></form>");
    out
}

/// What a new form starts with.
pub fn blank() -> WorkloadForm {
    WorkloadForm { kind: "git".into(), replicas: "1".into(), ..WorkloadForm::default() }
}

/// The edit form; `refusal` is what was typed and why it was not saved.
pub fn edit_form(
    csrf: &str,
    workload: &Workload,
    refusal: Option<(&WorkloadForm, &str)>,
) -> String {
    let stored;
    let (form, wrong) = match refusal {
        Some((form, why)) => (form, Some(why)),
        None => {
            stored = WorkloadForm::of(workload);
            (&stored, None)
        }
    };
    let id = esc(&workload.id);
    let trail = crumbs(&[
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (Some(format!("/workloads/{}", workload.id)), workload.id.clone()),
        (None, "Düzenle".to_owned()),
    ]);
    let mut out = format!(
        "{trail}<h1>{id}: düzenle</h1>{}<p>Şu anki kaynak: {}</p><form method=\"post\" action=\"/workloads/{id}/edit\" class=\"ops-form\">{}",
        refused(form, "Kaydedilmedi", wrong),
        esc(&source_line(workload.source.as_ref())),
        csrf_field(csrf)
    );
    out.push_str(&body_fields(form, wrong.is_some()));
    out.push_str(&format!(
        "<p class=\"mute\">Alan adlarını değiştirmek canlı trafiği taşır: onaylamak için <b class=\"mono\">{id}</b> yaz.</p>\
         <p><input name=\"confirm\" placeholder=\"{id}\" autocomplete=\"off\"></p>\
         <p><button class=\"primary\">Kaydet</button> <a href=\"/workloads/{id}\">Vazgeç</a></p></form>"
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;

    fn workload() -> Workload {
        Workload {
            id: "app".into(),
            uid: String::new(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: Some(3000),
            hosts: vec!["b.example.com".into(), "a.example.com".into()],
            spec: Spec::default(),
            source: Some(Source::Git {
                url: "https://user:pw@git.example.com/org/app.git".into(),
                git_ref: Some("main".into()),
                base_directory: Some("apps/web".into()),
                dockerfile: None,
            }),
            generation: 1,
            observed_generation: 1,
            current_release: None,
            last_deploy_failed: false,
        }
    }

    fn same_as_current() -> WorkloadForm {
        WorkloadForm {
            kind: "git".into(),
            url: "https://git.example.com/org/app.git".into(),
            git_ref: "main".into(),
            base_directory: "apps/web".into(),
            port: "3000".into(),
            hosts: "a.example.com, b.example.com".into(),
            ..WorkloadForm::default()
        }
    }

    const PASSWORD: &str = "correct horse battery";

    #[test]
    fn create_turns_fields_into_the_api_body() {
        let form = WorkloadForm {
            id: " my-app ".into(),
            kind: "git".into(),
            url: "https://git.example.com/o/a.git".into(),
            git_ref: "dev".into(),
            strategy: "railpack".into(),
            port: "8080".into(),
            hosts: "a.example.com\nb.example.com,c.example.com".into(),
            replicas: "0".into(),
            ..WorkloadForm::default()
        };
        assert_eq!(
            create_body(&form).unwrap(),
            json!({"id": "my-app", "source": {"kind": "git", "url": "https://git.example.com/o/a.git", "ref": "dev"},
                   "port": 8080, "hosts": ["a.example.com", "b.example.com", "c.example.com"],
                   "spec": {"strategy": "railpack"}, "replicas": 0})
        );
        let image = WorkloadForm {
            id: "x".into(),
            kind: "image".into(),
            image: "busybox:1".into(),
            ..WorkloadForm::default()
        };
        assert_eq!(
            create_body(&image).unwrap()["source"],
            json!({"kind": "image", "image": "busybox:1"})
        );
    }

    #[test]
    fn non_numbers_and_unknown_choices_are_refused_before_the_api() {
        let bad = |edit: fn(&mut WorkloadForm)| {
            let mut form = WorkloadForm { id: "x".into(), ..WorkloadForm::default() };
            edit(&mut form);
            create_body(&form).is_err()
        };
        assert!(bad(|f| f.port = "80a".into()));
        assert!(bad(|f| f.replicas = "many".into()));
        assert!(bad(|f| f.kind = "ftp".into()));
        assert!(bad(|f| f.kind = "git".into()));
        assert!(bad(|f| f.strategy = "make".into()));
    }

    #[test]
    fn an_unchanged_edit_sends_nothing_and_keeps_source_credentials() {
        let edit = edit_body(&same_as_current(), &workload()).unwrap();
        assert_eq!(edit.patch, json!({}));
        assert!(!edit.changes_hosts);
    }

    #[test]
    fn an_edit_sends_only_what_differs_and_flags_host_changes() {
        let mut form = same_as_current();
        form.port = "4000".into();
        form.hosts = "a.example.com".into();
        form.git_ref = "dev".into();
        form.strategy = "dockerfile".into();
        let edit = edit_body(&form, &workload()).unwrap();
        assert!(edit.changes_hosts);
        assert_eq!(edit.patch["port"], json!(4000));
        assert_eq!(edit.patch["hosts"], json!(["a.example.com"]));
        assert_eq!(edit.patch["source"]["ref"], json!("dev"));
        assert_eq!(edit.patch["source"]["base_directory"], json!("apps/web"), "build paths kept");
        assert_eq!(
            edit.patch["source"]["url"],
            json!("https://user:pw@git.example.com/org/app.git"),
            "a changed ref keeps the stored credentials"
        );
        assert_eq!(edit.patch["spec"]["strategy"], json!("dockerfile"));
        assert_eq!(edit.patch["spec"]["drain_seconds"], json!(5), "the rest of the spec is kept");
    }

    #[test]
    fn static_site_fields_are_sent_kept_and_cleared() {
        let form = WorkloadForm {
            id: "x".into(),
            publish_directory: " dist ".into(),
            spa: "on".into(),
            ..WorkloadForm::default()
        };
        assert_eq!(
            create_body(&form).unwrap()["spec"],
            json!({"publish_directory": "dist", "spa": true})
        );
        let mut current = workload();
        current.spec.publish_directory = Some("dist".into());
        current.spec.spa = true;
        let mut same = same_as_current();
        same.publish_directory = "dist".into();
        same.spa = "on".into();
        assert_eq!(edit_body(&same, &current).unwrap().patch, json!({}));
        let cleared = edit_body(&same_as_current(), &current).unwrap().patch;
        assert_eq!(cleared["spec"]["publish_directory"], Value::Null);
        assert_eq!(cleared["spec"]["spa"], json!(false));
    }

    #[test]
    fn command_fields_are_sent_trimmed_kept_and_cleared() {
        let odd = r#"sh -c 'a' "$(b)"; c"#;
        let form = WorkloadForm {
            id: "x".into(),
            install_command: format!("  {odd} "),
            start_command: "node x.js".into(),
            ..WorkloadForm::default()
        };
        assert_eq!(
            create_body(&form).unwrap()["spec"],
            json!({"install_command": odd, "start_command": "node x.js"})
        );
        let mut current = workload();
        current.spec.build_command = Some(odd.into());
        let mut same = same_as_current();
        same.build_command = odd.into();
        assert_eq!(edit_body(&same, &current).unwrap().patch, json!({}));
        let cleared = edit_body(&same_as_current(), &current).unwrap().patch;
        assert_eq!(cleared["spec"]["build_command"], Value::Null);
        let html = edit_form("c0ffee", &current, None);
        assert!(html.contains("name=\"build_command\"") && html.contains("&quot;$(b)&quot;"));
    }

    #[test]
    fn other_settings_are_sent_kept_and_cleared() {
        let form = WorkloadForm {
            id: "x".into(),
            pre_deploy: "a\r\nb\r\n".into(),
            www_redirect: "www".into(),
            dockerfile_target: " runner ".into(),
            tags: "prod, api".into(),
            ..WorkloadForm::default()
        };
        assert_eq!(
            create_body(&form).unwrap()["spec"],
            json!({"pre_deploy": {"command": "a\nb"}, "www_redirect": "www",
                   "dockerfile_target": "runner", "tags": ["prod", "api"]})
        );
        let mut current = workload();
        current.spec.post_deploy = Some(DeployStep { command: "m\n".into(), timeout_seconds: 9 });
        current.spec.tags = vec!["prod".into()];
        let mut same = same_as_current();
        same.post_deploy = "m\r\n".into();
        same.tags = "prod".into();
        assert_eq!(edit_body(&same, &current).unwrap().patch, json!({}));
        same.post_deploy = "n".into();
        same.tags = String::new();
        let patch = edit_body(&same, &current).unwrap().patch;
        assert_eq!(patch["spec"]["post_deploy"], json!({"command": "n", "timeout_seconds": 9}));
        assert!(patch["spec"].get("tags").is_none());
        let html = edit_form("c0ffee", &current, None);
        assert!(html.contains("name=\"post_deploy\"") && html.contains("name=\"tags\""));
    }

    #[test]
    fn forms_escape_what_they_show() {
        let mut current = workload();
        current.hosts = vec!["\"><script>x</script>".into()];
        let html = edit_form("c0ffee", &current, None);
        assert!(!html.contains("<script>"));
        assert!(html.contains("name=\"csrf\""));
        assert!(!html.contains("pw@"), "credentials of the source never reach the form");
    }

    const HASH: &str = "$2y$10$abcdefghijklmnopqrstuuabcdefghijklmnopqrstuvwxyz01234";

    #[test]
    fn advanced_settings_are_sent_and_an_untouched_form_sends_nothing() {
        let form = WorkloadForm {
            id: "x".into(),
            health_path: "/up".into(),
            memory_mb: "512".into(),
            cpus: "0,5".into(),
            build_memory_mb: "2048".into(),
            volumes: "data:/var/data\r\n\r\n up : /srv/up \r\n".into(),
            auth_user: "ali".into(),
            auth_password: PASSWORD.into(),
            noindex: "on".into(),
            read_only: "on".into(),
            user: "1000:1000".into(),
            drain_seconds: "30".into(),
            ..WorkloadForm::default()
        };
        let spec = create_body(&form).unwrap()["spec"].clone();
        assert_eq!(spec["health"]["path"], "/up");
        assert_eq!(spec["health"]["timeout_seconds"], 60);
        assert_eq!(spec["limits"], json!({"memory_mb": 512, "cpus": 0.5}));
        assert_eq!(spec["build"]["memory_mb"], 2048);
        assert_eq!(
            spec["volumes"],
            json!([{"name": "data", "path": "/var/data"}, {"name": "up", "path": "/srv/up"}])
        );
        let hash = spec["edge"]["basic_auth"]["password_hash"].as_str().unwrap().to_owned();
        assert!(bcrypt::verify(PASSWORD, &hash).unwrap());
        assert_eq!((&spec["drain_seconds"], &spec["read_only"]), (&json!(30), &json!(true)));
        let typed: Spec = serde_json::from_value(spec).unwrap();
        typed.validate().unwrap();

        let mut current = workload();
        current.spec = typed;
        current.spec.edge.noindex_hosts = vec!["a.example.com".into()];
        let same = WorkloadForm::of(&current);
        assert_eq!(edit_body(&same, &current).unwrap().patch, json!({}));
        let mut changed = same;
        changed.auth_user = "veli".into();
        changed.volumes = String::new();
        let patch = edit_body(&changed, &current).unwrap().patch;
        let edge = &patch["spec"]["edge"];
        assert_eq!(edge["basic_auth"], json!({"username": "veli", "password_hash": hash}));
        assert_eq!(edge["noindex_hosts"], json!(["a.example.com"]), "kept");
        assert!(patch["spec"].get("volumes").is_none() && patch.get("source").is_none());
        changed.auth_user = String::new();
        let patch = edit_body(&changed, &current).unwrap().patch;
        assert_eq!(patch["spec"]["edge"]["basic_auth"], Value::Null);
    }

    #[test]
    fn a_refused_form_keeps_what_was_typed_but_no_secret() {
        for bad in [
            |f: &mut WorkloadForm| f.cpus = "nan".into(),
            |f: &mut WorkloadForm| f.volumes = "data".into(),
            |f: &mut WorkloadForm| f.auth_user = "ali".into(),
            |f: &mut WorkloadForm| f.auth_password = PASSWORD.into(),
            |f: &mut WorkloadForm| {
                f.auth_user = "ali".into();
                f.auth_password = "short".into();
            },
            |f: &mut WorkloadForm| f.health_timeout = "-1".into(),
        ] {
            let mut form = WorkloadForm { id: "x".into(), ..WorkloadForm::default() };
            bad(&mut form);
            assert!(create_body(&form).is_err(), "{form:?}");
        }
        let mut current = workload();
        current.spec.edge.basic_auth =
            Some(BasicAuth { username: "ali".into(), password_hash: HASH.into() });
        assert!(!edit_form("c0ffee", &current, None).contains(HASH));
        let typed = WorkloadForm {
            url: "https://u:hunter2@example.com/a.git".into(),
            auth_password: PASSWORD.into(),
            volumes: "data:/d".into(),
            ..WorkloadForm::default()
        };
        for html in [
            create_form("c0ffee", &typed, Some("<x>")),
            edit_form("c0ffee", &current, Some((&typed, "<x>"))),
        ] {
            assert!(html.contains("data:/d</textarea>") && html.contains("&lt;x&gt;"));
            assert!(html.contains("<details class=\"more\" open>"));
            assert!(!html.contains(HASH) && !html.contains("hunter2"));
            assert!(!html.contains(PASSWORD));
        }
    }
}
