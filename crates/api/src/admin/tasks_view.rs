// SPDX-License-Identifier: FSL-1.1-ALv2
//! The saved commands and scheduled tasks on a workload page: the lists with its buttons, the form, the last runs.

use super::ops;
use super::ops_view::{Can, confirm_input, form, release_look};
use super::pages::esc;
use super::publish::follow_while;
use super::ui::{card, dialog, dot, empty, icon};
use contract::tasks::{Run, Task};
use std::fmt::Write;

fn buttons(csrf: &str, can: Can, id: &str, index: usize, task: &Task) -> String {
    let base = format!("/workloads/{}/tasks/{}", esc(id), esc(&task.name));
    let mut out = String::new();
    if can.deploy {
        out.push_str(&form(csrf, &format!("{base}/run"), "<button>Şimdi çalıştır</button>"));
    }
    if can.write {
        if !task.input.cron.is_empty() {
            let (verb, label) =
                if task.input.enabled { ("disable", "Kapat") } else { ("enable", "Aç") };
            let button = format!("<button class=\"quiet\">{label}</button>");
            out.push_str(&form(csrf, &format!("{base}/{verb}"), &button));
        }
        let remove = format!("{}<button class=\"danger\">Sil</button>", confirm_input(id));
        out.push_str(&dialog(
            &format!("task-del-{index}"),
            "quiet",
            "Sil",
            &format!("{} silinsin mi?", task.name),
            &form(csrf, &format!("{base}/remove"), &remove),
        ));
    }
    out
}

/// The form of a scheduled task, or of a saved command, which has no time.
fn new_form(csrf: &str, id: &str, timed: bool, services: Option<&[String]>) -> String {
    let mut inner = String::from(
        "<label>Ad<input name=\"name\" required maxlength=\"40\" autocomplete=\"off\" \
         placeholder=\"onbellek-temizle\"></label>",
    );
    if timed {
        inner.push_str(
            "<label>Zaman (cron, UTC)<input name=\"cron\" placeholder=\"*/15 * * * *\" required \
             maxlength=\"100\" autocomplete=\"off\"></label>",
        );
    }
    match services {
        None => {}
        Some([]) => inner.push_str(
            "<label>Hangi parçada çalışsın<input name=\"service\" required maxlength=\"63\" \
             autocomplete=\"off\" placeholder=\"web\"></label>",
        ),
        Some(names) => {
            let options: String = names
                .iter()
                .map(|name| format!("<option value=\"{0}\">{0}</option>", esc(name)))
                .collect();
            let _ = write!(
                inner,
                "<label>Hangi parçada çalışsın<select name=\"service\">{options}</select></label>"
            );
        }
    }
    inner.push_str(
        "<label>Komut<input name=\"command\" required maxlength=\"2048\" autocomplete=\"off\" \
         spellcheck=\"false\"></label><label>En uzun süre, saniye<input name=\"timeout\" \
         placeholder=\"300\" inputmode=\"numeric\" autocomplete=\"off\"></label>\
         <button class=\"primary\">Kaydet</button>",
    );
    form(csrf, &format!("/workloads/{}/tasks", esc(id)), &inner)
}

/// One of the two lists: the saved commands, or the scheduled tasks.
fn list(
    csrf: &str,
    can: Can,
    id: &str,
    tasks: &[Task],
    timed: bool,
    services: Option<&[String]>,
) -> String {
    let (key, face, none) = if timed {
        ("task-new", "Görev ekle", "Zamanlanmış görev yok.")
    } else {
        ("command-new", "Komut ekle", "Kayıtlı komut yok.")
    };
    let mut out = String::new();
    if can.write {
        let add = dialog(
            key,
            if timed { "quiet" } else { "primary" },
            &format!("{} {face}", icon("plus")),
            face,
            &format!(
                "<p>Komut, çalışan konteynerin içinde /bin/sh ile çalışır. Aynı adda bir kayıt varsa \
                 yerine geçer. Komutu herkes görebilir: parola yazma, $AD ile değişkenden al.</p>{}",
                new_form(csrf, id, timed, services)
            ),
        );
        let _ = write!(out, "<div class=\"acts\">{add}</div>");
    }
    // The index makes the dialogs' ids, so it counts over both lists.
    let mut mine =
        tasks.iter().enumerate().filter(|(_, task)| task.input.cron.is_empty() != timed).peekable();
    if mine.peek().is_none() {
        return out + &empty(none);
    }
    out.push_str("<ul class=\"rows\">");
    for (index, task) in mine {
        let state = match (timed, task.input.enabled) {
            (false, _) => String::new(),
            (true, true) => dot("ok", "Açık"),
            (true, false) => dot("mute", "Kapalı"),
        };
        let mut facts = Vec::new();
        if timed {
            facts.push(format!("{} UTC", esc(&task.input.cron)));
        }
        if let Some(service) = &task.input.service {
            facts.push(format!("{} parçasında", esc(service)));
        }
        facts.push(format!("en çok {} saniye", task.input.timeout_seconds));
        let _ = write!(
            out,
            "<li>{state}<span class=\"grow\"><b>{}</b> <code>{}</code><br><small>{}</small></span>{}</li>",
            esc(&task.name),
            esc(&task.input.command),
            facts.join(" \u{b7} "),
            buttons(csrf, can, id, index, task),
        );
    }
    out + "</ul>"
}

