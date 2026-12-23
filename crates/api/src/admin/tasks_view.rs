// SPDX-License-Identifier: FSL-1.1-ALv2
//! The scheduled tasks on a workload page: the list with its buttons, the form, the last runs.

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
        let (verb, label) =
            if task.input.enabled { ("disable", "Kapat") } else { ("enable", "Aç") };
        let button = format!("<button class=\"quiet\">{label}</button>");
        out.push_str(&form(csrf, &format!("{base}/{verb}"), &button));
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

const NEW: &str = "<label>Ad<input name=\"name\" required maxlength=\"40\" autocomplete=\"off\"></label>\
     <label>Zaman (cron, UTC)<input name=\"cron\" placeholder=\"*/15 * * * *\" required maxlength=\"100\" autocomplete=\"off\"></label>\
     <label>Komut<input name=\"command\" required maxlength=\"2048\" autocomplete=\"off\" spellcheck=\"false\"></label>\
     <label>En uzun süre, saniye<input name=\"timeout\" placeholder=\"300\" inputmode=\"numeric\" autocomplete=\"off\"></label>\
     <button class=\"primary\">Kaydet</button>";

pub fn section(csrf: &str, can: Can, id: &str, tasks: &[Task], runs: &[Run]) -> String {
    let editable = !ops::is_automation(id);
    let can = Can { deploy: can.deploy && editable, write: can.write && editable };
    let mut list = String::new();
    if can.write {
        let add = dialog(
            "task-new",
            "primary",
            &format!("{} Görev ekle", icon("plus")),
            "Görev ekle",
            &format!(
                "<p>Komut, çalışan konteynerin içinde /bin/sh ile çalışır. Aynı adda bir görev varsa yerine geçer.</p>{}",
                form(csrf, &format!("/workloads/{}/tasks", esc(id)), NEW)
            ),
        );
        let _ = write!(list, "<div class=\"acts\">{add}</div>");
    }
    if tasks.is_empty() {
        list.push_str(&empty("Zamanlanmış görev yok."));
    } else {
        list.push_str("<ul class=\"rows\">");
        for (index, task) in tasks.iter().enumerate() {
            let state =
                if task.input.enabled { dot("ok", "Açık") } else { dot("mute", "Kapalı") };
            let _ = write!(
                list,
                "<li>{state}<span class=\"grow\"><b>{}</b> <code>{}</code><br>\
                 <small>{} UTC \u{b7} en çok {} saniye</small></span>{}</li>",
                esc(&task.name),
                esc(&task.input.command),
                esc(&task.input.cron),
                task.input.timeout_seconds,
                buttons(csrf, can, id, index, task),
            );
        }
        list.push_str("</ul>");
    }
    let mut out = card("Zamanlanmış görevler", "", &list);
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
            },
        };
        let run = Run { output: "<script>".into(), status: "failed".into(), ..Run::default() };
        let all = Can { deploy: true, write: true };
        let html = section("tok", all, "app", std::slice::from_ref(&task), &[run]);
        for needle in ["/tasks/nightly/run", "/tasks/nightly/disable", "/tasks/nightly/remove"] {
            assert!(html.contains(needle), "{needle}");
        }
        assert!(html.contains("name=\"csrf\""));
        assert!(html.contains("echo &lt;b&gt;") && !html.contains("<script>"));
        let read = Can { deploy: false, write: false };
        assert!(!section("tok", read, "app", std::slice::from_ref(&task), &[]).contains("<form"));
        assert!(!section("tok", all, "shadow-1", &[task], &[]).contains("<form"));
    }
}
