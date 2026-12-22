// SPDX-License-Identifier: FSL-1.1-ALv2
//! The scheduled tasks on a workload page: the list with its buttons, the form, the last runs.

use super::ops;
use super::ops_view::{Can, confirm_input, form};
use super::pages::{esc, release_pill};
use contract::tasks::{Run, Task};

fn buttons(csrf: &str, can: Can, id: &str, task: &Task) -> String {
    let base = format!("/workloads/{id}/tasks/{}", esc(&task.name));
    let mut out = String::new();
    if can.deploy {
        out.push_str(&form(csrf, &format!("{base}/run"), "<button>Run now</button>"));
    }
    if can.write {
        let (verb, label) =
            if task.input.enabled { ("disable", "Disable") } else { ("enable", "Enable") };
        let button = format!("<button>{label}</button>");
        out.push_str(&form(csrf, &format!("{base}/{verb}"), &button));
        let remove = format!("{}<button>Remove task</button>", confirm_input(id));
        out.push_str(&form(csrf, &format!("{base}/remove"), &remove));
    }
    out
}

pub fn section(csrf: &str, can: Can, id: &str, tasks: &[Task], runs: &[Run]) -> String {
    let editable = !ops::is_automation(id);
    let can = Can { deploy: can.deploy && editable, write: can.write && editable };
    let id = esc(id);
    let mut out = String::from("<h2>Scheduled tasks</h2><div class=\"ops\">");
    if tasks.is_empty() {
        out.push_str("<p>None.</p>");
    } else {
        out.push_str(
            "<table><tr><th>Name</th><th>Cron (UTC)</th><th>Command</th><th>Timeout</th>\
             <th>Enabled</th><th></th></tr>",
        );
        for task in tasks {
            out.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td><code>{}</code></td><td>{} s</td><td>{}</td><td>{}</td></tr>",
                esc(&task.name),
                esc(&task.input.cron),
                esc(&task.input.command),
                task.input.timeout_seconds,
                if task.input.enabled { "yes" } else { "no" },
                buttons(csrf, can, &id, task),
            ));
        }
        out.push_str("</table>");
    }
    if can.write {
        let inner = "<input name=\"name\" placeholder=\"name\" required maxlength=\"40\" autocomplete=\"off\" aria-label=\"Task name\">\
             <input name=\"cron\" placeholder=\"*/15 * * * *\" required maxlength=\"100\" autocomplete=\"off\" aria-label=\"Cron expression in UTC\">\
             <input name=\"command\" placeholder=\"command\" required maxlength=\"2048\" autocomplete=\"off\" spellcheck=\"false\" aria-label=\"Command\">\
             <input name=\"timeout\" placeholder=\"timeout in seconds (300)\" inputmode=\"numeric\" autocomplete=\"off\" aria-label=\"Timeout in seconds\">\
             <button>Save task</button>";
        out.push_str(&form(csrf, &format!("/workloads/{id}/tasks"), inner));
        out.push_str(
            "<p class=\"mute\">A name that exists replaces that task. The command runs with \
             /bin/sh in the running container.</p>",
        );
    }
    if !runs.is_empty() {
        out.push_str(
            "<h3>Last runs</h3><table><tr><th>Task</th><th>Started by</th><th>Status</th>\
             <th>Requested</th><th>Finished</th><th>Exit</th><th>Output</th></tr>",
        );
        for run in runs {
            let error = run.error.as_deref().map(|e| format!("<p class=\"bad\">{}</p>", esc(e)));
            let output = (!run.output.is_empty()).then(|| {
                format!("<details><summary>show</summary><pre>{}</pre></details>", esc(&run.output))
            });
            out.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}{}</td></tr>",
                esc(&run.task),
                esc(&run.trigger),
                release_pill(&run.status),
                esc(&run.requested_at),
                esc(run.finished_at.as_deref().unwrap_or("-")),
                run.exit_code.map_or_else(|| "-".to_owned(), |code| code.to_string()),
                error.unwrap_or_default(),
                output.unwrap_or_default(),
            ));
        }
        out.push_str("</table>");
    }
    out.push_str("</div>");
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
        assert!(!html.contains("<b>") && !html.contains("<script>"));
        let read = Can { deploy: false, write: false };
        assert!(!section("tok", read, "app", std::slice::from_ref(&task), &[]).contains("<form"));
        assert!(!section("tok", all, "shadow-1", &[task], &[]).contains("<form"));
    }
}
