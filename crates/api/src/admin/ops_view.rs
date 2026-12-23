// SPDX-License-Identifier: FSL-1.1-ALv2
//! The buttons of a workload page and the log page. Only what the session may do is drawn (the
//! server checks again in `ops::check`, so a hand-made POST gets the same 403), and an
//! environment value is never an input of anything here: the forms only ever send values out.

use super::pages::{self, csrf_field, esc, log_box};
use super::ui::{card, crumbs, dialog, dot, empty, facts, icon, links};
use super::{appinfo, customers, host, inventory, ops, publish};
use contract::host::Snapshot;
use contract::model::{EnvScope, Release, Source, Workload, WwwRedirect};
use std::collections::HashMap;
use std::fmt::Write;

/// What the session's token may do.
#[derive(Clone, Copy)]
pub struct Can {
    pub deploy: bool,
    pub write: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    General,
    Environment,
    Danger,
    Deployments,
    Tasks,
    Backups,
    Service,
    Git,
    Parts,
    Volumes,
    Logs,
    Traffic,
    History,
}

impl Tab {
    /// The tab asked for, else the one the finished action (`done`) belongs to.
    pub fn parse(tab: Option<&str>, done: Option<&str>) -> Self {
        match (tab, done) {
            (Some("environment"), _) => Tab::Environment,
            (Some("danger"), _) => Tab::Danger,
            (Some("deployments"), _) => Tab::Deployments,
            (Some("tasks"), _) => Tab::Tasks,
            (Some("backups"), _) => Tab::Backups,
            (Some("service"), _) => Tab::Service,
            (Some("parts"), _) => Tab::Parts,
            (Some("volumes"), _) => Tab::Volumes,
            (Some("traffic"), _) => Tab::Traffic,
            (None, Some(code)) if code.starts_with("maintenance_") || code.starts_with("rule_") => {
                Tab::Traffic
            }
            (Some("git"), _) => Tab::Git,
            (
                None,
                Some(
                    "service_created" | "service_saved" | "template_installed" | "file_saved"
                    | "file_removed",
                ),
            ) => Tab::Service,
            (
                None,
                Some(
                    "env_set" | "env_removed" | "env_bulk" | "env_locked" | "unchanged"
                    | "database_linked" | "database_unlinked",
                ),
            ) => Tab::Environment,
            (None, Some("deploy" | "restart" | "rollback")) => Tab::Deployments,
            (None, Some(code)) if code.starts_with("part_") => Tab::Parts,
            (None, Some(code)) if code.starts_with("task_") => Tab::Tasks,
            (None, Some(code)) if code.starts_with("backup_") => Tab::Backups,
            (None, Some(code)) if code.starts_with("git_") => Tab::Git,
            _ => Tab::General,
        }
    }

    fn is_setting(self) -> bool {
        matches!(self, Tab::General | Tab::Environment | Tab::Danger)
    }
}

pub(super) fn confirm_input(id: &str) -> String {
    format!(
        "<label>Onaylamak için <b class=\"mono\">{}</b> yaz\
         <input name=\"confirm\" autocomplete=\"off\" required></label>",
        esc(id)
    )
}

pub(super) fn form(csrf: &str, action: &str, inner: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{action}\" class=\"act\">{}{inner}</form>",
        csrf_field(csrf)
    )
}

