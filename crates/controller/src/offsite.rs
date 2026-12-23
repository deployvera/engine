// SPDX-License-Identifier: FSL-1.1-ALv2
//! Copies of backups in an S3-compatible bucket (docs/databases.md, "Copies in a bucket"). A task
//! of its own with its own database connection and one transfer at a time, so neither a deploy nor
//! the next backup ever waits for the network. A file is encrypted while it is read and sent in
//! parts of [`PART`]; memory does not grow with it.

use crate::backups::{blocking, create, too_full, while_there_is_room};
use crate::config::Policy;
use builder::s3::Bucket;
use contract::model::{DatabaseEngine, Spec};
use contract::offsite::{self, OFFSITE_CHANNEL, Target};
use contract::sealed_file::{self, Opener, Sealer};
use contract::{backups, secret};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_postgres::{Client, Row};

const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Also how often old copies are looked for.
const IDLE_TICK: Duration = Duration::from_secs(3600);
/// Tries of one copy, about a day with [`backoff_minutes`]; then it is given up.
const MAX_ATTEMPTS: i32 = 10;
const MAX_BACKOFF_MINUTES: i32 = 360;
/// What is sent in one request, and with [`MAX_PARTS`] the limit of a file. The S3 limits are
/// 10,000 parts of 5 MiB or more.
const PART: u64 = 8 << 20;
const MAX_PARTS: u64 = 10_000;

const GONE: &str = "Yedeğin dosyası bu sunucuda yok.";
const DAMAGED: &str =
    "Yedeğin dosyası kaydedilen haliyle aynı değil, bozulmuş olabilir. Yeni bir yedek al.";
const NO_KEY: &str =
    "Sunucuda gizli anahtar dosyası (ENGINE_SECRET_KEY_FILE) tanımlı değil ya da değişmiş.";
const NO_TARGET: &str = "Yedek hedefi tanımlı değil. Önce Ayarlar, Yedek hedefi sayfasını doldur.";
const OTHER_PLACE: &str =
    "Kopya başka bir kovada. O kovayı yeniden Yedek hedefi olarak kaydedersen erişilir.";

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// Why a transfer ended, and whether trying again can help.
struct Failure {
    reason: String,
    for_good: bool,
}

impl Failure {
    fn for_good(reason: impl Into<String>) -> Self {
        Self { reason: reason.into(), for_good: true }
    }
}

impl<T: std::fmt::Display> From<T> for Failure {
    fn from(error: T) -> Self {
        Self { reason: error.to_string(), for_good: false }
    }
}

