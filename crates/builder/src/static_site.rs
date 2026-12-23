// SPDX-License-Identifier: FSL-1.1-ALv2
//! Static sites (`spec.publish_directory`): the engine tells Railpack what to serve and with which
//! web server configuration, by writing two files into the checkout and setting three variables.
//!
//! The configuration is the engine's own because Railpack 0.46.1's hides only `.git` and `.env*`
//! and takes the single page application switch from a file in the repository.

use std::path::Path;

/// Where Railpack's Node provider looks for `package.json`.
const PACKAGE_MANIFESTS: [&str; 3] = ["package.json", "package.json5", "package.yaml"];

/// Whether Railpack builds the site before serving it.
pub(crate) fn has_manifest(context: &Path) -> bool {
    PACKAGE_MANIFESTS.iter().any(|name| context.join(name).is_file())
}

/// Writes the configuration for serving `publish` (a path inside `context`, `/` for all of it) and
/// returns the variables to plan with. With a `package.json` Railpack builds the site first.
pub(crate) fn prepare(
    context: &Path,
    publish: &str,
    spa: bool,
) -> Result<Vec<(&'static str, String)>, String> {
    let publish = crate::clean_relative_path(publish)?;
    let node = has_manifest(context);
    // Without a build the directory has to be there already, or every page would answer 404.
    if !node && let Some(relative) = &publish {
        crate::guard::resolve_inside(context, relative, false).map_err(|error| {
            format!("{error} (there is no package.json, so nothing would create it)")
        })?;
    }
    let dir = publish.as_deref().unwrap_or(".");
    write(context, "Caddyfile.template", &caddyfile(publish.as_deref(), spa))?;
    // Another language's manifest next to the site must not make Railpack run it as an app.
    let provider = if node { "node" } else { "staticfile" };
    let config = match std::fs::read(context.join("railpack.json")) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes).ok(),
        Err(_) => Some(serde_json::json!({})),
    };
    // A file that is not plain JSON is left for Railpack to read.
    if let Some(serde_json::Value::Object(mut config)) = config {
        config.insert("provider".into(), provider.into());
        write(context, "railpack.json", &serde_json::Value::Object(config).to_string())?;
    }
    // Where each provider puts the file; set so that a Procfile cannot replace the web server.
    let served = if node { "/Caddyfile" } else { "Caddyfile" };
    let output = if node { "RAILPACK_SPA_OUTPUT_DIR" } else { "RAILPACK_STATIC_FILE_ROOT" };
    Ok(vec![
        (output, dir.to_owned()),
        ("RAILPACK_NO_SPA", "0".to_owned()),
        ("RAILPACK_START_CMD", format!("caddy run --config {served} --adapter caddyfile 2>&1")),
    ])
}

/// Replaces the file; a symbolic link of that name is removed, never written through.
fn write(context: &Path, name: &str, contents: &str) -> Result<(), String> {
    let path = context.join(name);
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, contents).map_err(|error| format!("cannot write {name}: {error}"))
}

/// `publish` is cleaned: its characters cannot end a Caddyfile token or open a placeholder.
fn caddyfile(publish: Option<&str>, spa: bool) -> String {
    let root = publish.map_or("/app".to_owned(), |dir| format!("/app/{dir}"));
    // Serving the whole repository: keep the build's own files to ourselves.
    let hide = match publish {
        None => {
            " {\n\t\t\thide Caddyfile Caddyfile.template Staticfile railpack.json node_modules Dockerfile docker-compose.yaml\n\t\t}"
        }
        Some(_) => "",
    };
    let fallback = if spa { " /index.html" } else { "" };
    format!(
        r#"{{
	admin off
	persist_config off
	auto_https off
	servers {{
		trusted_proxies static private_ranges
	}}
}}

:{{$PORT:80}} {{
	log {{
		format json
	}}
	header {{
		X-Content-Type-Options "nosniff"
		Referrer-Policy "strict-origin-when-cross-origin"
		-Server
	}}
	root * {root}
	encode zstd gzip

	# No dotfiles (.git, .env, ...); /.well-known/ is public by definition.
	@hidden {{
		path */.*
		not path /.well-known/*
	}}
	# A directory is redirected to its trailing slash, so relative links in it work.
	route {{
		error @hidden 404
		try_files {{path}} {{path}}.html {{path}}/{fallback}
		file_server{hide}
	}}
	handle_errors {{
		@page file /404.html
		handle @page {{
			rewrite * /404.html
			file_server
		}}
		respond "{{err.status_code}} {{err.status_text}}" {{err.status_code}}
	}}
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(env: &'a [(&str, String)], name: &str) -> Option<&'a str> {
        env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.as_str())
    }

    #[test]
    fn a_plain_site_is_served_by_the_staticfile_provider() {
        let repo = tempfile::tempdir().unwrap();
        let env = prepare(repo.path(), "/", false).unwrap();
        assert_eq!(get(&env, "RAILPACK_STATIC_FILE_ROOT"), Some("."));
        assert!(get(&env, "RAILPACK_START_CMD").unwrap().contains("--config Caddyfile "));
        let caddy = std::fs::read_to_string(repo.path().join("Caddyfile.template")).unwrap();
        assert!(caddy.contains("root * /app\n") && caddy.contains("hide Caddyfile"), "{caddy}");
        assert!(caddy.contains("{path}/\n"), "no fallback without spa: {caddy}");
        assert!(!caddy.contains("{{"), "Railpack reads it as a Go template: {caddy}");
        let config = std::fs::read_to_string(repo.path().join("railpack.json")).unwrap();
        assert_eq!(config, r#"{"provider":"staticfile"}"#);
    }

    #[test]
    fn a_built_site_is_served_by_the_node_provider_and_keeps_its_railpack_config() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("package.json"), "{}").unwrap();
        std::fs::write(repo.path().join("railpack.json"), r#"{"packages":{"node":"22"}}"#).unwrap();
        // The directory does not exist yet: the build creates it.
        let env = prepare(repo.path(), "/dist/", true).unwrap();
        assert_eq!(get(&env, "RAILPACK_SPA_OUTPUT_DIR"), Some("dist"));
        assert!(get(&env, "RAILPACK_START_CMD").unwrap().contains("--config /Caddyfile "));
        let caddy = std::fs::read_to_string(repo.path().join("Caddyfile.template")).unwrap();
        assert!(caddy.contains("root * /app/dist\n") && !caddy.contains("hide "), "{caddy}");
        assert!(caddy.contains("{path}/ /index.html\n"), "{caddy}");
        let config = std::fs::read(repo.path().join("railpack.json")).unwrap();
        let config: serde_json::Value = serde_json::from_slice(&config).unwrap();
        assert_eq!(config, serde_json::json!({"packages": {"node": "22"}, "provider": "node"}));
    }

    #[test]
    fn a_directory_nothing_creates_and_paths_outside_the_repository_are_refused() {
        let repo = tempfile::tempdir().unwrap();
        let error = prepare(repo.path(), "dist", false).unwrap_err();
        assert!(error.contains("no package.json"), "{error}");
        for bad in ["..", "a/../..", "//etc", "a b", "a;b", "$(id)", "{env.HOME}", "a\nb"] {
            assert!(prepare(repo.path(), bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_link_in_the_checkout_is_replaced_not_written_through() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target");
        std::fs::write(&target, "untouched").unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&target, repo.path().join("Caddyfile.template")).unwrap();
        prepare(repo.path(), "/", false).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
    }
}