/// Everything above the content of a tab: where it is, its state, the buttons, the tabs.
pub(super) fn shell(
    csrf: &str,
    can: Can,
    w: &Workload,
    tab: Tab,
    notes: &str,
    content: &str,
) -> String {
    let id = esc(&w.id);
    let mut out =
        crumbs(&[(Some("/projects".to_owned()), "Projeler".to_owned()), (None, w.id.clone())]);
    let (class, word) = pages::state_look(w);
    let routed = w.spec.compose.as_ref().map(|compose| compose.hosts()).unwrap_or_default();
    let hosts: String = w
        .hosts
        .iter()
        .chain(&routed)
        .map(|h| customers::domain_link(&format!("https://{h}")))
        .collect();
    let buttons = if can.deploy && !ops::is_automation(&w.id) {
        publish::actions(csrf, w)
    } else {
        String::new()
    };
    let _ = write!(
        out,
        "<div data-follow=\"head\"><header class=\"head\"><div><h1>{id}</h1><p class=\"under\">{}{hosts}</p></div>{buttons}</header>{notes}</div>",
        dot(class, &word)
    );
    if ops::is_automation(&w.id) && !contract::model::is_preview(&w.id) {
        out.push_str(
            "<p class=\"note\">Bu, deneme derlemelerinin kaydı. Buradan değiştirilemez.</p>",
        );
    } else if !can.deploy && !can.write {
        out.push_str("<p class=\"note\">Bu oturum yalnız okuyabilir.</p>");
    }
    let at = |key: &str| format!("/workloads/{}?tab={key}", w.id);
    let mut top = vec![
        (at("general"), "Ayarlar", tab.is_setting()),
        (at("deployments"), "Yayınlar", tab == Tab::Deployments),
        (format!("/workloads/{}/logs", w.id), "Çalışma kaydı", tab == Tab::Logs),
        (format!("/workloads/{}/events", w.id), "Geçmiş", tab == Tab::History),
    ];
    if w.spec.compose_text().is_some() {
        top.insert(1, (at("service"), "Servis", tab == Tab::Service));
    }
    if w.spec.compose.is_some() {
        top.insert(1, (at("parts"), "Parçalar", tab == Tab::Parts));
    }
    if matches!(w.source, Some(Source::Git { .. })) {
        top.push((at("git"), "Git", tab == Tab::Git));
    }
    top.push((at("tasks"), "Görevler ve komutlar", tab == Tab::Tasks));
    if w.spec.compose.is_some() || !w.spec.volumes.is_empty() {
        top.push((at("volumes"), "Diskler", tab == Tab::Volumes));
    }
    if w.spec.database.is_some() || contract::backups::backs_up_volumes(&w.spec) {
        top.push((at("backups"), "Yedekler", tab == Tab::Backups));
    }
    if w.spec.database.is_none() {
        top.push((at("traffic"), "Trafik", tab == Tab::Traffic));
    }
    out.push_str(&links("tabbar", "Bölümler", &top));
    if !tab.is_setting() {
        out.push_str(content);
        return out;
    }
    let mut side = vec![
        (at("general"), "Genel", tab == Tab::General),
        (at("environment"), "Ortam değişkenleri", tab == Tab::Environment),
    ];
    if can.write && !ops::is_automation(&w.id) {
        side.push((at("danger"), "Uygulamayı sil", tab == Tab::Danger));
    }
    let _ = write!(
        out,
        "<div class=\"split\">{}<div>{content}</div></div>",
        links("sidemenu", "Ayarlar", &side)
    );
    out
}

