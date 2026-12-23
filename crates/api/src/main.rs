// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine-api`: the management API of the engine.
//!
//! Configuration (environment):
//! - `ENGINE_DATABASE_URL` (required): Postgres holding the engine schema.
//! - `ENGINE_API_TOKEN` (required, at least 16 characters): bearer token every `/v1` call needs.
//! - `ENGINE_SECRET_KEY_FILE`: file with the key (32 random bytes, hex or base64, mode 0600 or
//!   0640) that encrypts environment values in the database. Unset: they are stored in clear text.
//!   An unusable file stops the start. Give `engine-api` and `engine-controller` the same file.
//! - `ENGINE_API_LISTEN`: listen address (default `127.0.0.1:8080`). The API has no TLS of its
//!   own: put it behind the edge or keep it on a private network. `0.0.0.0`, `::` and public
//!   addresses are refused at start-up.
//! - `ENGINE_API_PRIVATE_LISTEN`: optional second API listener on a private address (for example
//!   the Docker bridge gateway `10.0.1.1:18080`) that accepts `shadow`-scoped tokens and runtime
//!   tokens (`read`/`deploy`/`write` without `admin`, confined to `dv-*` workloads). Needs a
//!   host firewall rule (`docs/operations.md`, section 12). Unset: no such listener.
//! - `ENGINE_HOOK_LISTEN`: optional listener on a private address for `POST /hooks/{workload}` and
//!   nothing else: what GitHub, GitLab and Gitea call after a push. Unset: deploy on push is off.
//!   Needs `ENGINE_HOOK_URL`, the public `https://` address the edge serves it under
//!   (`docs/prod-install.md`, step 23).
//! - `ENGINE_PREVIEW_DOMAIN`: e.g. `pr.example.com`; previews of pull requests get names below it.
//!   Unset: no previews (`docs/prod-install.md`, step 24).
//! - `ENGINE_NODE_MEMORY_MB` (default: host memory minus `ENGINE_NODE_MEMORY_RESERVE_MB`, 1024),
//!   `ENGINE_NODE_CPUS` (default: this machine's CPUs) times `ENGINE_NODE_CPU_OVERCOMMIT` (4):
//!   what the running workloads' limits may add up to; a change beyond it answers 409.
//! - `ENGINE_WARN_FREE_GB` (25), `ENGINE_MIN_FREE_GB` (15): below the larger of them the "disk"
//!   notification is sent. Give the same values as `engine-controller`.
//! - `ENGINE_SMTP_HOST`, `ENGINE_SMTP_USER`, `ENGINE_SMTP_PASSWORD`, `ENGINE_SMTP_FROM` (all or
//!   none), `ENGINE_SMTP_PORT` (465: TLS from the start; any other port: `STARTTLS`): the e-mail
//!   notification channel. Unset: it cannot be added.
//! - `ENGINE_ALLOW_LOCAL_SOURCES=true`: accept `file://` repositories (local trials only).
//! - `ENGINE_ADMIN_LISTEN`: socket address of the read-only admin UI, the VPN address only (for
//!   example `10.0.0.5:8081`). Unset: no admin listener. `0.0.0.0` and `::` are refused.
//! - `ENGINE_ADMIN_ALLOWED_HOSTS`: extra `Host` values (`name:port`, comma separated) the admin
//!   UI answers to besides its own address.
//! - `ENGINE_APP_LOGS_SOCKET`: unix socket of the log reader (`ops/app-logs/`), for the admin
//!   UI's "Çalışma kaydı" (`/run/engine-app-logs.sock`). Unset: off.
//! - `ENGINE_SERVER_LOCATION`: where the server stands, `latitude,longitude` in decimal degrees
//!   (for example `52.5,13.4`); the Erişim map draws a line from each country to it. Unset: no
//!   lines. A value that is not a valid pair stops the start.
//! - `ENGINE_PROTECTED_RESOURCES`: comma-separated Coolify resource uuids the admin UI never
//!   starts, stops or restarts (unset: none). A malformed value stops the start. Give
//!   `engine-controller` the same value.
//! - `DEPLOYVERA_OWNER_LOOKUP_URL`, `DEPLOYVERA_OWNER_LOOKUP_TOKEN` (both or neither): where the
//!   admin Host pages ask which DeployVera customer owns a Coolify resource (`http://` internal
//!   address). Unset: the lookup is off.
//! - `DEPLOYVERA_ADMIN_ACTION_TOKEN` (32+ characters, not the lookup token; needs the lookup):
//!   lets an admin who unlocks with their platform 2FA code change applications through the
//!   DeployVera API (`.../admin/unlock` and `.../admin/actions` next to the lookup's `/owners`).
//!   Unset: no such controls.
//! - `DEPLOYVERA_ADMIN_NO_UNLOCK=true`: skips that 2FA step. The platform must name the admin it
//!   acts as (`ENGINE_ADMIN_NO_UNLOCK_USER_ID`). Only where the admin UI is reachable over the VPN alone.
//! - `COOLIFY_API_URL` (e.g. `http://10.0.1.1:8000/api/v1`), `COOLIFY_READ_TOKEN` (both or neither):
//!   the read-only Coolify explorer of the admin UI. Use a token with the `read` permission only.
//! - `COOLIFY_COPY_INTERVAL_MINUTES`: how often the admin UI's copy of Coolify is brought up to date on
//!   its own (at least 15; unset or 0: only with the button on the Coolify page).

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        None => serve().await,
        Some("import-coolify-logs") => import_logs().await,
        Some(_) => Err("usage: engine-api [import-coolify-logs]".to_owned()),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