/// `services` is there for a Compose workload: empty before its first good deploy.
pub fn section(
    csrf: &str,
    can: Can,
    id: &str,
    tasks: &[Task],
    runs: &[Run],
    services: Option<&[String]>,
) -> String {
    let editable = !ops::is_automation(id);
    let can = Can { deploy: can.deploy && editable, write: can.write && editable };
    let mut out = card(
        "Komutlar",
        "Sık yaptığın işi bir kez kaydet, tek tıkla çalıştır: önbellek temizleme, veritabanı güncelleme gibi.",
        &list(csrf, can, id, tasks, false, services),
    );
    out.push_str(&card(
        "Zamanlanmış görevler",
        "Seçtiğin saatte kendiliğinden çalışır.",
        &list(csrf, can, id, tasks, true, services),
    ));
    if runs.is_empty() {
        // Kept empty, so that the first run has a place to appear in.
        out.push_str("<div data-follow=\"runs\"></div>");
        return out;
    }
    let mut last = String::from("<ul class=\"rows\">");
    for run in runs {
        let (class, word) = release_look(&run.status);
        let error = run.error.as_deref().map(|e| format!("<p class=\"bad\">{}</p>", esc(e)));
        let output = (!run.output.is_empty()).then(|| {
            format!("<details><summary>Çıktı</summary><pre>{}</pre></details>", esc(&run.output))
        });
        let trigger = match run.trigger.as_str() {
            "schedule" => "zamanlayıcı",
            "manual" => "elle",
            other => other,
        };
        let code = run.exit_code.map_or_else(String::new, |c| format!(" \u{b7} çıkış kodu {c}"));
        let _ = write!(
            last,
            "<li>{}<span class=\"grow\">{} <small>{} UTC \u{b7} {}{code}</small>{}{}</span></li>",
            dot(class, &word),
            esc(&run.task),
            super::appinfo::when(&run.requested_at),
            esc(trigger),
            error.unwrap_or_default(),
            output.unwrap_or_default(),
        );
    }
    last.push_str("</ul>");
    let runs_card = card("Son çalışmalar", "", &last);
    let busy = runs.iter().any(|r| matches!(r.status.as_str(), "queued" | "running"));
    let _ = write!(out, "<div data-follow=\"runs\">{runs_card}</div>{}", follow_while(busy));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::tasks::TaskInput;

    #[test]
    fn buttons_follow_the_scope_and_everything_is_escaped() {
        let task = Task {
            name: "nightly".into(),
            input: TaskInput {
                cron: "0 3 * * *".into(),
                command: "echo <b>".into(),
                timeout_seconds: 60,
                enabled: true,
                service: None,
            },
        };
        let run = Run { output: "<script>".into(), status: "failed".into(), ..Run::default() };
        let all = Can { deploy: true, write: true };
        let html = section("tok", all, "app", std::slice::from_ref(&task), &[run], None);
        for needle in ["/tasks/nightly/run", "/tasks/nightly/disable", "/tasks/nightly/remove"] {
            assert!(html.contains(needle), "{needle}");
        }
        assert!(html.contains("name=\"csrf\""));
        assert!(html.contains("echo &lt;b&gt;") && !html.contains("<script>"));
        let read = Can { deploy: false, write: false };
        assert!(
            !section("tok", read, "app", std::slice::from_ref(&task), &[], None).contains("<form")
        );
        assert!(!section("tok", all, "shadow-1", &[task], &[], None).contains("<form"));
    }
    #[test]
    fn a_command_has_no_switch_and_a_compose_workload_chooses_the_part() {
        let input = serde_json::json!({"command": "clear", "service": "web"});
        let task = Task { name: "cache".into(), input: serde_json::from_value(input).unwrap() };
        let all = Can { deploy: true, write: true };
        let names = ["db".to_owned(), "web".to_owned()];
        let html = section("tok", all, "app", &[task], &[], Some(&names));
        assert!(html.contains("/tasks/cache/run") && !html.contains("/tasks/cache/disable"));
        assert!(html.contains("<option value=\"db\">") && html.contains("web parçasında"));
        let new = section("tok", all, "app", &[], &[], Some(&[]));
        assert!(new.contains("<input name=\"service\""));
        assert!(!section("tok", all, "app", &[], &[], None).contains("name=\"service\""));
    }
}