fn general(can: Can, w: &Workload) -> String {
    let spec = &w.spec;
    let mono = |text: &str| format!("<span class=\"mono\">{}</span>", esc(text));
    let source = match &w.source {
        None if spec.compose_text().is_some() => "Compose metni".to_owned(),
        None => "Yok".to_owned(),
        Some(Source::Git { url, git_ref, .. }) => format!(
            "{} {}",
            mono(&pages::without_userinfo(url)),
            git_ref.as_deref().map_or_else(String::new, |r| format!("({})", esc(r)))
        ),
        Some(Source::Image { image }) => mono(&pages::without_userinfo(image)),
    };
    let mut rows = vec![("Kaynak", source)];
    if let Some(strategy) = &spec.strategy {
        rows.push(("Derleme yöntemi", esc(strategy)));
    }
    if let Some(dir) = &spec.publish_directory {
        let spa = if spec.spa { " (tek sayfa uygulaması)" } else { "" };
        rows.push(("Statik site klasörü", format!("{}{spa}", mono(dir))));
    }
    for (label, command) in [
        ("Kurulum komutu", &spec.install_command),
        ("Derleme komutu", &spec.build_command),
        ("Başlatma komutu", &spec.start_command),
    ] {
        if let Some(command) = command {
            rows.push((label, mono(command)));
        }
    }
    if let Some(port) = w.port {
        rows.push(("Port", port.to_string()));
    }
    let health = &spec.health;
    rows.push((
        "Sağlık kontrolü",
        format!("{} (en çok {} saniye)", mono(&health.path), health.timeout_seconds),
    ));
    if let Some(step) = &spec.pre_deploy {
        rows.push((
            "Yayın öncesi komut",
            format!("{} (en çok {} saniye)", mono(&step.command), step.timeout_seconds),
        ));
    }
    if let Some(mode) = spec.www_redirect {
        let to = match mode {
            WwwRedirect::Www => "www'li adrese",
            WwwRedirect::NonWww => "www'siz adrese",
        };
        rows.push(("Yönlendirme", to.to_owned()));
    }
    if let Some(target) = &spec.dockerfile_target {
        rows.push(("Dockerfile hedef aşaması", mono(target)));
    }
    if !spec.tags.is_empty() {
        rows.push(("Etiketler", esc(&spec.tags.join(", "))));
    }
    if let Some(step) = &spec.post_deploy {
        rows.push((
            "Yayın sonrası komut",
            format!("{} (en çok {} saniye)", mono(&step.command), step.timeout_seconds),
        ));
    }
    let edit = if can.write && spec.compose_text().is_none() && !ops::is_automation(&w.id) {
        format!(
            "<div class=\"acts\"><a class=\"btn\" href=\"/workloads/{}/edit\">Ayarları düzenle</a></div>",
            esc(&w.id)
        )
    } else {
        String::new()
    };
    let report = format!(
        "<div class=\"acts\"><a class=\"btn\" href=\"/workloads/{}/report.txt\">Rapor indir</a></div>\
         <p class=\"hint\">Durum, son hata ve son kayıt satırları tek dosyada; destek kişisine \
         veya yapay zekâya yapıştır. Gizli değerler maskelenir, göndermeden önce bir göz at.</p>",
        esc(&w.id)
    );
    let mut out = card("Özet", "", &format!("{edit}{}{report}", facts(&rows)));
    let none = || "Sınır yok".to_owned();
    let mut limits = vec![
        ("Bellek", spec.limits.memory_mb.map_or_else(none, |mb| format!("{mb} MB"))),
        ("İşlemci", spec.limits.cpus.map_or_else(none, |cpus| format!("{cpus} çekirdek"))),
        ("Kopya sayısı", w.replicas.to_string()),
    ];
    if let Some(slice) = &spec.cgroup_parent {
        limits.push(("Ortak kaynak havuzu", mono(slice)));
    }
    if let Some(node) = &w.node_id {
        limits.push(("Sunucu", esc(node)));
    }
    out.push_str(&card("Kaynak sınırları", "", &facts(&limits)));
    let more = facts(&[
        ("Çalışan paket (imaj)", mono(&w.image)),
        ("Ayar sürümü", format!("{} (sunucuya uygulanan {})", w.generation, w.observed_generation)),
        ("Eski kopya kapanmadan beklenen süre", format!("{} saniye", spec.drain_seconds)),
        ("Dosyalar salt okunur", (if spec.read_only { "Evet" } else { "Hayır" }).to_owned()),
        (
            "Ziyaretçi IP adresi nereden okunur",
            esc(&format!("{:?}", spec.client_ip_mode).to_lowercase()),
        ),
        (
            "Çalıştıran sistem kullanıcısı",
            spec.user.as_deref().map_or_else(|| "Varsayılan".to_owned(), esc),
        ),
    ]);
    let _ = write!(
        out,
        "<details class=\"more\"><summary>Diğer ayrıntılar</summary>{}</details>",
        card("Diğer ayrıntılar", "", &more)
    );
    out
}

/// The workload's containers as the last host snapshot saw them.
pub fn containers(w: &Workload, snapshot: &Snapshot, age: Option<f64>) -> String {
    let found = host::of_workload(&snapshot.containers, &w.id);
    let mut out = format!("<p class=\"hint\">{}</p>", host::age_line(age));
    if found.is_empty() {
        out.push_str(&empty("Anlık görüntüde bu uygulamanın konteyneri yok."));
    }
    for c in found {
        let _ = write!(
            out,
            "<h3><a class=\"mono\" href=\"/host/c/{}\">{}</a></h3>{}",
            esc(&c.id),
            esc(&c.name),
            host::container_facts(c)
        );
    }
    card("Konteynerler", "", &out)
}

pub(super) fn scope_word(scope: EnvScope) -> &'static str {
    match scope.as_str() {
        "build" => "derleme",
        "runtime" => "çalışma",
        _ => "derleme ve çalışma",
    }
}

