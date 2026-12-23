use super::*;
use controller::compose_policy::{Policy, sanitize};
use serde_json::Value;
use std::collections::BTreeSet;

/// Every `${NAME}` of a text, and whether it has a default (`${NAME:-…}`).
fn references(text: &str) -> Vec<(&str, bool)> {
    text.split("${")
        .skip(1)
        .map(|rest| {
            let inner = &rest[..rest.find('}').expect("an unclosed ${")];
            let (name, how) = inner.split_at(inner.find(':').expect("${NAME:?} or ${NAME:-x}"));
            (name, how.starts_with(":-"))
        })
        .collect()
}

/// What `docker compose config` would hand the policy for these files: variables filled in,
/// `source:/target` mounts in long form.
fn resolved(compose: &str) -> Value {
    let mut text = compose.to_owned();
    for (name, _) in references(compose) {
        let from = text.find(&format!("${{{name}:")).unwrap();
        let to = from + text[from..].find('}').unwrap() + 1;
        text.replace_range(from..to, "x");
    }
    let mut model: Value = serde_yaml_ng::from_str(&text).unwrap();
    for volume in model["volumes"].as_object_mut().into_iter().flatten() {
        *volume.1 = json!({});
    }
    for service in model["services"].as_object_mut().unwrap().values_mut() {
        for mount in service.get_mut("volumes").and_then(Value::as_array_mut).into_iter().flatten()
        {
            let (source, target) = mount.as_str().unwrap().split_once(':').unwrap();
            *mount = json!({ "type": "volume", "source": source, "target": target });
        }
    }
    model
}

#[test]
fn every_template_is_complete_and_passes_the_compose_policy() {
    let folders = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src/admin/templates"));
    assert_eq!(folders.unwrap().count(), TEMPLATES.len(), "a folder that is not listed");
    let mut keys = BTreeSet::new();
    for t in TEMPLATES.iter() {
        let (key, m) = (t.key, &t.meta);
        assert!(keys.insert(key) && valid_workload_id(key), "{key}");
        assert!(CATEGORIES.contains(&m.category.as_str()), "{key}: {}", m.category);
        assert!(m.site.starts_with("https://") && !m.notes.is_empty(), "{key}");
        assert!(!m.sources.is_empty() && m.checked.len() == 10, "{key}: source and date");
        assert!(m.sources.iter().all(|s| s.starts_with("https://")), "{key}");
        assert!(t.text().len() < contract::model::MAX_COMPOSE_TEXT_BYTES);

        let model = resolved(t.compose);
        let services = model["services"].as_object().unwrap();
        for (name, service) in services {
            let image = service["image"].as_str().unwrap();
            let (_, tag) = image.rsplit_once(':').expect("a tag");
            assert!(tag.contains('.') && !tag.contains("latest"), "{key}: {image}");
            assert!(service["mem_limit"].is_string(), "{key}/{name}: memory");
            assert!(service["healthcheck"]["test"].is_array(), "{key}/{name}: health check");
        }
        let routed = [m.service.clone()];
        let policy = Policy {
            project: "dv-x",
            workload: "x",
            release: 1,
            mount_root: "/p",
            checkout: "/c",
            routed: &routed,
            memory_total_mb: None,
            cpus_total: None,
            default_memory_mb: 512,
            pids_limit: 512,
            stored_text: true,
        };
        let out = sanitize(&model, &policy).unwrap_or_else(|why| panic!("{key}: {why:?}")).file;
        let kept: u64 = out["services"]
            .as_object()
            .unwrap()
            .values()
            .fold(0, |sum, service| sum + (service["mem_limit"].as_u64().unwrap() >> 20));
        assert_eq!(kept, memory_mb(t.compose), "{key}: the card says what the policy gives");

        // Every variable is made or asked, and every one of them is used.
        let typed: BTreeMap<String, String> = m
            .vars
            .iter()
            .filter_map(|var| match var {
                Var::Asked { name, .. } => Some((name.clone(), "Aa1!@aaaaaaaaaaaaaaaa".into())),
                _ => None,
            })
            .collect();
        let env = t.variables("a.example.com", &typed).unwrap();
        let made: BTreeSet<&str> = env.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(made.len(), env.len(), "{key}: a variable twice");
        assert!(made.iter().all(|name| contract::model::valid_env_key(name)), "{key}");
        let used = references(t.compose);
        for (name, default) in &used {
            assert!(*default || made.contains(name), "{key}: ${{{name}}} is never set");
        }
        for name in &made {
            assert!(used.iter().any(|(used, _)| used == name), "{key}: {name} is never used");
        }
        for (name, value) in &env {
            assert!(!value.contains('{'), "{key}: {name}");
        }
        assert!(after_install(&t.text(), &[]).contains("Kurulumdan sonra"), "{key}");
    }
}

#[test]
fn generated_secrets_are_long_and_differ() {
    let (a, b) = (random().unwrap(), random().unwrap());
    assert!(a.len() == 64 && a != b);
}

#[test]
fn a_domain_is_a_bare_name_with_a_dot() {
    assert_eq!(domain_of(" N8N.Example.com. ").unwrap(), "n8n.example.com");
    for bad in
        ["", "localhost", "https://a.example.com", "a.example.com/x", "*.example.com", "a b.c"]
    {
        assert!(domain_of(bad).is_err(), "{bad}");
    }
}

#[test]
fn what_was_typed_is_escaped_and_a_password_is_never_drawn_again() {
    let t = find("directus").unwrap();
    let password = "p".repeat(12);
    let typed: BTreeMap<String, String> = [
        ("domain", "\"><script>"),
        ("ADMIN_EMAIL", "<b>@x"),
        ("ADMIN_PASSWORD", password.as_str()),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into();
    let html = install_view("tok", t, &typed, Some("<i>"), true);
    assert!(!html.contains("<script>") && !html.contains("<b>@x") && !html.contains("<i>"));
    assert!(html.contains("&lt;b&gt;@x") && !html.contains(&password));
    let short = [("ADMIN_PASSWORD".to_owned(), "hunter2".to_owned())].into();
    let error = t.variables("a.example.com", &short).unwrap_err();
    assert!(!error.detail().contains("hunter2"));
    assert!(install_view("tok", t, &typed, None, false).contains("ENGINE_SECRET_KEY_FILE"));
}

#[test]
fn the_gallery_filters_by_word_and_category() {
    let all = list("", "");
    assert!(TEMPLATES.iter().all(|t| all.contains(&format!("template={}\"", t.key))));
    let one = list("PAROLA", "");
    assert!(one.contains("template=vaultwarden") && !one.contains("template=ghost"));
    let kind = list("", "İzleme");
    assert!(kind.contains("template=grafana") && !kind.contains("template=ghost"));
    assert!(list("<x>", "").contains("&lt;x&gt;") && list("zzzz", "").contains("uyan hazır"));
}