/// Never ends; a lost connection is opened again.
pub async fn run(database_url: &str, policy: &Policy) {
    loop {
        if let Err(error) = session(database_url, policy).await {
            eprintln!("copying backups stopped: {error}");
        }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

async fn session(url: &str, policy: &Policy) -> Result<(), String> {
    let (client, mut notified) = contract::listen(url).await?;
    contract::check(&client).await?;
    client.batch_execute(&format!("LISTEN {OFFSITE_CHANNEL}")).await.map_err(text)?;
    recover(&client, policy).await?;
    loop {
        if step(&client, policy).await? {
            continue;
        }
        let wait = until_next(&client).await?;
        tokio::select! {
            woken = notified.recv() => {
                if woken.is_none() {
                    return Err("database connection closed".into());
                }
            }
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// An upload a stopped controller left open starts again; its parts are removed first. What it was
/// fetching is readable, so it goes now and not with the next fetch.
pub async fn recover(client: &Client, policy: &Policy) -> Result<(), String> {
    if let Some(dir) = policy.backup_dir.as_deref() {
        sweep(dir, FETCH).await;
    }
    let sql = "UPDATE engine.backup_copies SET status = 'waiting', next_at = now()
               WHERE status = 'uploading'";
    client.execute(sql, &[]).await.map_err(text).map(|_| ())
}

async fn until_next(client: &Client) -> Result<Duration, String> {
    let sql = "SELECT extract(epoch FROM min(c.next_at) - now())::float8
               FROM engine.backup_copies c, engine.backup_target p
               WHERE c.status = 'waiting'
                  OR (c.status = 'deleting' AND c.place = p.endpoint || '/' || p.bucket)";
    let seconds: Option<f64> = client.query_one(sql, &[]).await.map_err(text)?.get(0);
    // Not below a second: what is due but cannot be done must not spin.
    Ok(seconds.map_or(IDLE_TICK, |s| Duration::from_secs_f64(s.max(1.0)).min(IDLE_TICK)))
}

/// Does one thing: a file somebody waits for, a removal, or an upload. `false`: nothing is due.
pub async fn step(client: &Client, policy: &Policy) -> Result<bool, String> {
    if let Some(copy) = next(client, "c.fetch_at IS NOT NULL", "c.fetch_at").await? {
        let done = bring_back(client, policy, &copy, FETCH).await.err();
        if let Some(reason) = &done {
            eprintln!("fetching backup {} failed: {reason}", copy.id);
        }
        let sql = "UPDATE engine.backup_copies SET fetch_at = NULL, fetch_error = $2
                   WHERE backup_id = $1";
        client.execute(sql, &[&copy.id, &done]).await.map_err(text)?;
        return Ok(true);
    }
    let Some(target) = offsite::shown(client).await.map_err(text)? else { return Ok(false) };
    expire(client, &target).await?;
    let due = "c.status = 'deleting' AND c.next_at <= now()
               AND c.place = (SELECT endpoint || '/' || bucket FROM engine.backup_target)";
    if let Some(copy) = next(client, due, "c.next_at").await? {
        let done = remove(client, policy, &copy).await;
        settle(client, &copy, done, "deleting", "deleted").await?;
        return Ok(true);
    }
    let due = "c.status = 'waiting' AND c.next_at <= now()";
    if let Some(copy) = next(client, due, "c.attempts, c.backup_id").await? {
        let done = upload(client, policy, &copy).await;
        settle(client, &copy, done, "waiting", "copied").await?;
        return Ok(true);
    }
    Ok(false)
}

/// Copies past their days, but never the newest one of a workload nor one a restore needs.
async fn expire(client: &Client, target: &Target) -> Result<(), String> {
    if target.keep_days == 0 {
        return Ok(());
    }
    let sql = "UPDATE engine.backup_copies c
               SET status = 'deleting', attempts = 0, next_at = now(), error = NULL
               FROM engine.database_backups b
               WHERE b.id = c.backup_id AND c.status = 'copied' AND c.place = $1
                 AND c.fetch_at IS NULL AND b.requested_at < now() - make_interval(days => $2)
                 AND EXISTS (SELECT 1 FROM engine.backup_copies n
                             JOIN engine.database_backups nb ON nb.id = n.backup_id
                             WHERE nb.workload_uid = b.workload_uid AND nb.id > b.id
                               AND n.status = 'copied' AND n.place = $1)
                 AND NOT EXISTS (SELECT 1 FROM engine.database_restores r
                                 WHERE r.backup_id = b.id AND r.status IN ('queued', 'running'))";
    let gone = client.execute(sql, &[&target.place(), &target.keep_days]).await.map_err(text)?;
    if gone > 0 {
        println!("{gone} copies of backups are past their {} days", target.keep_days);
    }
    Ok(())
}

// --- records --------------------------------------------------------------------------------

struct Copy {
    id: i64,
    /// `<workload>-<uid>/<id>.<extension>`, here below the backup directory.
    name: PathBuf,
    workload: String,
    uid: String,
    engine: Option<(DatabaseEngine, String)>,
    created: String,
    bytes: i64,
    sha256: String,
    items: i64,
    place: Option<String>,
    object: Option<String>,
    upload_place: Option<String>,
    upload_object: Option<String>,
    upload_id: Option<String>,
}

const COPY: &str = "SELECT b.id, b.workload_id, b.workload_uid::text, b.spec, b.bytes, b.sha256,
        coalesce(b.items, 0),
        to_char(b.requested_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
        c.place, c.object, c.upload_place, c.upload_object, c.upload_id
    FROM engine.backup_copies c JOIN engine.database_backups b ON b.id = c.backup_id";

fn copy(row: &Row) -> Result<Copy, String> {
    let spec: Spec = serde_json::from_value(row.get(3)).map_err(text)?;
    let (id, workload, uid): (i64, String, String) = (row.get(0), row.get(1), row.get(2));
    let engine = spec.database.map(|database| (database.engine, database.version));
    let of = engine.as_ref().map(|(engine, _)| *engine);
    let name = backups::file(Path::new(""), &workload, &uid, of, id)
        .ok_or("the workload id cannot be a directory name")?;
    Ok(Copy {
        id,
        name,
        workload,
        uid,
        engine,
        created: row.get(7),
        bytes: row.get(4),
        sha256: row.get(5),
        items: row.get(6),
        place: row.get(8),
        object: row.get(9),
        upload_place: row.get(10),
        upload_object: row.get(11),
        upload_id: row.get(12),
    })
}

/// `due` and `order` are SQL of this file.
async fn next(
    client: &Client,
    due: &'static str,
    order: &'static str,
) -> Result<Option<Copy>, String> {
    let sql = format!("{COPY} WHERE {due} ORDER BY {order} LIMIT 1");
    client.query_opt(&sql, &[]).await.map_err(text)?.as_ref().map(copy).transpose()
}

fn backoff_minutes(attempts: i32) -> i32 {
    2_i32.saturating_pow(attempts.clamp(1, 30).unsigned_abs()).min(MAX_BACKOFF_MINUTES)
}

/// Records how a try ended: `good`, `again` with a later time, or given up (uploads only).
async fn settle(
    client: &Client,
    copy: &Copy,
    done: Result<Option<u64>, Failure>,
    again: &str,
    good: &str,
) -> Result<(), String> {
    let failure = match done {
        Ok(size) => {
            let size = size.and_then(|size| i64::try_from(size).ok());
            // When the target was set back to where a good copy is while this one was made, that
            // one stays the known one.
            let sql = "UPDATE engine.backup_copies c SET status = $2, attempts = 0, error = NULL,
                           failed_at = NULL, upload_id = NULL, upload_place = NULL,
                           upload_object = NULL,
                           bytes = CASE WHEN k.kept THEN bytes ELSE coalesce($3, bytes) END,
                           copied_at = CASE WHEN $2 = 'copied' AND NOT k.kept THEN now()
                                            ELSE copied_at END,
                           place = CASE WHEN $2 = 'deleted' THEN NULL WHEN k.kept THEN place
                                        ELSE upload_place END,
                           object = CASE WHEN $2 = 'deleted' THEN NULL WHEN k.kept THEN object
                                         ELSE upload_object END
                       FROM (SELECT EXISTS (
                                 SELECT 1 FROM engine.backup_copies o, engine.backup_target p
                                 WHERE o.backup_id = $1
                                   AND o.place = p.endpoint || '/' || p.bucket) AS kept) k
                       WHERE c.backup_id = $1";
            client.execute(sql, &[&copy.id, &good, &size]).await.map_err(text)?;
            return Ok(());
        }
        Err(failure) => failure,
    };
    eprintln!("the copy of backup {} of {} failed: {}", copy.id, copy.workload, failure.reason);
    let sql = "SELECT attempts + 1 FROM engine.backup_copies WHERE backup_id = $1";
    let Some(row) = client.query_opt(sql, &[&copy.id]).await.map_err(text)? else {
        return Ok(());
    };
    let attempts: i32 = row.get(0);
    let over = good == "copied" && (failure.for_good || attempts >= MAX_ATTEMPTS);
    let status = if over { "failed" } else { again };
    let sql = "UPDATE engine.backup_copies SET status = $2, attempts = $3, error = $4,
                   failed_at = now(), next_at = now() + make_interval(mins => $5)
               WHERE backup_id = $1";
    let wait = backoff_minutes(attempts);
    client
        .execute(sql, &[&copy.id, &status, &attempts, &failure.reason, &wait])
        .await
        .map_err(text)?;
    Ok(())
}

async fn bucket(client: &Client, policy: &Policy) -> Result<(Target, Bucket), String> {
    let target = offsite::target(client)
        .await
        .map_err(|error| match error {
            // Never the text of the error itself: it is about a secret.
            contract::store::Error::Data(_) => NO_KEY.to_owned(),
            other => other.to_string(),
        })?
        .ok_or(NO_TARGET)?;
    let bucket = Bucket::new(target.clone(), policy.offsite_allow_private).map_err(text)?;
    Ok((target, bucket))
}

/// The object of a finished copy, if it is in the bucket of `target`: the same name in another
/// bucket is somebody else's.
fn object_in<'a>(copy: &'a Copy, target: &Target) -> Result<&'a str, String> {
    if copy.place.as_deref() != Some(&target.place()) {
        return Err(OTHER_PLACE.into());
    }
    Ok(copy.object.as_deref().ok_or(NO_TARGET)?)
}

/// The most a transfer of `bytes` may take: half an hour and a second for each MiB. A line that
/// trickles would otherwise hold the queue forever.
fn deadline(bytes: u64) -> Duration {
    Duration::from_secs(1800 + (bytes >> 20))
}

async fn within<T, E: From<String>>(
    limit: Duration,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(E::from("Aktarım çok yavaş ilerledi ve durduruldu.".to_owned())))
}

fn manifest(object: &str) -> String {
    format!("{object}.json")
}

// --- to the bucket --------------------------------------------------------------------------

/// Counts and hashes what is read from a file.
struct Hashed {
    file: std::fs::File,
    digest: Sha256,
    bytes: u64,
}

impl Read for Hashed {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read(into)?;
        self.digest.update(&into[..read]);
        self.bytes += read as u64;
        Ok(read)
    }
}

fn hex(digest: Sha256) -> String {
    digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The next `part` bytes of the encrypted file, off the controller's only thread.
async fn read_part(
    mut from: Sealer<Hashed>,
    part: u64,
) -> Result<(Sealer<Hashed>, Vec<u8>), String> {
    blocking(move || {
        let mut out = Vec::with_capacity(usize::try_from(part).map_err(text)?);
        from.by_ref().take(part).read_to_end(&mut out).map_err(text)?;
        Ok((from, out))
    })
    .await
}

/// Whether the whole file was read and is the one that was recorded.
fn same(from: Sealer<Hashed>, copy: &Copy) -> Result<(), Failure> {
    let Hashed { digest, bytes, .. } = from.into_inner();
    if i64::try_from(bytes) != Ok(copy.bytes) || hex(digest) != copy.sha256 {
        return Err(Failure::for_good(DAMAGED));
    }
    Ok(())
}

async fn upload(client: &Client, policy: &Policy, copy: &Copy) -> Result<Option<u64>, Failure> {
    let (target, bucket) = bucket(client, policy).await?;
    let name = copy.name.to_str().ok_or("the file name is not text")?;
    // What an interrupted try left there. In another bucket it stays (its lifecycle rule).
    if let (Some(upload), Some(left)) = (&copy.upload_id, &copy.upload_object)
        && copy.upload_place.as_deref() == Some(&target.place())
    {
        bucket.abort_upload(left, upload).await?;
    }
    // The random part keeps a new backup from replacing an older copy: after the engine's database
    // was restored from a dump, or cloned, the numbers of backups start again. Another try of the
    // same copy keeps its name, so nothing is left behind.
    let sql = "UPDATE engine.backup_copies SET status = 'uploading', upload_id = NULL,
                   upload_place = $2,
                   upload_object = CASE
                       WHEN upload_place = $2 AND starts_with(upload_object, $3)
                       THEN upload_object
                       ELSE $3 || replace(gen_random_uuid()::text, '-', '') || '.enc' END
               WHERE backup_id = $1 AND status = 'waiting' RETURNING upload_object";
    let start = target.object(&format!("{name}."));
    let claimed = client.query_opt(sql, &[&copy.id, &target.place(), &start]).await?;
    let object: String = claimed.ok_or("Kopyadan vazgeçildi.")?.get(0);
    let dir = policy.backup_dir.as_deref().ok_or_else(|| Failure::for_good(GONE))?;
    let path = dir.join(&copy.name);
    let from = blocking(move || {
        let file = std::fs::File::open(path).map_err(text)?;
        Ok(Hashed { file, digest: Sha256::new(), bytes: 0 })
    })
    .await
    .map_err(|_| Failure::for_good(GONE))?;
    let sealer = Sealer::new(from).map_err(|_| NO_KEY)?;
    let size = sealed_file::sealed_size(u64::try_from(copy.bytes)?);
    if size <= PART {
        // One byte more than expected shows a file that grew.
        let (sealer, body) = read_part(sealer, PART + 1).await?;
        same(sealer, copy)?;
        bucket.put(&object, body.into()).await?;
    } else {
        in_parts(client, &bucket, copy, &object, sealer, size).await?;
    }
    bucket.put(&manifest(&object), describe(copy, &object, size).into()).await?;
    Ok(Some(size))
}

async fn in_parts(
    client: &Client,
    bucket: &Bucket,
    copy: &Copy,
    object: &str,
    mut sealer: Sealer<Hashed>,
    size: u64,
) -> Result<(), Failure> {
    let part = if size <= PART * MAX_PARTS { PART } else { 2 * PART };
    if size > part * MAX_PARTS {
        let most = (part * MAX_PARTS) >> 30;
        return Err(Failure::for_good(format!(
            "Yedek çok büyük: bir kopya en fazla {most} GB olabilir."
        )));
    }
    let upload = bucket.start_upload(object).await?;
    let sent = within(deadline(size), async {
        // Recorded before the first part, so a killed controller can still abort it.
        let sql = "UPDATE engine.backup_copies SET upload_id = $2 WHERE backup_id = $1";
        client.execute(sql, &[&copy.id, &upload]).await?;
        let mut etags = Vec::new();
        for number in 1.. {
            let (rest, body) = read_part(sealer, part).await?;
            sealer = rest;
            if body.is_empty() {
                break;
            }
            if number > MAX_PARTS {
                return Err(Failure::for_good(DAMAGED));
            }
            let number = usize::try_from(number)?;
            etags.push(bucket.upload_part(object, &upload, number, body.into()).await?);
        }
        same(sealer, copy)?;
        Ok(bucket.finish_upload(object, &upload, &etags).await?)
    })
    .await;
    if sent.is_err() {
        match bucket.abort_upload(object, &upload).await {
            Ok(()) => {
                let sql = "UPDATE engine.backup_copies SET upload_id = NULL WHERE backup_id = $1";
                client.execute(sql, &[&copy.id]).await?;
            }
            // Its id stays recorded; the next try begins with it.
            Err(error) => eprintln!("cannot abort the upload of backup {}: {error}", copy.id),
        }
    }
    sent
}

/// What a person needs to find and use the object without this server. No secret, no address of a
/// customer.
fn describe(copy: &Copy, object: &str, size: u64) -> Vec<u8> {
    let (engine, version) = match &copy.engine {
        Some((engine, version)) => (serde_json::json!(engine), Some(version)),
        None => (serde_json::json!("volumes"), None),
    };
    let manifest = serde_json::json!({
        "format": "engine-backup-1",
        "object": object,
        "object_bytes": size,
        "backup": copy.id,
        "workload": copy.workload,
        "workload_uid": copy.uid,
        "engine": engine,
        "version": version,
        "created_at": copy.created,
        "file": copy.name.file_name().and_then(|name| name.to_str()),
        "bytes": copy.bytes,
        "sha256": copy.sha256,
        "items": copy.items,
        "key_id": secret::key_id(),
    });
    format!("{manifest:#}\n").into_bytes()
}

async fn remove(client: &Client, policy: &Policy, copy: &Copy) -> Result<Option<u64>, Failure> {
    let (target, bucket) = bucket(client, policy).await?;
    let object = object_in(copy, &target)?;
    bucket.delete(object).await?;
    bucket.delete(&manifest(object)).await?;
    Ok(None)
}

// --- and back -------------------------------------------------------------------------------

/// Fetches the file of a backup that a restore needs, unless it is here.
pub async fn ensure_file(
    client: &Client,
    policy: &Policy,
    backup: i64,
    restore: i64,
) -> Result<(), String> {
    let sql = format!("{COPY} WHERE b.id = $1 AND c.status = 'copied'");
    let Some(row) = client.query_opt(&sql, &[&backup]).await.map_err(text)? else {
        // No copy: a missing file is reported by the restore itself.
        return Ok(());
    };
    bring_back(client, policy, &copy(&row)?, &format!("{RESTORE}{restore}")).await
}

/// In the name of a file that arrives because somebody asked for it.
const FETCH: &str = "fetch";
/// In the name of a file that arrives for a restore.
pub(crate) const RESTORE: &str = "restore-";

async fn bring_back(
    client: &Client,
    policy: &Policy,
    copy: &Copy,
    purpose: &str,
) -> Result<(), String> {
    let dir = policy.backup_dir.as_deref().ok_or("ENGINE_DATABASE_BACKUP_DIR is not set")?;
    let file = dir.join(&copy.name);
    if !tokio::fs::try_exists(&file).await.map_err(text)? {
        let (target, bucket) = bucket(client, policy).await?;
        let object = object_in(copy, &target)?;
        let min = policy.min_free_bytes;
        let needed = min + u64::try_from(copy.bytes).map_err(text)?;
        if min > 0 && too_full(dir, needed).await.is_some() {
            return Err(
                "Yedek diskinde bu dosya için yeterli boş yer yok. Yer aç, tekrar dene.".into()
            );
        }
        // Two fetches of one backup have files of their own; the last rename wins, with the same
        // contents.
        let partial = file.with_file_name(format!("{}.{purpose}", copy.id));
        let arrived = arrive(&bucket, object, copy, &partial, &file);
        let arrived = within(deadline(copy.bytes.unsigned_abs()), arrived);
        if let Err(reason) = while_there_is_room(dir, min, arrived).await {
            if let Err(error) = tokio::fs::remove_file(&partial).await
                && error.kind() != io::ErrorKind::NotFound
            {
                eprintln!("cannot remove {}: {error}", partial.display());
            }
            return Err(format!("Uzaktaki kopya indirilemedi. {reason}"));
        }
    }
    let sql = "UPDATE engine.database_backups SET removed_at = NULL WHERE id = $1";
    client.execute(sql, &[&copy.id]).await.map_err(text).map(|_| ())
}

/// [`Opener`]'s errors for the operator.
fn unreadable(error: String) -> String {
    if error.contains("another key") {
        return "Bu kopya başka bir şifreleme anahtarıyla yapılmış. O anahtar dosyası olmadan \
                açılamaz."
            .into();
    }
    "Kovadaki dosya bozuk ya da eksik.".into()
}

async fn arrive(
    bucket: &Bucket,
    object: &str,
    copy: &Copy,
    partial: &Path,
    file: &Path,
) -> Result<(), String> {
    const OTHER: &str = "Kovadaki dosya bu yedekle aynı değil ya da eksik.";
    let to = partial.to_owned();
    let mut output = blocking(move || {
        // Left by a controller that was killed in the middle.
        match std::fs::remove_file(&to) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(text(error)),
            _ => {}
        }
        create(&to)
    })
    .await?;
    let mut download = bucket.get(object).await.map_err(text)?;
    let mut opener = Opener::new().map_err(|_| NO_KEY)?;
    let (mut digest, mut written) = (Sha256::new(), 0);
    loop {
        // About a chunk at a time, so that few pieces cross threads.
        let (mut sealed, mut end) = (Vec::new(), false);
        while sealed.len() < 1 << 20 && !end {
            match download.next().await.map_err(text)? {
                Some(piece) => sealed.extend_from_slice(&piece),
                None => end = true,
            }
        }
        (output, digest, opener, written) = blocking(move || {
            let mut plain = Vec::new();
            opener.push(&sealed, &mut plain).map_err(unreadable)?;
            digest.update(&plain);
            output.write_all(&plain).map_err(text)?;
            Ok((output, digest, opener, written + plain.len() as u64))
        })
        .await?;
        if written > copy.bytes.unsigned_abs() {
            return Err(OTHER.into());
        }
        if end {
            break;
        }
    }
    let (from, to) = (partial.to_owned(), file.to_owned());
    let (bytes, sha256) = (copy.bytes, copy.sha256.clone());
    blocking(move || {
        let mut plain = Vec::new();
        opener.finish(&mut plain).map_err(unreadable)?;
        digest.update(&plain);
        output.write_all(&plain).map_err(text)?;
        let size = written + plain.len() as u64;
        if i64::try_from(size) != Ok(bytes) || hex(digest) != sha256 {
            return Err(OTHER.into());
        }
        output.sync_all().map_err(text)?;
        std::fs::rename(&from, &to).map_err(text)?;
        let folder = to.parent().ok_or("no directory")?;
        std::fs::File::open(folder).and_then(|dir| dir.sync_all()).map_err(text)
    })
    .await
}

/// Removes files that were arriving when the controller stopped, of one `kind` ([`FETCH`] or
/// [`RESTORE`]). Before anything of that kind arrives.
pub(crate) async fn sweep(dir: &Path, kind: &'static str) {
    let dir = dir.to_owned();
    let swept = blocking(move || {
        let folders = match std::fs::read_dir(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            folders => folders.map_err(text)?,
        };
        for folder in folders.flatten().filter(|entry| entry.path().is_dir()) {
            for file in std::fs::read_dir(folder.path()).map_err(text)?.flatten() {
                let name = file.file_name();
                let after = name.to_str().and_then(|name| name.split_once('.'));
                if after.is_some_and(|(_, after)| after.starts_with(kind)) {
                    std::fs::remove_file(file.path()).map_err(text)?;
                }
            }
        }
        Ok(())
    });
    if let Err(error) = swept.await {
        eprintln!("cannot clean up the backup directory: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tries_get_further_apart_and_end_after_about_a_day() {
        let waits: Vec<i32> = (1..MAX_ATTEMPTS).map(backoff_minutes).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 64, 128, 256, 360]);
        assert_eq!(backoff_minutes(i32::MAX), 360);
    }

    #[tokio::test]
    async fn a_transfer_that_never_ends_is_stopped_and_a_large_one_has_longer() {
        assert_eq!(deadline(5).as_secs(), 1800);
        assert_eq!(deadline(100 << 30).as_secs(), 1800 + 102_400);
        let stuck = within(Duration::from_millis(5), std::future::pending::<Result<(), String>>());
        assert!(stuck.await.unwrap_err().contains("çok yavaş"));
    }

    #[test]
    fn an_object_is_only_named_for_the_bucket_it_was_put_in() {
        let target = |bucket: &str| Target {
            endpoint: "https://s3.example.com".into(),
            region: "auto".into(),
            bucket: bucket.into(),
            prefix: String::new(),
            access_key: String::new(),
            secret_key: String::new(),
            keep_days: 0,
        };
        let copy = Copy {
            id: 1,
            name: "db-1/1.dump".into(),
            workload: "db".into(),
            uid: "1".into(),
            engine: None,
            created: String::new(),
            bytes: 0,
            sha256: String::new(),
            items: 0,
            place: Some(target("mine").place()),
            object: Some("x".into()),
            upload_place: None,
            upload_object: None,
            upload_id: None,
        };
        assert_eq!(object_in(&copy, &target("mine")), Ok("x"));
        assert_eq!(object_in(&copy, &target("other")), Err(OTHER_PLACE.into()));
    }
}