/// The fields of a variable; the value is never filled in.
fn env_form(csrf: &str, id: &str, known: Option<(&str, EnvScope)>) -> String {
    let name = match known {
        Some((key, _)) => format!("<input type=\"hidden\" name=\"key\" value=\"{}\">", esc(key)),
        None => "<label>Ad<input name=\"key\" required maxlength=\"100\" autocomplete=\"off\" \
                 placeholder=\"API_KEY\"></label>"
            .to_owned(),
    };
    let now = known.map_or("runtime", |(_, scope)| scope.as_str());
    let options: String =
        [("runtime", "Çalışırken"), ("build", "Derlerken"), ("both", "İkisinde de")]
            .iter()
            .map(|(value, label)| {
                let on = if *value == now { " selected" } else { "" };
                format!("<option value=\"{value}\"{on}>{label}</option>")
            })
            .collect();
    let inner = format!(
        "{name}<label>Yeni değer (en çok 3,5 KB)<textarea class=\"secret\" name=\"value\" rows=\"3\" \
         required autocomplete=\"off\" spellcheck=\"false\"></textarea></label>\
         <label>Ne zaman kullanılsın<select name=\"scope\">{options}</select></label>\
         <label class=\"tick\"><input type=\"checkbox\" name=\"lock\"> Kilitle: değer bir daha \
         gösterilmez (geri alınamaz)</label>\
         <button class=\"primary\">Kaydet</button>"
    );
    form(csrf, &format!("/workloads/{}/env/set", esc(id)), &inner)
}

fn bulk_form(csrf: &str, id: &str) -> String {
    let inner = "<label>.env metni (en çok 64 KB)<textarea class=\"secret\" name=\"value\" rows=\"10\" \
         required autocomplete=\"off\" spellcheck=\"false\"></textarea></label>\
         <button class=\"primary\">Kaydet</button>";
    let inner = format!("{inner}{}", super::envedit::preview_controls(id));
    format!(
        "<p>Her satır AD=değer. Yazılan adlar eklenir veya değişir, diğerleri kalır. Tırnaksız \
         değerde boşluktan sonra gelen # yorum sayılır.</p>{}",
        form(csrf, &format!("/workloads/{}/env/bulk", esc(id)), &inner)
    )
}

/// What the environment tab needs to know beyond the names.
#[derive(Clone, Copy, Default)]
pub struct EnvExtra<'a> {
    pub locked: &'a [String],
    /// The session may open the values (admin, and the variables are the operator's to change).
    pub reveal: bool,
}

fn environment(
    csrf: &str,
    can: Can,
    w: &Workload,
    env: &[(String, EnvScope)],
    extra: EnvExtra,
) -> String {
    let editable = can.write && !ops::is_automation(&w.id);
    let mut out = String::new();
    if editable {
        let add = dialog(
            "env-new",
            "primary",
            &format!("{} Değişken ekle", icon("plus")),
            "Değişken ekle",
            &format!(
                "<p>Aynı adda bir değişken varsa değeri değişir.</p>{}",
                env_form(csrf, &w.id, None)
            ),
        );
        let paste =
            dialog("env-bulk", "", "Toplu yapıştır", "Toplu yapıştır", &bulk_form(csrf, &w.id));
        let show = if extra.reveal {
            form(
                csrf,
                &format!("/workloads/{}/env/reveal", esc(&w.id)),
                "<button>Değerleri göster ve düzenle</button>",
            )
        } else {
            String::new()
        };
        let _ = write!(out, "<div class=\"acts\">{add}{paste}{show}</div>");
    }
    if env.is_empty() {
        out.push_str(&empty("Bu uygulamada ortam değişkeni yok."));
    } else {
        out.push_str(
            "<input type=\"search\" data-filter=\"#env-rows\" placeholder=\"Ad ara\" \
             aria-label=\"Değişken adı ara\" hidden><ul class=\"rows\" id=\"env-rows\">",
        );
        for (index, (key, scope)) in env.iter().enumerate() {
            let locked = extra.locked.contains(key);
            let mut buttons = String::new();
            if editable {
                buttons.push_str(&dialog(
                    &format!("env-{index}"),
                    "quiet",
                    "Değiştir",
                    &format!("{key} değerini değiştir"),
                    &format!(
                        "<p>Şu anki değer burada gösterilmez.</p>{}",
                        env_form(csrf, &w.id, Some((key, *scope)))
                    ),
                ));
                let remove = format!(
                    "<input type=\"hidden\" name=\"key\" value=\"{}\">{}<button class=\"danger\">Sil</button>",
                    esc(key),
                    confirm_input(&w.id)
                );
                buttons.push_str(&dialog(
                    &format!("env-del-{index}"),
                    "quiet",
                    "Sil",
                    &format!("{key} silinsin mi?"),
                    &form(csrf, &format!("/workloads/{}/env/remove", esc(&w.id)), &remove),
                ));
                if !locked && w.spec.database.is_none() {
                    buttons.push_str(&dialog(
                        &format!("env-lock-{index}"),
                        "quiet",
                        "Kilitle",
                        &format!("{key} kilitlensin mi?"),
                        &super::envedit::lock_form(csrf, &w.id, key),
                    ));
                }
            }
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}</span>{}<span class=\"tag\">{}</span>{buttons}</li>",
                esc(key),
                if locked { "<span class=\"tag\">kilitli</span>" } else { "" },
                scope_word(*scope)
            );
        }
        out.push_str("</ul>");
    }
    card(
        "Ortam değişkenleri",
        "Değerler gizlidir. Yönetici açıp bakabilir (işlem geçmişine yazılır); kilitli olanlar hiç gösterilmez. Değişiklik bir sonraki yayında veya yeniden başlatmada geçerli olur.",
        &out,
    )
}

