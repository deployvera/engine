// SPDX-License-Identifier: FSL-1.1-ALv2
//! The buttons of a workload page and the log page. Only what the session may do is drawn (the
//! server checks again in `ops::check`, so a hand-made POST gets the same 403), and an
//! environment value is never an input of anything here: the forms only ever send values out.

use super::ops;
use super::pages::{csrf_field, esc};
use contract::model::{EnvScope, Release, Source, Workload};

/// What the session's token may do.
#[derive(Clone, Copy)]
pub struct Can {
    pub deploy: bool,
    pub write: bool,
}

pub(super) fn confirm_input(id: &str) -> String {
    let id = esc(id);
    format!(
        "<input name=\"confirm\" placeholder=\"type {id} to confirm\" autocomplete=\"off\" \
         required aria-label=\"Type {id} to confirm\">"
    )
}

pub(super) fn form(csrf: &str, action: &str, inner: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{action}\" class=\"ops-row\">{}{inner}</form>",
        csrf_field(csrf)
    )
}

/// The releases a rollback may pick: ones that ran before and still have an image on the node.
fn rollback_options(releases: &[Release], current: Option<i64>) -> String {
    let mut out = "<option value=\"\">most recent superseded</option>".to_owned();
    for release in releases {
        let usable = release.kind == "normal"
            && matches!(release.status.as_str(), "live" | "superseded")
            && release.image.as_deref().is_some_and(|image| !image.is_empty())
            && release.image_purged_at.is_none();
        if usable && Some(release.id) != current {
            out.push_str(&format!(
                "<option value=\"{0}\">#{0} {1} {2}</option>",
                release.id,
                esc(&release.status),
                esc(release.image.as_deref().unwrap_or(""))
            ));
        }
    }
    out
}

fn actions(csrf: &str, w: &Workload, releases: &[Release]) -> String {
    let base = format!("/workloads/{}/actions", esc(&w.id));
    let git = matches!(w.source, Some(Source::Git { .. }));
    let mut out = String::new();
    let ref_input = if git {
        "<input name=\"git_ref\" placeholder=\"branch, tag or commit (optional)\" maxlength=\"200\" autocomplete=\"off\">"
    } else {
        ""
    };
    out.push_str(&form(
        csrf,
        &format!("{base}/deploy"),
        &format!("{ref_input}<button>Deploy</button>"),
    ));
    out.push_str(&form(csrf, &format!("{base}/restart"), "<button>Restart</button>"));
    if w.replicas == 0 {
        out.push_str(&form(csrf, &format!("{base}/start"), "<button>Start</button>"));
    } else {
        let inner = format!("{}<button>Stop</button>", confirm_input(&w.id));
        out.push_str(&form(csrf, &format!("{base}/stop"), &inner));
    }
    let inner = format!(
        "<select name=\"release\" aria-label=\"Release\">{}</select>{}<button>Roll back</button>",
        rollback_options(releases, w.current_release),
        confirm_input(&w.id)
    );
    out.push_str(&form(csrf, &format!("{base}/rollback"), &inner));
    out
}

fn env_forms(csrf: &str, w: &Workload, env: &[(String, EnvScope)]) -> String {
    let id = esc(&w.id);
    let scopes = "<select name=\"scope\" aria-label=\"Scope\"><option>runtime</option><option>build</option><option>both</option></select>";
    let set = format!(
        "<input name=\"key\" placeholder=\"NAME\" required maxlength=\"100\" autocomplete=\"off\" aria-label=\"Name\">\
         <textarea class=\"secret\" name=\"value\" rows=\"1\" placeholder=\"value (write-only, may have several lines)\" required autocomplete=\"off\" spellcheck=\"false\" aria-label=\"Value\"></textarea>\
         {scopes}<button>Save variable</button>"
    );
    let mut out = form(csrf, &format!("/workloads/{id}/env/set"), &set);
    if !env.is_empty() {
        let names: String =
            env.iter().map(|(key, _)| format!("<option>{}</option>", esc(key))).collect();
        let remove = format!(
            "<select name=\"key\" aria-label=\"Variable\">{names}</select>{}<button>Remove variable</button>",
            confirm_input(&w.id)
        );
        out.push_str(&form(csrf, &format!("/workloads/{id}/env/remove"), &remove));
    }
    out.push_str("<p class=\"mute\">The value is stored and never shown again; a value is at most about 3.5 KB here (use the API for larger ones).</p>");
    out
}

