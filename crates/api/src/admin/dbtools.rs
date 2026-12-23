// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator's tools for a managed database: show its password, change it, reach it over the
//! VPN, and download, delete, upload and restore backup files. Everything here needs the admin
//! scope and leaves an audit row. What runs in the database's container is the controller's work
//! (`contract::dbjobs`); files are read and written in `ENGINE_DATABASE_BACKUP_DIR`, which the
//! API shares with it.

use super::dbtools_view as view;
use super::ops::Confirm;
use super::ops_routes::{audit, finish, gate};
use super::{Admin, Signed, failed, not_found, page, session};
use crate::access::Scope;
use crate::backups::RestoreBody;
use crate::error::ApiError;
use crate::{lifecycle, workloads};
use axum::body::Body;
use axum::extract::multipart::{Field, Multipart};
use axum::extract::{DefaultBodyLimit, Extension, Form, Path, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use contract::model::{Database, DatabaseEngine, Workload, valid_workload_id};
use contract::{backups, dbjobs, offsite, store};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio_postgres::Client;

const DEFAULT_UPLOAD_MB: u64 = 2048;
const DEFAULT_MIN_FREE_GB: u64 = 15;
/// How long the database page waits for the database's figures.
const STATS_WAIT: Duration = Duration::from_secs(6);
/// A text field of the upload form.
const FIELD_MAX: usize = 1024;
/// The free space is looked at again after this much of an upload.
const DISK_EVERY: u64 = 64 << 20;
/// One upload at a time, so two of them cannot fill the disk between the space check and the end.
static ONE_UPLOAD: Semaphore = Semaphore::const_new(1);

/// What the tools need from the environment of `engine-api`.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// `ENGINE_DATABASE_BACKUP_DIR`, the controller's.
    pub backup_dir: Option<PathBuf>,
    pub upload_max_bytes: u64,
    pub min_free_bytes: u64,
    /// `ENGINE_DATABASE_VPN_ADDRESS`; unset hides "VPN üzerinden bağlan".
    pub vpn: Option<IpAddr>,
    /// `ENGINE_OFFSITE_ALLOW_PRIVATE=true` (tests only): the bucket for copies of backups may be
    /// `http://` or have a private address.
    pub offsite_allow_private: bool,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let number = |name: &str, default: u64| match std::env::var(name) {
            Ok(value) if !value.trim().is_empty() => value
                .trim()
                .parse()
                .map_err(|_| format!("{name} must be a whole number, not {value:?}")),
            _ => Ok(default),
        };
        Ok(Self {
            backup_dir: std::env::var_os("ENGINE_DATABASE_BACKUP_DIR")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
            upload_max_bytes: number("ENGINE_DATABASE_UPLOAD_MAX_MB", DEFAULT_UPLOAD_MB)? << 20,
            min_free_bytes: number("ENGINE_MIN_FREE_GB", DEFAULT_MIN_FREE_GB)? << 30,
            vpn: contract::bind::vpn_address_from_env()?,
            offsite_allow_private: std::env::var("ENGINE_OFFSITE_ALLOW_PRIVATE").as_deref()
                == Ok("true"),
        })
    }
}

pub(super) fn routes() -> Router<Admin> {
    Router::new()
        .route("/workloads/{id}/database/reveal", post(reveal))
        .route("/workloads/{id}/database/rotate", post(rotate))
        .route("/workloads/{id}/database/vpn", post(vpn))
        .route("/workloads/{id}/backups/{backup}/download", post(download))
        .route("/workloads/{id}/backups/{backup}/delete", post(delete))
        .route("/workloads/{id}/backups/{backup}/inplace", post(in_place))
        // The upload counts its own bytes while it writes them to disk.
        .route("/workloads/{id}/backups/upload", post(upload).layer(DefaultBodyLimit::disable()))
        .route("/static/copy.js", get(copy_js))
}