/// Class and Turkish word of a release status.
pub(super) fn release_look(status: &str) -> (&'static str, String) {
    match status {
        "live" => ("ok", "Yayında".into()),
        "succeeded" => ("ok", "Tamamlandı".into()),
        "shadowed" => ("ok", "Deneme tamam".into()),
        "superseded" => ("mute", "Eski sürüm".into()),
        "cancelled" => ("mute", "İptal edildi".into()),
        "queued" | "pending" => ("warn", "Sırada".into()),
        "building" => ("warn", "Derleniyor".into()),
        "deploying" => ("warn", "Yayınlanıyor".into()),
        "running" => ("warn", "Çalışıyor".into()),
        "failed" => ("bad", "Başarısız".into()),
        other => ("warn", other.to_owned()),
    }
}

/// Whether a rollback may pick this release: it ran before and its image is still on the node.
pub(super) fn can_go_back(release: &Release, current: Option<i64>) -> bool {
    release.kind == "normal"
        && matches!(release.status.as_str(), "live" | "superseded")
        && release.image.as_deref().is_some_and(|image| !image.is_empty())
        && release.image_purged_at.is_none()
        && Some(release.id) != current
}

/// For a release that is still queued or building; a shadow build cannot be cancelled.
pub(super) fn cancel_button(csrf: &str, can: Can, r: &Release) -> String {
    if !can.deploy
        || ops::is_automation(&r.workload_id)
        || r.kind != "normal"
        || !matches!(r.status.as_str(), "queued" | "building")
    {
        return String::new();
    }
    let inner = format!(
        "<input type=\"hidden\" name=\"release\" value=\"{}\"><button>İptal et</button>",
        r.id
    );
    form(csrf, &format!("/workloads/{}/actions/cancel", esc(&r.workload_id)), &inner)
}

/// The commit a release runs: its own, or that of the build its image came from (a restart or a
/// rollback). `commits` maps image to commit.
pub(super) fn commit_of<'a>(
    r: &'a Release,
    commits: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let sha = |text: &&str| {
        (40..=64).contains(&text.len())
            && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    r.source_ref
        .as_deref()
        .filter(sha)
        .or_else(|| r.image.as_ref().and_then(|image| commits.get(image)).map(String::as_str))
}

/// Seven characters, the whole commit on hover.
pub(super) fn short_commit(commit: &str) -> String {
    let short = commit.get(..7).unwrap_or(commit);
    format!("<span class=\"mono\" title=\"{}\">{}</span>", esc(commit), esc(short))
}

/// What a history row is about: the commit, after what started it when that says more.
fn origin(r: &Release, commits: &HashMap<String, String>) -> String {
    let text = r.source_ref.as_deref().or(r.image.as_deref()).unwrap_or("");
    match commit_of(r, commits) {
        Some(commit) if commit == text => short_commit(commit),
        Some(commit) => format!("{} \u{b7} {}", esc(text), short_commit(commit)),
        None => esc(text),
    }
}

