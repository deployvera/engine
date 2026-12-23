// SPDX-License-Identifier: FSL-1.1-ALv2
//! The create and edit forms: what the operator types becomes the JSON body the `/v1` handlers
//! take (`workloads::create`, `workloads::update`), which stay the only place that validates it.
//! This module only turns text fields into that JSON (and refuses what is not even a number), and
//! draws the forms.

use super::pages::{csrf_field, esc, source_line, without_userinfo};
use super::ui::crumbs;
use contract::model::{DeployStep, MAX_COMMAND_BYTES, Source, Workload, WwwRedirect};
use serde::Deserialize;
use serde_json::{Map, Value, json};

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
}

fn hosts_of(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect()
}

fn number(label: &str, text: &str) -> Result<Option<i64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| format!("{label} tam sayı olmalı"))
}

fn source_of(form: &WorkloadForm) -> Result<Option<Value>, String> {
    let git_ref = form.git_ref.trim();
    match form.kind.as_str() {
        "git" if form.url.trim().is_empty() => Err("git kaynağı için adres gerekli".to_owned()),
        "git" if git_ref.is_empty() => Ok(Some(json!({"kind": "git", "url": form.url.trim()}))),
        "git" => Ok(Some(json!({"kind": "git", "url": form.url.trim(), "ref": git_ref}))),
        "image" if form.image.trim().is_empty() => Err("imaj kaynağı için imaj gerekli".to_owned()),
        "image" => Ok(Some(json!({"kind": "image", "image": form.image.trim()}))),
        "" => Ok(None),
        _ => Err("kaynak git, imaj veya boş olmalı".to_owned()),
    }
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

/// The other settings as `spec` has them; `Null` is unset. An untouched command keeps the stored
/// text and its timeout.
fn settings_of(form: &WorkloadForm, current: &contract::model::Spec) -> Vec<(&'static str, Value)> {
    let text = |value: &str| {
        let value = value.trim();
        if value.is_empty() { Value::Null } else { json!(value) }
    };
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
    out.push(("tags", if tags.is_empty() { Value::Null } else { json!(tags) }));
    out
}

/// The `POST /v1/workloads` body. Replicas default to 1 as in the API; the id is passed through
/// untouched for the API to check.
pub fn create_body(form: &WorkloadForm) -> Result<Value, String> {
    let mut body = Map::new();
    body.insert("id".into(), json!(form.id.trim()));
    if let Some(source) = source_of(form)? {
        body.insert("source".into(), source);
    }
    if let Some(port) = number("Port", &form.port)? {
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
    for (name, value) in settings_of(form, &Default::default()) {
        if !value.is_null() {
            spec.insert(name.into(), value);
        }
    }
    if !spec.is_empty() {
        body.insert("spec".into(), Value::Object(spec));
    }
    if let Some(replicas) = number("Kopya sayısı", &form.replicas)? {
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
    let port = number("Port", &form.port)?;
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
    if let Some(source) = source_of(form)? {
        // The form shows a URL without credentials; submitting it unchanged must not strip them.
        let unchanged = form_matches_source(form, current.source.as_ref());
        if !unchanged {
            patch.insert("source".into(), keep_build_paths(source, current.source.as_ref()));
        }
    }
    let site = (current.spec.publish_directory.as_deref(), current.spec.spa);
    let commands = commands_of(form);
    let settings = settings_of(form, &current.spec);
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
            // `tags` is a list: it is left out, not set to null.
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

/// The form has no fields for `base_directory`/`dockerfile`; a changed git URL or ref keeps them.
fn keep_build_paths(mut source: Value, current: Option<&Source>) -> Value {
    if let (Some(Source::Git { base_directory, dockerfile, .. }), Some("git")) =
        (current, source.get("kind").and_then(Value::as_str))
    {
        if let Some(dir) = base_directory {
            source["base_directory"] = json!(dir);
        }
        if let Some(file) = dockerfile {
            source["dockerfile"] = json!(file);
        }
    }
    source
}

fn form_matches_source(form: &WorkloadForm, current: Option<&Source>) -> bool {
    let shown = |text: &str| without_userinfo(text.trim());
    match current {
        Some(Source::Git { url, git_ref, .. }) => {
            form.kind == "git"
                && shown(&form.url) == without_userinfo(url)
                && form.git_ref.trim() == git_ref.as_deref().unwrap_or("")
        }
        Some(Source::Image { image }) => {
            form.kind == "image" && shown(&form.image) == without_userinfo(image)
        }
        None => false,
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
fn command_fields(values: [Option<&str>; 3]) -> String {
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
        .zip(values)
        .map(|((label, name, hint), value)| {
            format!(
                "<p><label>{label}<br><input name=\"{name}\" value=\"{}\" placeholder=\"{hint}\" \
                 autocomplete=\"off\" maxlength=\"{MAX_COMMAND_BYTES}\"></label></p>",
                esc(value.unwrap_or(""))
            )
        })
        .collect()
}

/// The deploy commands, redirect, Dockerfile stage and tags.
fn setting_fields(spec: &contract::model::Spec) -> String {
    let area = |label: &str, name: &str, step: Option<&DeployStep>| {
        format!(
            "<p><label>{label}<br><textarea name=\"{name}\" rows=\"2\" autocomplete=\"off\" \
             spellcheck=\"false\" maxlength=\"{MAX_COMMAND_BYTES}\">\n{}</textarea></label></p>",
            esc(step.map_or("", |step| &step.command))
        )
    };
    let mut out = area(
        "Yayın öncesi komut (yeni imajla ayrı konteynerde, birimler bağlı değil; boş: yok)",
        "pre_deploy",
        spec.pre_deploy.as_ref(),
    );
    out.push_str(&area(
        "Yayın sonrası komut (yeni konteynerde, trafik taşınmadan önce; boş: yok)",
        "post_deploy",
        spec.post_deploy.as_ref(),
    ));
    let redirect = match spec.www_redirect {
        Some(WwwRedirect::Www) => "www",
        Some(WwwRedirect::NonWww) => "non-www",
        None => "",
    };
    out.push_str(&choice(
        "www_redirect",
        "www yönlendirmesi (iki alan adı da aşağıda olmalı)",
        redirect,
        &[
            ("", "yok: ikisi de uygulamayı açar"),
            ("www", "www'li adrese yönlendir"),
            ("non-www", "www'siz adrese yönlendir"),
        ],
    ));
    out.push_str(&field(
        "Dockerfile hedef aşaması (yalnız Dockerfile; boş: son aşama)",
        "dockerfile_target",
        spec.dockerfile_target.as_deref().unwrap_or(""),
        "runner",
    ));
    out.push_str(&field(
        "Etiketler (en çok 10; boşluk veya virgülle ayır)",
        "tags",
        &spec.tags.join(" "),
        "prod api",
    ));
    out
}

fn source_fields(kind: &str, url: &str, git_ref: &str, image: &str) -> String {
    let kinds = [("", "henüz yok"), ("git", "git deposu"), ("image", "hazır imaj")];
    let mut out = choice("kind", "Kaynak", kind, &kinds);
    out.push_str(&field("Git adresi (https)", "url", url, "https://github.com/org/app.git"));
    out.push_str(&field("Dal, etiket veya commit (isteğe bağlı)", "git_ref", git_ref, "main"));
    out.push_str(&field("İmaj (imaj kaynağı için)", "image", image, "ghcr.io/org/app:1.2"));
    out
}

pub fn create_form(csrf: &str) -> String {
    let mut out = format!(
        "<form method=\"post\" action=\"/workloads/new\" class=\"ops-form\">{}",
        csrf_field(csrf)
    );
    out.push_str(&field("Kimlik (küçük harf, rakam, tire)", "id", "", "my-app"));
    out.push_str(&source_fields("git", "", "", ""));
    out.push_str(&choice("strategy", "Derleme yöntemi", "", &STRATEGIES));
    out.push_str(&site_fields("", false));
    out.push_str(&command_fields([None; 3]));
    out.push_str(&setting_fields(&Default::default()));
    out.push_str(&field("Uygulamanın dinlediği port", "port", "", "3000"));
    out.push_str(&field("Alan adları (boşluk veya virgülle ayır)", "hosts", "", "app.example.com"));
    out.push_str(&choice(
        "replicas",
        "Kopya sayısı",
        "1",
        &[("1", "1 (çalışsın)"), ("0", "0 (durmuş)")],
    ));
    out.push_str("<p><button class=\"primary\">Uygulama oluştur</button></p></form>");
    out
}

pub fn edit_form(csrf: &str, workload: &Workload) -> String {
    let (kind, url, git_ref, image) = match &workload.source {
        Some(Source::Git { url, git_ref, .. }) => {
            ("git", without_userinfo(url), git_ref.clone().unwrap_or_default(), String::new())
        }
        Some(Source::Image { image }) => {
            ("image", String::new(), String::new(), without_userinfo(image))
        }
        None => ("", String::new(), String::new(), String::new()),
    };
    let id = esc(&workload.id);
    let trail = crumbs(&[
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (Some(format!("/workloads/{}", workload.id)), workload.id.clone()),
        (None, "Düzenle".to_owned()),
    ]);
    let mut out = format!(
        "{trail}<h1>{id}: düzenle</h1><p>Şu anki kaynak: {}</p><form method=\"post\" action=\"/workloads/{id}/edit\" class=\"ops-form\">{}",
        esc(&source_line(workload.source.as_ref())),
        csrf_field(csrf)
    );
    out.push_str(&source_fields(kind, &url, &git_ref, &image));
    out.push_str(&choice(
        "strategy",
        "Derleme yöntemi",
        workload.spec.strategy.as_deref().unwrap_or(""),
        &STRATEGIES,
    ));
    let publish = workload.spec.publish_directory.as_deref().unwrap_or("");
    out.push_str(&site_fields(publish, workload.spec.spa));
    out.push_str(&command_fields(current_commands(&workload.spec)));
    out.push_str(&setting_fields(&workload.spec));
    out.push_str(&field(
        "Port",
        "port",
        &workload.port.map(|p| p.to_string()).unwrap_or_default(),
        "3000",
    ));
    out.push_str(&field(
        "Alan adları (boşluk veya virgülle ayır)",
        "hosts",
        &workload.hosts.join(" "),
        "",
    ));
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
        }
    }

    fn same_as_current() -> WorkloadForm {
        WorkloadForm {
            kind: "git".into(),
            url: "https://git.example.com/org/app.git".into(),
            git_ref: "main".into(),
            port: "3000".into(),
            hosts: "a.example.com, b.example.com".into(),
            ..WorkloadForm::default()
        }
    }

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
        let html = edit_form("c0ffee", &current);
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
        let html = edit_form("c0ffee", &current);
        assert!(html.contains("name=\"post_deploy\"") && html.contains("name=\"tags\""));
    }

    #[test]
    fn forms_escape_what_they_show() {
        let mut current = workload();
        current.hosts = vec!["\"><script>x</script>".into()];
        let html = edit_form("c0ffee", &current);
        assert!(!html.contains("<script>"));
        assert!(html.contains("name=\"csrf\""));
        assert!(!html.contains("pw@"), "credentials of the source never reach the form");
    }
}