async fn copy_js() -> Response {
    let headers = [(CONTENT_TYPE, "text/javascript; charset=utf-8")];
    (headers, include_str!("copy.js")).into_response()
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ToolForm {
    confirm: String,
    /// VPN: `on` or `off`.
    on: String,
    /// Delete: `yes` when the only good backup may go.
    only: String,
    /// Delete: `yes` when the copy in the bucket goes too.
    remote: String,
}

/// Gate of every tool: the admin scope, a valid id and, when given, the typed confirmation.
async fn allowed(
    admin: &Admin,
    me: &Signed,
    id: &str,
    confirm: Confirm<'_>,
    path: &str,
) -> Result<(), Response> {
    if !valid_workload_id(id) {
        return Err(not_found(me));
    }
    gate(admin, me, id, Scope::Admin, confirm, path).await
}

async fn database(client: &Client, id: &str) -> Result<(Workload, Database), ApiError> {
    let workload = workloads::load(client, id).await?;
    let database = workload
        .spec
        .database
        .clone()
        .ok_or_else(|| ApiError::bad_request(format!("{id} bir veritabanı değil")))?;
    Ok((workload, database))
}

fn running(workload: &Workload) -> Result<(), ApiError> {
    if workload.replicas > 0 && workload.current_release.is_some() {
        return Ok(());
    }
    Err(ApiError::conflict("veritabanı çalışmıyor: önce yayınla veya başlat"))
}

/// The general tab of a database: connection, password, VPN and figures.
pub(super) async fn general(
    admin: &Admin,
    me: &Signed,
    client: &Client,
    found: &Workload,
) -> Result<String, String> {
    let text = |error: contract::store::Error| error.to_string();
    let Some(database) = &found.spec.database else { return Ok(String::new()) };
    let apps = store::linked_by(client, &found.id).await.map_err(text)?;
    let stale = dbjobs::stale_apps(client, found).await.map_err(text)?;
    let rotation = dbjobs::last_rotation(client, found).await.map_err(text)?;
    let published = dbjobs::published_vpn(client, &found.id).await.map_err(text)?;
    let figures = match running(found) {
        Ok(()) => Some(dbjobs::stats(client, found, STATS_WAIT).await.map_err(text)?),
        Err(_) => None,
    };
    let shown = view::General {
        id: &found.id,
        database,
        apps: &apps,
        stale: &stale,
        rotation: rotation.as_ref().map(|(status, error)| (status.as_str(), error.as_deref())),
        vpn: admin.database.vpn,
        vpn_port: found.spec.vpn_port,
        published,
        figures: figures.as_ref(),
        admin: me.actor.allows(Scope::Admin),
        deploy: me.actor.allows(Scope::Deploy),
    };
    Ok(view::general(&me.csrf, &shown))
}

/// `POST .../database/reveal`: the password and the URLs, once. The listener sends every answer
/// with `Cache-Control: no-store`.
async fn reveal(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Response {
    let path = format!("/workloads/{id}/database/reveal");
    if let Err(response) = allowed(&admin, &me, &id, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let (workload, database) = database(&client, &id).await?;
        let env = store::env_pairs(&client, &workload.id).await?;
        let password = env
            .into_iter()
            .find(|(key, _)| key == database.password_key())
            .ok_or_else(|| ApiError::not_found("bu veritabanının kayıtlı parolası yok"))?
            .1;
        let vpn = admin.database.vpn.zip(dbjobs::published_vpn(&client, &id).await?);
        Ok::<_, ApiError>(view::revealed(&id, &database, &password, vpn))
    }
    .await;
    match outcome {
        Ok(body) => {
            audit(&admin, &me, &path, 200).await;
            page(&me, "projects", &id, &body)
        }
        Err(error) => finish(&admin, &me, &id, &path, Err(error)).await,
    }
}

/// `POST .../database/rotate`: a new password, set by the controller inside the database.
async fn rotate(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<ToolForm>,
) -> Response {
    let path = format!("/workloads/{id}/database/rotate");
    let confirm = Confirm::Typed(&form.confirm);
    if let Err(response) = allowed(&admin, &me, &id, confirm, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let (workload, _) = database(&client, &id).await?;
        if !contract::secret::enabled() {
            return Err(ApiError::conflict(
                "şifreleme anahtarı kurulu değil (ENGINE_SECRET_KEY_FILE): yeni parola açık \
                 yazıyla saklanacağı için değiştirilmedi",
            ));
        }
        running(&workload)?;
        let busy = backups::backups(&client, &id).await?;
        let restoring = backups::restores(&client, &id).await?;
        let open = |status: &str| matches!(status, "queued" | "running");
        if busy.iter().any(|b| open(&b.status)) || restoring.iter().any(|r| open(&r.status)) {
            return Err(ApiError::conflict("bir yedek veya geri yükleme sürüyor: bitince dene"));
        }
        let password = workloads::new_password()?;
        dbjobs::request(&client, &workload, dbjobs::Kind::Rotate, Some(&password))
            .await?
            .ok_or_else(|| ApiError::conflict("parola değişikliği zaten sürüyor"))?;
        Ok("database_rotate")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST .../database/vpn`: publishes the database's port on the VPN address, or stops it, and
/// recreates the container.
async fn vpn(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<ToolForm>,
) -> Response {
    let path = format!("/workloads/{id}/database/vpn");
    let confirm = Confirm::Typed(&form.confirm);
    if let Err(response) = allowed(&admin, &me, &id, confirm, &path).await {
        return response;
    }
    let outcome = async {
        let on = form.on == "on";
        if on && admin.database.vpn.is_none() {
            return Err(ApiError::conflict(
                "VPN adresi ayarlı değil (ENGINE_DATABASE_VPN_ADDRESS)",
            ));
        }
        let client = admin.app.pool.get().await?;
        let (workload, _) = database(&client, &id).await?;
        running(&workload)?;
        // The same lock as every other change of a workload's spec and replicas.
        let room = admin.app.admission_lock.lock().await;
        let published = dbjobs::published_vpn(&client, &id).await?;
        let changed = if on {
            match dbjobs::open_vpn(&client, &id).await {
                Ok(Some(port)) => published != Some(port),
                Ok(None) => return Err(ApiError::conflict("boş VPN portu kalmadı")),
                Err(error) if error.is_unique_violation() => {
                    return Err(ApiError::conflict("port aynı anda alındı: tekrar dene"));
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            dbjobs::close_vpn(&client, &id).await? || published.is_some()
        };
        drop(room);
        if !changed {
            return Ok("unchanged");
        }
        drop(client);
        let restarted = lifecycle::restart(State(admin.app.clone()), Path(id.clone())).await;
        if let Err(error) = restarted {
            // Nothing was recreated: the page must not claim otherwise.
            let client = admin.app.pool.get().await?;
            if on {
                let _room = admin.app.admission_lock.lock().await;
                dbjobs::close_vpn(&client, &id).await?;
            }
            return Err(error);
        }
        Ok(if on { "database_vpn_on" } else { "database_vpn_off" })
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

fn directory(admin: &Admin) -> Result<&FsPath, ApiError> {
    admin.database.backup_dir.as_deref().ok_or_else(|| {
        ApiError::conflict("yedekler kapalı: ENGINE_DATABASE_BACKUP_DIR ayarlı değil")
    })
}

/// The name a downloaded file gets, after what is in it.
fn extension(engine: &str, head: &[u8]) -> &'static str {
    let packed = head.starts_with(&[0x1f, 0x8b]);
    match engine {
        "volumes" => "tar.gz",
        "redis" | "valkey" => "rdb",
        "mongodb" if packed => "archive.gz",
        "mongodb" => "archive",
        "postgres" if head.starts_with(b"PGDMP") => "dump",
        _ if packed => "sql.gz",
        _ => "sql",
    }
}

/// Whether the first bytes of an uploaded file can be what the database takes. The controller
/// reads the whole file with the server's own tools before it loads anything.
fn check_format(engine: DatabaseEngine, head: &[u8]) -> Result<(), &'static str> {
    let starts = |marks: &[&[u8]]| marks.iter().any(|mark| head.starts_with(mark));
    const GZIP: &[u8] = &[0x1f, 0x8b];
    let (ok, wanted) = match engine {
        DatabaseEngine::Postgres => (
            starts(&[b"PGDMP", GZIP, b"--", b"SET ", b"\\restrict"]),
            "PostgreSQL için pg_dump çıktısı gerekir (-Fc ya da düz .sql, .sql.gz)",
        ),
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => (
            starts(&[GZIP, b"--", b"/*"]),
            "MySQL ve MariaDB için mysqldump çıktısı gerekir (.sql ya da .sql.gz)",
        ),
        DatabaseEngine::Mongodb => (
            starts(&[GZIP, &[0x6d, 0xe2, 0x99, 0x81]]),
            "MongoDB için mongodump --archive dosyası gerekir (.archive ya da .gz)",
        ),
        DatabaseEngine::Redis | DatabaseEngine::Valkey => {
            (starts(&[b"REDIS0", b"VALKEY"]), "Redis ve Valkey için .rdb dosyası gerekir")
        }
    };
    ok.then_some(()).ok_or(wanted)
}

async fn download(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, backup)): Path<(String, i64)>,
) -> Response {
    let path = format!("/workloads/{id}/backups/{backup}/download");
    if let Err(response) = allowed(&admin, &me, &id, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let dir = directory(&admin)?;
        let client = admin.app.pool.get().await?;
        let gone = || ApiError::not_found("bu yedeğin dosyası yok");
        let (found, file) = backups::file_of(&client, dir, &id, backup)
            .await?
            .filter(|(found, _)| found.obtainable())
            .ok_or_else(gone)?;
        let Ok(mut open) = tokio::fs::File::open(&file).await else {
            // Only in the bucket: the controller brings it back, the page shows when it is here.
            return match offsite::request_fetch(&client, &id, backup).await? {
                true => Ok(None),
                false => Err(gone()),
            };
        };
        let size = open.metadata().await.map_err(ApiError::internal)?.len();
        let mut head = Vec::new();
        (&mut open).take(8).read_to_end(&mut head).await.map_err(ApiError::internal)?;
        let open = tokio::fs::File::open(&file).await.map_err(|_| gone())?;
        let day = found.requested_at.get(..10).unwrap_or("");
        let name = format!("{id}-{day}-{backup}.{}", extension(&found.engine, &head));
        Ok::<_, ApiError>(Some((open, size, name)))
    }
    .await;
    let (file, size, name) = match outcome {
        Ok(Some(found)) => found,
        Ok(None) => return finish(&admin, &me, &id, &path, Ok("backup_fetching")).await,
        Err(error) => return finish(&admin, &me, &id, &path, Err(error)).await,
    };
    audit(&admin, &me, &path, 200).await;
    let chunks = stream::try_unfold(file, |mut file| async move {
        let mut buffer = vec![0; 64 * 1024];
        let read = file.read(&mut buffer).await?;
        buffer.truncate(read);
        Ok::<_, std::io::Error>((read > 0).then_some((buffer, file)))
    });
    let headers = [
        (CONTENT_TYPE, "application/octet-stream".to_owned()),
        (CONTENT_LENGTH, size.to_string()),
        (CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
    ];
    (StatusCode::OK, headers, Body::from_stream(chunks)).into_response()
}

async fn delete(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, backup)): Path<(String, i64)>,
    Form(form): Form<ToolForm>,
) -> Response {
    let path = format!("/workloads/{id}/backups/{backup}/delete");
    let confirm = Confirm::Typed(&form.confirm);
    if let Err(response) = allowed(&admin, &me, &id, confirm, &path).await {
        return response;
    }
    let outcome = async {
        let dir = directory(&admin)?;
        let client = admin.app.pool.get().await?;
        let (found, file) = backups::file_of(&client, dir, &id, backup)
            .await?
            .ok_or_else(|| ApiError::not_found("böyle bir yedek yok"))?;
        if found.removed_at.is_some() {
            // Only the copy is left.
            if form.remote == "yes" && offsite::request_delete(&client, &id, backup).await? {
                return Ok("backup_copy_deleted");
            }
            return Err(ApiError::conflict(
                "silinmedi: uzakta silinecek bir kopya yok ya da bir geri yüklemede kullanılıyor",
            ));
        }
        if !backups::mark_removed(&client, &id, backup, form.only == "yes").await? {
            return Err(ApiError::conflict(
                "silinmedi: bu tek sağlam yedek (yine de silmek için kutuyu işaretle), bir geri \
                 yüklemede kullanılıyor ya da dosyası zaten yok",
            ));
        }
        match tokio::fs::remove_file(&file).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                backups::unmark_removed(&client, backup).await?;
                Err(ApiError::internal(error))
            }
            _ => {
                if form.remote == "yes" {
                    offsite::request_delete(&client, &id, backup).await?;
                }
                Ok("backup_deleted")
            }
        }
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// Queues the restore of `backup` into its own database. The controller takes a safety backup
/// before it touches anything.
async fn restore_here(client: &Client, id: &str, backup: i64) -> Result<(), ApiError> {
    let (workload, database) = database(client, id).await?;
    running(&workload)?;
    let (found, spec) = backups::backup(client, id, backup)
        .await?
        .ok_or_else(|| ApiError::not_found("böyle bir yedek yok"))?;
    if found.earlier_workload || spec.database.as_ref() != Some(&database) {
        return Err(ApiError::conflict(
            "bu yedek aynı veritabanının değil: yeni bir veritabanına geri yükle",
        ));
    }
    match backups::request_restore_in_place(client, backup, &workload).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(ApiError::conflict("bu yedeğin geri yüklenecek dosyası yok")),
        Err(error) if error.is_unique_violation() => {
            Err(ApiError::conflict("bir geri yükleme zaten sürüyor"))
        }
        Err(error) => Err(error.into()),
    }
}

async fn in_place(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, backup)): Path<(String, i64)>,
    Form(form): Form<ToolForm>,
) -> Response {
    let path = format!("/workloads/{id}/backups/{backup}/inplace");
    let confirm = Confirm::Typed(&form.confirm);
    if let Err(response) = allowed(&admin, &me, &id, confirm, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        restore_here(&client, &id, backup).await.map(|()| "backup_restored")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// Behind the login every change carries the CSRF token. An upload cannot be read whole to find
/// it, so it must be the first part of the form: only the head of the body is held, then handed
/// on with the rest.
pub(super) async fn upload_csrf(body: Body, csrf: &str) -> Option<Body> {
    const HEAD: usize = 1024;
    let mut rest = body.into_data_stream();
    let mut head = Vec::new();
    while head.len() < HEAD {
        let Some(chunk) = rest.next().await else { break };
        head.extend_from_slice(&chunk.ok()?);
    }
    let first = &head[..head.len().min(HEAD)];
    let mark = b"name=\"csrf\"\r\n\r\n";
    let from = first.windows(mark.len()).position(|window| window == mark)? + mark.len();
    let value = first[from..].split(|byte| *byte == b'\r').next()?;
    // It is the first field: no other name comes before it.
    if first[..from].windows(6).filter(|window| *window == b"name=\"").count() != 1
        || !session::csrf_matches(csrf, value)
    {
        return None;
    }
    let head = stream::once(async move { Ok(axum::body::Bytes::from(head)) });
    Some(Body::from_stream(head.chain(rest)))
}

/// Removes the file unless it was renamed away, whatever way the upload ends (a closed
/// connection included).
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cannot remove {}: {error}", self.0.display());
        }
    }
}

/// Free bytes of the disk of `dir`; `None` when `df` cannot say.
async fn free_bytes(dir: &FsPath) -> Option<u64> {
    let out = tokio::process::Command::new("df").arg("-Pk").arg(dir).output().await.ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let free: u64 = text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(free.saturating_mul(1024))
}

struct Upload {
    /// `None`: into this database.
    new: Option<String>,
}

async fn upload(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let path = format!("/workloads/{id}/backups/upload");
    if let Err(response) = allowed(&admin, &me, &id, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = take(&admin, &me, &id, &headers, &mut form).await;
    if outcome.is_err() {
        // A browser shows the answer only when its file was read to the end.
        let mut left = admin.database.upload_max_bytes;
        'drain: while let Ok(Some(mut field)) = form.next_field().await {
            while let Ok(Some(chunk)) = field.chunk().await {
                left = left.saturating_sub(chunk.len() as u64);
                if left == 0 {
                    break 'drain;
                }
            }
        }
    }
    finish(&admin, &me, &id, &path, outcome).await
}

async fn take(
    admin: &Admin,
    me: &Signed,
    id: &str,
    headers: &HeaderMap,
    form: &mut Multipart,
) -> Result<&'static str, ApiError> {
    let broken = |_| ApiError::bad_request("yükleme yarıda kesildi");
    let dir = directory(admin)?;
    let client = admin.app.pool.get().await?;
    let (workload, database) = database(&client, id).await?;
    let _one = ONE_UPLOAD
        .try_acquire()
        .map_err(|_| ApiError::conflict("başka bir yükleme sürüyor: bitince dene"))?;

    // The form's fields come before the file, so everything is checked before a byte is stored.
    let (mut target, mut name, mut confirm) = (String::new(), String::new(), String::new());
    let file: Field = loop {
        let Some(field) = form.next_field().await.map_err(broken)? else {
            return Err(ApiError::bad_request("dosya seçilmedi"));
        };
        let slot = match field.name() {
            Some("file") => break field,
            Some("target") => &mut target,
            Some("name") => &mut name,
            Some("confirm") => &mut confirm,
            _ => continue,
        };
        let mut field = field;
        let mut value = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(broken)? {
            if value.len() + chunk.len() > FIELD_MAX {
                return Err(ApiError::bad_request("form alanı çok uzun"));
            }
            value.extend_from_slice(&chunk);
        }
        *slot = String::from_utf8_lossy(&value).trim().to_owned();
    };
    let upload = match target.as_str() {
        "new" => {
            if !valid_workload_id(&name) || store::get_workload(&client, &name).await?.is_some() {
                return Err(ApiError::bad_request(
                    "yeni veritabanı adı küçük harf, rakam ve tire olmalı ve kullanılmıyor olmalı",
                ));
            }
            Upload { new: Some(name) }
        }
        "same" => {
            if confirm != id {
                return Err(ApiError::bad_request(format!(
                    "onay eksik: bu veritabanının üstüne yüklemek için ({id}) aynen yaz"
                )));
            }
            running(&workload)?;
            Upload { new: None }
        }
        _ => return Err(ApiError::bad_request("nereye yükleneceğini seç")),
    };

    let max = admin.database.upload_max_bytes;
    let too_big = || {
        ApiError::bad_request(format!(
            "dosya çok büyük: sınır {} MB (ENGINE_DATABASE_UPLOAD_MAX_MB)",
            max >> 20
        ))
    };
    let announced: u64 = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .unwrap_or(max);
    // The form around the file is small.
    if announced > max.saturating_add(64 * 1024) {
        return Err(too_big());
    }
    let floor = admin.database.min_free_bytes;
    if free_bytes(dir).await.is_none_or(|free| free < floor.saturating_add(announced.min(max))) {
        return Err(ApiError::conflict("yedek diskinde yeterli boş yer yok"));
    }

    remove_leftovers(dir).await;
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(ApiError::internal)?;
    let random: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let temporary = Temporary(dir.join(format!("upload-{random}.partial")));
    let mut options = tokio::fs::OpenOptions::new();
    let mut out = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary.0)
        .await
        .map_err(ApiError::internal)?;

    let mut file = file;
    let mut looked = 0;
    let (mut size, mut digest, mut head) = (0u64, Sha256::new(), Vec::new());
    while let Some(chunk) = file.chunk().await.map_err(broken)? {
        size += chunk.len() as u64;
        if size > max {
            return Err(too_big());
        }
        // Others write to the same disk meanwhile.
        if size - looked >= DISK_EVERY {
            looked = size;
            if free_bytes(dir).await.is_none_or(|free| free < floor) {
                return Err(ApiError::conflict("yedek diskinde yer kalmadı"));
            }
        }
        if head.len() < 16 {
            head.extend_from_slice(&chunk[..chunk.len().min(16 - head.len())]);
        }
        digest.update(&chunk);
        out.write_all(&chunk).await.map_err(ApiError::internal)?;
    }
    check_format(database.engine, &head).map_err(ApiError::bad_request)?;
    out.sync_all().await.map_err(ApiError::internal)?;
    drop(out);

    let backup = backups::next_id(&client).await?;
    let stored = backups::file(dir, id, &workload.uid, Some(database.engine), backup)
        .ok_or_else(|| ApiError::bad_request("geçersiz kimlik"))?;
    let folder = stored.parent().unwrap_or(dir);
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(folder).await.map_err(ApiError::internal)?;
    tokio::fs::rename(&temporary.0, &stored).await.map_err(ApiError::internal)?;
    let sha256: String = digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    let bytes = i64::try_from(size).map_err(ApiError::internal)?;
    // Removed again unless its row is written.
    let unrecorded = Temporary(stored);
    if !backups::record_upload(&client, backup, &workload, bytes, &sha256).await? {
        return Err(ApiError::conflict("veritabanı yükleme sırasında silindi"));
    }
    std::mem::forget(unrecorded);
    match upload.new {
        Some(name) => {
            drop(client);
            let _ = crate::backups::restore(
                State(admin.app.clone()),
                Extension(me.actor.clone()),
                None,
                Path((id.to_owned(), backup)),
                Json(RestoreBody { id: name }),
            )
            .await?;
        }
        None => restore_here(&client, id, backup).await?,
    }
    Ok("backup_uploaded")
}

/// Files of uploads a stopped API left behind. Only one upload runs at a time.
async fn remove_leftovers(dir: &FsPath) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("upload-") && name.ends_with(".partial") {
            drop(Temporary(entry.path()));
        }
    }
}

/// What is wrong with this workload's scheduled backup, for its tab.
pub(super) async fn problem(
    client: &Client,
    id: &str,
) -> Result<Option<backups::Problem>, Response> {
    let found = backups::problems(client).await.map_err(failed)?;
    Ok(found.into_iter().find(|problem| problem.workload == id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_file_is_refused_by_its_first_bytes() {
        use DatabaseEngine::*;
        for (engine, head) in [
            (Postgres, &b"PGDMP\x01"[..]),
            (Postgres, b"--\n-- PostgreSQL"),
            (Mysql, b"-- MySQL dump"),
            (Mariadb, b"/*M!999999"),
            (Mongodb, &[0x6d, 0xe2, 0x99, 0x81]),
            (Redis, b"REDIS0012"),
            (Valkey, b"VALKEY080"),
            (Mysql, &[0x1f, 0x8b, 8]),
        ] {
            assert!(check_format(engine, head).is_ok(), "{engine:?}");
        }
        for engine in DatabaseEngine::ALL {
            for head in [&b""[..], b"PK\x03\x04zip", b"<html>"] {
                assert!(check_format(engine, head).is_err(), "{engine:?} {head:?}");
            }
        }
        assert!(check_format(Redis, b"PGDMP").is_err());
    }

    #[test]
    fn a_download_is_named_after_its_content() {
        assert_eq!(extension("postgres", b"PGDMP"), "dump");
        assert_eq!(extension("postgres", b"--"), "sql");
        assert_eq!(extension("mysql", &[0x1f, 0x8b]), "sql.gz");
        assert_eq!(extension("volumes", &[0x1f, 0x8b]), "tar.gz");
    }

    #[tokio::test]
    async fn an_upload_passes_only_with_the_token_as_its_first_field() {
        let token = "0123456789abcdef";
        let part = |name: &str, value: &str| {
            format!("--x\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
        };
        let good = part("csrf", token) + &part("file", &"a".repeat(5000)) + "--x--\r\n";
        let passed = upload_csrf(Body::from(good.clone()), token).await.unwrap();
        let bytes = axum::body::to_bytes(passed, usize::MAX).await.unwrap();
        assert_eq!(bytes, good.as_bytes(), "the body arrives unchanged");
        for bad in [
            part("csrf", "wrong") + "--x--\r\n",
            part("target", "new") + &part("csrf", token),
            part("file", &"a".repeat(2000)) + &part("csrf", token),
            "csrf=x".to_owned(),
        ] {
            assert!(upload_csrf(Body::from(bad.clone()), token).await.is_none(), "{bad:.60}");
        }
    }
}