/// The control section under a workload's details.
pub fn panel(
    csrf: &str,
    can: Can,
    w: &Workload,
    env: &[(String, EnvScope)],
    releases: &[Release],
) -> String {
    let id = esc(&w.id);
    let mut out = String::from("<h2>Console</h2><div class=\"ops\">");
    out.push_str(&format!("<p><a href=\"/workloads/{id}/logs\">Logs</a></p>"));
    if ops::is_automation(&w.id) {
        out.push_str(
            "<p>This workload belongs to the shadow-build automation: read-only here.</p></div>",
        );
        return out;
    }
    if can.deploy {
        out.push_str(&actions(csrf, w, releases));
    }
    if can.write {
        out.push_str(&format!("<p><a href=\"/workloads/{id}/edit\">Edit settings</a></p>"));
        out.push_str(&env_forms(csrf, w, env));
        let delete = format!("{}<button>Delete workload</button>", confirm_input(&w.id));
        out.push_str(&form(csrf, &format!("/workloads/{id}/actions/delete"), &delete));
    }
    if !can.deploy && !can.write {
        out.push_str("<p class=\"mute\">This session is read-only.</p>");
    }
    out.push_str("</div>");
    out
}

/// The log page: the server-rendered tail, and the live stream when the script is allowed to run.
pub fn logs_page(id: &str, tail: &str, note: Option<&str>) -> String {
    let id = esc(id);
    let note = note.map(|text| format!("<p class=\"bad\">{}</p>", esc(text))).unwrap_or_default();
    format!(
        "<p><a href=\"/workloads/{id}\">&larr; {id}</a></p>{note}\
         <p class=\"mute\" id=\"logstate\">Last lines. Reload for newer ones; with scripts enabled this page follows the log live.</p>\
         <pre id=\"log\" data-stream=\"/workloads/{id}/logs/stream\">{}</pre>\
         <script src=\"/static/logs.js\"></script>",
        esc(tail)
    )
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
        }
    }

    #[test]
    fn a_read_session_sees_no_buttons_and_shadow_workloads_none_for_anyone() {
        let read = panel("tok", Can { deploy: false, write: false }, &workload("app"), &[], &[]);
        assert!(!read.contains("<form") && read.contains("read-only"));
        let admin = Can { deploy: true, write: true };
        let shadow = panel("tok", admin, &workload("shadow-1"), &[], &[]);
        assert!(!shadow.contains("<form") && shadow.contains("shadow-build automation"));
        let full = panel("tok", admin, &workload("app"), &[], &[]);
        for needle in [
            "/actions/deploy",
            "/actions/stop",
            "/actions/rollback",
            "/actions/delete",
            "/env/set",
            "/edit",
        ] {
            assert!(full.contains(needle), "{needle}");
        }
        assert!(!full.contains("/actions/start") && !full.contains("/env/remove"));
        let deploy_only =
            panel("tok", Can { deploy: true, write: false }, &workload("app"), &[], &[]);
        assert!(
            deploy_only.contains("/actions/restart") && !deploy_only.contains("/actions/delete")
        );
        assert!(!deploy_only.contains("/env/set"));
    }

    #[test]
    fn env_values_are_inputs_only_and_names_are_escaped() {
        let env = [("A\"><i>".to_owned(), EnvScope::Runtime)];
        let html = panel("tok", Can { deploy: true, write: true }, &workload("app"), &env, &[]);
        assert!(html.contains("class=\"secret\" name=\"value\"") && !html.contains("<i>"));
        assert!(html.contains("/env/remove"));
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
        let options = rollback_options(&list, Some(3));
        assert!(options.contains("value=\"2\"") && !options.contains("value=\"3\""));
        assert!(!options.contains("value=\"1\"") && !options.contains("value=\"4\""));
        assert!(!options.contains("value=\"5\""), "an image the pruner removed is not offered");
    }
}