/// "Bu sürüme dön", with the typed confirmation.
pub(super) fn rollback_dialog(csrf: &str, w: &Workload, r: &Release) -> String {
    let inner = format!(
        "<input type=\"hidden\" name=\"release\" value=\"{}\">{}\
         <button class=\"danger\">Bu sürüme dön</button>",
        r.id,
        confirm_input(&w.id)
    );
    dialog(
        &format!("back-{}", r.id),
        "quiet",
        "Bu sürüme dön",
        &format!("{} numaralı sürüme dönülsün mü?", r.id),
        &format!(
            "<p>Çalışan sürümün yerine bu sürüm geçer. Veritabanı eski haline dönmez.</p>{}",
            form(csrf, &format!("/workloads/{}/actions/rollback", esc(&w.id)), &inner)
        ),
    )
}

fn deployments(
    csrf: &str,
    can: Can,
    w: &Workload,
    releases: &[Release],
    commits: &HashMap<String, String>,
    now: i64,
) -> String {
    if releases.is_empty() {
        return empty("Henüz yayın yok.");
    }
    let id = esc(&w.id);
    let mut out = String::from("<ul class=\"deploys\">");
    for r in releases {
        let (class, word) = release_look(&r.status);
        let took = r
            .finished_at
            .as_deref()
            .and_then(super::verify::parse_utc)
            .map_or_else(String::new, |end| {
                format!(" \u{b7} {} sürdü", esc(&inventory::age(&r.created_at, end)))
            });
        let error = r
            .error
            .as_deref()
            .map_or_else(String::new, |e| format!("<p class=\"bad\">{}</p>", esc(e)));
        let back = if can.deploy && !ops::is_automation(&w.id) && can_go_back(r, w.current_release)
        {
            rollback_dialog(csrf, w, r)
        } else {
            String::new()
        };
        let cancel = cancel_button(csrf, can, r);
        let live = if w.current_release == Some(r.id) {
            "<span class=\"tag\">Şu an yayında</span>"
        } else {
            ""
        };
        let size = r
            .image_bytes
            .map_or_else(String::new, |bytes| format!(" \u{b7} imaj {} MB", bytes / (1 << 20)));
        let date = appinfo::when(&r.created_at);
        let _ = write!(
            out,
            "<li class=\"{class}\"><div>{}<span class=\"grow mono\">{}</span>{live}{cancel}{back}\
             <a class=\"line\" href=\"/workloads/{id}/releases/{n}\">Ayrıntı ve kayıt</a></div>\
             <small>#{n} \u{b7} {date} \u{b7} {} önce{took}{size}</small>{error}</li>",
            dot(class, &word),
            origin(r, commits),
            esc(&inventory::age(&r.created_at, now)),
            n = r.id,
        );
    }
    out.push_str("</ul>");
    // Only the list is swapped while a release runs: the other tabs hold forms.
    format!("<div data-follow=\"list\">{out}</div>")
}

fn danger(csrf: &str, can: Can, w: &Workload) -> String {
    if !can.write || ops::is_automation(&w.id) {
        return empty("Bu oturum uygulamayı silemez.");
    }
    let delete = format!("{}<button class=\"danger\">Sil</button>", confirm_input(&w.id));
    let action = format!("/workloads/{}/actions/delete", esc(&w.id));
    let after = if contract::trash::keeps(&w.id) {
        "Uygulama durur. 7 gün içinde Çöp kutusu sayfasından geri alabilirsin; ayarlar, \
         değişkenler, görevler ve yedek planı da geri gelir. Yayın geçmişi ve ziyaret sayıları \
         gelmez. Diskteki veriler silinmez."
    } else {
        "Uygulama durur, ayarları ve değişkenleri silinir. Bu işlem geri alınamaz. Diskteki \
         veriler silinmez."
    };
    card(
        "Uygulamayı sil",
        after,
        &dialog(
            "delete",
            "danger",
            "Uygulamayı sil",
            &format!("{} silinsin mi?", w.id),
            &format!("<p>{after}</p>{}", form(csrf, &action, &delete)),
        ),
    )
}