/// The controller's disk warning level, for the notification: the same variables and defaults.
fn warn_free_bytes() -> i64 {
    let gib = |name: &str, default: i64| {
        std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
    };
    gib("ENGINE_WARN_FREE_GB", 25).max(gib("ENGINE_MIN_FREE_GB", 15)).saturating_mul(1 << 30)
}

/// Build logs of Coolify from stdin into the copy (`admin::import_logs`).
async fn import_logs() -> Result<(), String> {
    let url = std::env::var("ENGINE_DATABASE_URL").map_err(|_| "ENGINE_DATABASE_URL is not set")?;
    let client = contract::connect(&url).await.map_err(|error| error.to_string())?;
    let input = std::io::BufReader::new(std::io::stdin());
    let done = api::admin::import_logs::import(&client, input).await?;
    println!("{} build logs stored, {} skipped", done.stored, done.skipped);
    Ok(())
}

async fn serve() -> Result<(), String> {
    let database_url =
        std::env::var("ENGINE_DATABASE_URL").map_err(|_| "ENGINE_DATABASE_URL is not set")?;
    let token = std::env::var("ENGINE_API_TOKEN").map_err(|_| "ENGINE_API_TOKEN is not set")?;
    let listen = std::env::var("ENGINE_API_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".to_owned());
    // Refused before anything is opened: the management API must never listen on every interface.
    contract::bind::checked_listen("ENGINE_API_LISTEN", &listen, contract::bind::Reach::Private)?;
    let private = match std::env::var("ENGINE_API_PRIVATE_LISTEN") {
        Ok(value) => Some(contract::bind::checked_listen(
            "ENGINE_API_PRIVATE_LISTEN",
            &value,
            contract::bind::Reach::Private,
        )?),
        Err(_) => None,
    };
    let hooks = match (std::env::var("ENGINE_HOOK_LISTEN"), std::env::var("ENGINE_HOOK_URL")) {
        (Ok(listen), Ok(url)) => Some((
            contract::bind::checked_listen(
                "ENGINE_HOOK_LISTEN",
                &listen,
                contract::bind::Reach::Private,
            )?,
            url,
        )),
        (Err(_), Err(_)) => None,
        _ => return Err("set ENGINE_HOOK_LISTEN and ENGINE_HOOK_URL together or not at all".into()),
    };
    let allow_local = std::env::var("ENGINE_ALLOW_LOCAL_SOURCES").as_deref() == Ok("true");

    contract::secret::check()?;
    builder::sweep_leftovers();
    let protected = contract::host::protected_from_env()?;

    // Checked before anything is opened, so a bad address stops the daemon at start-up.
    let admin = match std::env::var("ENGINE_ADMIN_LISTEN") {
        Ok(listen) => {
            let hosts = std::env::var("ENGINE_ADMIN_ALLOWED_HOSTS").ok();
            let settings = api::admin::settings(&listen, hosts.as_deref())?
                .with_protected_resources(protected);
            // Both or neither: a URL without its token (or the reverse) is a mistake, not "off".
            let lookup = (
                std::env::var("DEPLOYVERA_OWNER_LOOKUP_URL"),
                std::env::var("DEPLOYVERA_OWNER_LOOKUP_TOKEN"),
            );
            let settings = match lookup {
                (Ok(url), Ok(token)) => settings.with_owner_lookup(&url, &token)?,
                (Err(_), Err(_)) => settings,
                _ => {
                    return Err("set DEPLOYVERA_OWNER_LOOKUP_URL and DEPLOYVERA_OWNER_LOOKUP_TOKEN together or not at all".into());
                }
            };
            // Changes through the platform: its own secret, next to the lookup address.
            let settings = match std::env::var("DEPLOYVERA_ADMIN_ACTION_TOKEN") {
                Ok(token) if !token.trim().is_empty() => {
                    let no_unlock = std::env::var("DEPLOYVERA_ADMIN_NO_UNLOCK")
                        .is_ok_and(|v| v.trim() == "true");
                    settings.with_admin_actions(&token, no_unlock)?
                }
                _ => settings,
            };
            let settings = match std::env::var("ENGINE_APP_LOGS_SOCKET") {
                Ok(path) if !path.trim().is_empty() => settings.with_app_logs(path.trim()),
                _ => settings,
            };
            let settings = settings.with_database_tools(api::admin::DatabaseTools::from_env()?);
            // Optional; a value that is not "lat,lon" stops the start, like the other settings.
            let settings = match std::env::var("ENGINE_SERVER_LOCATION") {
                Ok(value) if !value.trim().is_empty() => settings.with_server_location(&value)?,
                _ => settings,
            };
            let settings = match std::env::var("COOLIFY_COPY_INTERVAL_MINUTES") {
                Ok(value) if !value.trim().is_empty() => settings.with_copy_interval(&value)?,
                _ => settings,
            };
            let coolify = (std::env::var("COOLIFY_API_URL"), std::env::var("COOLIFY_READ_TOKEN"));
            Some(match coolify {
                (Ok(url), Ok(token)) => settings.with_coolify(&url, &token)?,
                (Err(_), Err(_)) => settings,
                _ => {
                    return Err(
                        "set COOLIFY_API_URL and COOLIFY_READ_TOKEN together or not at all".into(),
                    );
                }
            })
        }
        Err(_) => None,
    };

    let mut state = api::AppState::new(&database_url, &token, allow_local)?;
    if let Some((_, url)) = &hooks {
        state = state.with_hook_url(url)?;
    }
    if let Ok(domain) = std::env::var("ENGINE_PREVIEW_DOMAIN") {
        state = state.with_preview_domain(&domain)?;
    }
    state.check_schema().await?;
    // Sends the operator's notifications (channels are added in the admin UI).
    let notices = api::notify::Config {
        warn_free_bytes: warn_free_bytes(),
        admin: admin.as_ref().map(api::admin::Settings::base_url),
        smtp: api::smtp::Smtp::from_env()?,
    };
    tokio::spawn(api::notify::run(state.clone(), notices.clone()));
    if let Some(settings) = admin {
        let settings = settings.with_notices(notices);
        let address = settings.listen();
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|error| format!("cannot listen on {address} (admin UI): {error}"))?;
        eprintln!("admin UI listening on {address}");
        let router = api::admin::router(state.clone(), &settings);
        // The same single-threaded runtime serves it; it ends with the process.
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("admin UI stopped: {error}");
            }
        });
    }
    if let Some((address, _)) = hooks {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|error| format!("cannot listen on {address} (push hooks): {error}"))?;
        eprintln!("push hooks listening on {address}");
        let router = api::hooks::router(state.clone())?;
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("push hooks stopped: {error}");
            }
        });
    }
    if let Some(address) = private {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|error| format!("cannot listen on {address} (private API): {error}"))?;
        eprintln!("private API (shadow and runtime tokens only) listening on {address}");
        let router = api::private_router(state.clone());
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("private API stopped: {error}");
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(|error| format!("cannot listen on {listen}: {error}"))?;
    eprintln!("management API listening on {listen}");
    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|error| error.to_string())
}