/// The page of one workload. `section` is the tasks, the backups or the service tab,
/// drawn by `tasks_view`, `backups_view` and `services`.
#[allow(clippy::too_many_arguments)]
pub fn workload_page(
    csrf: &str,
    can: Can,
    w: &Workload,
    env: &[(String, EnvScope)],
    releases: &[Release],
    commits: &HashMap<String, String>,
    section: &str,
    tab: Tab,
    notes: &publish::Notes,
    now: i64,
    extra: EnvExtra,
) -> String {
    let content = match tab {
        Tab::Environment => {
            let pending = if notes.changed.is_empty() {
                ""
            } else {
                "<p class=\"hint\"><a href=\"#unpublished\">Yayınlanmamış değişiklik var: \
                 yukarıdan yayınla.</a></p>"
            };
            format!("{pending}{}{section}", environment(csrf, can, w, env, extra))
        }
        Tab::Danger => danger(csrf, can, w),
        Tab::Deployments => deployments(csrf, can, w, releases, commits, now),
        Tab::Tasks
        | Tab::Backups
        | Tab::Service
        | Tab::Git
        | Tab::Traffic
        | Tab::Parts
        | Tab::Volumes => section.to_owned(),
        Tab::General | Tab::Logs | Tab::History => general(can, w) + section,
    };
    let explained = matches!(tab, Tab::General | Tab::Deployments);
    let banner = publish::banner(csrf, can, w, releases, notes, explained, now);
    shell(csrf, can, w, tab, &banner, &content)
}

/// The log tab drawn by `runlog` (the collected log), for when the API cannot reach Docker.
pub fn run_log_page(csrf: &str, can: Can, w: &Workload, run_log: &str) -> String {
    let builds = format!(
        "<p><a href=\"/workloads/{}?tab=deployments\">Derleme kayıtları &rarr;</a></p>{run_log}",
        esc(&w.id)
    );
    shell(csrf, can, w, Tab::Logs, "", &builds)
}

/// Links to the log of each part of a Compose workload. No choice yet: the first one is shown,
/// or everything where the log is collected.
pub fn log_parts(w: &Workload, services: &[String], chosen: Option<&str>) -> String {
    if services.is_empty() {
        return String::new();
    }
    let base = format!("/workloads/{}/logs", w.id);
    let entries: Vec<(String, &str, bool)> = services
        .iter()
        .map(|name| (format!("{base}?service={name}"), name.as_str(), chosen == Some(name)))
        .collect();
    links("pager", "Parçalar", &entries)
}

/// The log page: the server-rendered tail, and the live stream when the script is allowed to run.
pub fn logs_page(
    csrf: &str,
    can: Can,
    w: &Workload,
    tail: &str,
    note: Option<&str>,
    parts: &str,
    stream: &str,
) -> String {
    let note = note.map(|text| format!("<p class=\"bad\">{}</p>", esc(text))).unwrap_or_default();
    let content = format!(
        "{parts}{note}<p class=\"hint\" id=\"logstate\">Son satırlar. Yenisi için sayfayı yenile.</p>\
         {}",
        log_box(&format!("data-stream=\"/workloads/{}/logs/stream{stream}\"", esc(&w.id)), tail)
    );
    shell(csrf, can, w, Tab::Logs, "", &content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;

    fn workload(id: &str) -> Workload {
        Workload {
            id: id.into(),
            uid: String::new(),
            image: "engine/x:1".into(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec![],
            spec: Spec::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: Some(3),
            last_deploy_failed: false,
        }
    }

    fn draw(can: Can, id: &str, env: &[(String, EnvScope)], tab: Tab) -> String {
        let w = workload(id);
        let notes = publish::Notes::default();
        workload_page(
            "tok",
            can,
            &w,
            env,
            &[],
            &HashMap::new(),
            "",
            tab,
            &notes,
            0,
            EnvExtra::default(),
        )
    }

    const ALL: Can = Can { deploy: true, write: true };
    const TABS: [Tab; 5] =
        [Tab::General, Tab::Environment, Tab::Danger, Tab::Deployments, Tab::Tasks];

    #[test]
    fn a_read_session_sees_no_buttons_and_shadow_workloads_none_for_anyone() {
        let env = [("KEY".to_owned(), EnvScope::Runtime)];
        for tab in TABS {
            let read = draw(Can { deploy: false, write: false }, "app", &env, tab);
            assert!(!read.contains("<form") && read.contains("yalnız okuyabilir"));
            assert!(!draw(ALL, "shadow-1", &env, tab).contains("<form"));
        }
        let general = draw(ALL, "app", &env, Tab::General);
        assert!(general.contains("/actions/deploy") && general.contains("/actions/stop"));
        assert!(general.contains("/edit") && !general.contains("/actions/start"));
        assert!(draw(ALL, "app", &env, Tab::Danger).contains("/actions/delete"));
        let deploy_only = Can { deploy: true, write: false };
        assert!(draw(deploy_only, "app", &env, Tab::General).contains("/actions/restart"));
        assert!(!draw(deploy_only, "app", &env, Tab::Danger).contains("/actions/delete"));
        assert!(!draw(deploy_only, "app", &env, Tab::Environment).contains("/env/"));
    }

    #[test]
    fn the_overview_names_the_resource_pool() {
        let mut app = workload("app");
        let slice = "deployvera-dv0123456789abcdef0123456789abcdef.slice";
        let page = |app: &Workload| {
            let notes = publish::Notes::default();
            workload_page(
                "tok",
                ALL,
                app,
                &[],
                &[],
                &HashMap::new(),
                "",
                Tab::General,
                &notes,
                0,
                EnvExtra::default(),
            )
        };
        assert!(!page(&app).contains("Ortak kaynak havuzu"));
        app.spec.cgroup_parent = Some(slice.into());
        assert!(page(&app).contains("Ortak kaynak havuzu") && page(&app).contains(slice));
    }

    #[test]
    fn env_values_are_inputs_only_and_names_are_escaped() {
        let env = [("A\"><b>".to_owned(), EnvScope::Runtime)];
        let html = draw(ALL, "app", &env, Tab::Environment);
        assert!(html.contains("class=\"secret\" name=\"value\"") && !html.contains("\"><b>\""));
        assert!(html.contains("A&quot;&gt;&lt;b&gt;"));
        assert!(html.contains("/env/remove") && html.contains("/env/set"));
    }

    #[test]
    fn a_finished_action_opens_the_tab_it_belongs_to() {
        assert!(Tab::parse(None, Some("env_set")) == Tab::Environment);
        assert!(Tab::parse(None, Some("task_run")) == Tab::Tasks);
        assert!(Tab::parse(None, Some("part_stop")) == Tab::Parts);
        assert!(Tab::parse(None, Some("stop")) == Tab::General);
        assert!(Tab::parse(Some("danger"), Some("deploy")) == Tab::Danger);
    }

    #[test]
    fn a_release_shows_the_commit_of_its_own_build_or_of_its_image() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let commits = HashMap::from([("engine/x:1".to_owned(), sha.to_owned())]);
        let release = |source: &str, image: &str| Release {
            source_ref: Some(source.into()),
            image: Some(image.into()),
            ..Release::default()
        };
        assert_eq!(commit_of(&release(sha, "other"), &commits), Some(sha));
        let restart = origin(&release("restart", "engine/x:1"), &commits);
        assert!(restart.starts_with("restart") && restart.contains(">0123456<"), "{restart}");
        assert!(restart.contains(sha), "the whole commit is in the title");
        assert_eq!(commit_of(&release("main", "engine/x:2"), &commits), None);
        assert_eq!(origin(&release("<b>", "i"), &commits), "&lt;b&gt;");
    }

    #[test]
    fn only_runnable_releases_can_be_rolled_back_to() {
        let release = |id, status: &str, kind: &str, image: &str| Release {
            id,
            workload_id: "app".into(),
            status: status.into(),
            source_ref: None,
            image: Some(image.into()),
            error: None,
            created_at: String::new(),
            finished_at: None,
            kind: kind.into(),
            external: None,
            build_stats: None,
            log: None,
            ..Release::default()
        };
        let list = [
            release(3, "live", "normal", "engine/x:3"),
            release(2, "superseded", "normal", "engine/x:2"),
            release(1, "failed", "normal", "engine/x:1"),
            release(4, "superseded", "shadow", "engine/x:4"),
            Release {
                image_purged_at: Some("2026-12-22T10:00:00Z".into()),
                ..release(5, "superseded", "normal", "engine/x:5")
            },
        ];
        let offered: Vec<i64> =
            list.iter().filter(|r| can_go_back(r, Some(3))).map(|r| r.id).collect();
        assert_eq!(offered, [2], "not the live one, a failed one, a trial or a pruned image");
    }
}
