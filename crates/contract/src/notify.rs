// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator's notifications (contract 24): channels, what happened, and the queue. The API
//! daemon finds the events in the database and sends them; nothing on the deploy path knows about
//! this.

use crate::secret;
use crate::store::Error;
use tokio_postgres::Client;

/// Key, Turkish label, on for a new channel, and the minutes between two of one workload.
pub const EVENTS: [(&str, &str, bool, i32); 7] = [
    ("deploy_failed", "Yayın başarısız", true, 10),
    ("deploy_succeeded", "Yayın başarılı", false, 1),
    ("backup", "Yedek başarısız veya gecikti", true, 60),
    ("backup_copy", "Yedeklerin uzak kopyası alınamıyor", true, 60),
    ("task_failed", "Zamanlanmış görev başarısız", true, 60),
    ("disk_low", "Diskte yer azaldı", true, 360),
    ("unhealthy", "Yayındaki uygulama çöktü veya sağlıksız", true, 60),
];
pub const MAX_CHANNELS: i64 = 20;
/// Failures that go on until something recovers: one message, then silence (for a day at most)
/// until "düzeldi". A failed deploy is each time somebody's own action and is not among them.
const ONGOING: [&str; 5] = ["unhealthy", "backup", "backup_copy", "task_failed", "disk_low"];
/// Prefix of the event of a recovery message.
pub const RECOVERED: &str = "recovered:";
/// Deliveries tried before a message is given up (after 2, 4, 8 and 16 minutes).
const MAX_ATTEMPTS: i32 = 5;
const KEPT_DAYS: i32 = 7;
const KEPT_ROWS: i64 = 5000;

/// A channel without its secrets.
#[derive(Debug, Clone)]
pub struct Channel {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub events: Vec<String>,
    pub enabled: bool,
    pub last_sent_at: Option<String>,
    pub last_error: Option<String>,
}

/// Where a channel sends. No `Debug`: both are secrets.
pub struct Secrets {
    pub kind: String,
    /// The webhook address, or the Telegram bot token.
    pub target: String,
    /// The signing key of a webhook, the chat of Telegram.
    pub extra: String,
}

/// Something that happened. `at` is Unix time: a channel only hears of what happened after it was
/// added.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub event: &'static str,
    pub subject: String,
    pub reference: String,
    pub release: Option<i64>,
    pub at: f64,
}

/// A queued message.
#[derive(Debug, Clone)]
pub struct Due {
    pub id: i64,
    pub channel: i64,
    pub event: String,
    pub subject: String,
    pub release: Option<i64>,
    pub time: String,
    /// The workload's first host, as its readable name.
    pub host: Option<String>,
}

fn sealed_as(name: &str) -> String {
    // A workload id cannot hold a colon, so this never matches one.
    format!("notify:{name}")
}
pub(crate) const TARGET: &str = "notify.target";
pub(crate) const EXTRA: &str = "notify.extra";

/// `None` when there are [`MAX_CHANNELS`] already. A unique violation: the name is taken.
pub async fn create(
    client: &Client,
    name: &str,
    secrets: &Secrets,
    events: &[String],
) -> Result<Option<i64>, Error> {
    let owner = sealed_as(name);
    let target = secret::seal(&owner, TARGET, &secrets.target).map_err(Error::Data)?;
    let extra = secret::seal(&owner, EXTRA, &secrets.extra).map_err(Error::Data)?;
    let row = client
        .query_opt(
            "INSERT INTO engine.notify_channels (name, kind, target, extra, events)
             SELECT $1::text, $2::text, $3::text, $4::text, $5::text[]
             WHERE (SELECT count(*) FROM engine.notify_channels) < $6
             RETURNING id",
            &[&name, &secrets.kind, &target, &extra, &events, &MAX_CHANNELS],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

pub async fn list(client: &Client) -> Result<Vec<Channel>, Error> {
    let rows = client
        .query(
            "SELECT id, name, kind, events, enabled, last_error,
                    to_char(last_sent_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
             FROM engine.notify_channels ORDER BY name",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Channel {
            id: row.get(0),
            name: row.get(1),
            kind: row.get(2),
            events: row.get(3),
            enabled: row.get(4),
            last_error: row.get(5),
            last_sent_at: row.get(6),
        })
        .collect())
}

pub async fn secrets(client: &Client, id: i64) -> Result<Option<Secrets>, Error> {
    let row = client
        .query_opt(
            "SELECT name, kind, target, extra FROM engine.notify_channels WHERE id = $1",
            &[&id],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };
    let owner = sealed_as(row.get(0));
    Ok(Some(Secrets {
        kind: row.get(1),
        target: secret::open(&owner, TARGET, row.get(2)).map_err(Error::Data)?,
        extra: secret::open(&owner, EXTRA, row.get(3)).map_err(Error::Data)?,
    }))
}

/// `false`: no such channel. Turning one off drops what it had waiting.
pub async fn update(
    client: &Client,
    id: i64,
    events: &[String],
    enabled: bool,
) -> Result<bool, Error> {
    let changed = client
        .execute(
            "WITH dropped AS (
                 DELETE FROM engine.notifications
                 WHERE channel_id = $1 AND status = 'queued'
                   AND NOT ($3 AND (event = ANY($2) OR event LIKE 'recovered:%')))
             UPDATE engine.notify_channels SET events = $2, enabled = $3 WHERE id = $1",
            &[&id, &events, &enabled],
        )
        .await?;
    Ok(changed > 0)
}

pub async fn delete(client: &Client, id: i64) -> Result<bool, Error> {
    Ok(client.execute("DELETE FROM engine.notify_channels WHERE id = $1", &[&id]).await? > 0)
}

pub async fn any_enabled(client: &Client) -> Result<bool, Error> {
    let sql = "SELECT EXISTS (SELECT 1 FROM engine.notify_channels WHERE enabled)";
    Ok(client.query_one(sql, &[]).await?.get(0))
}

/// What the database says happened in the last hour. `warn_free_bytes` is the disk warning level.
/// shortcut: what happens while the API is down for over an hour is never sent.
pub async fn happened(client: &Client, warn_free_bytes: i64) -> Result<Vec<Event>, Error> {
    // One message for the server, however many workloads it is about.
    let copies = crate::offsite::failing_sql();
    let rows = client
        .query(
            &format!("SELECT CASE WHEN status = 'failed' THEN 'deploy_failed' ELSE 'deploy_succeeded' END,
                    workload_id, 'release:' || id || ':' || (status = 'failed'), id,
                    extract(epoch FROM finished_at)::float8
             FROM engine.releases
             WHERE kind = 'normal' AND status IN ('failed', 'live', 'superseded')
               AND finished_at > now() - interval '1 hour'
               AND (status = 'failed' OR source_ref IS DISTINCT FROM 'recovery')
             UNION ALL
             -- The controller queues this when a live container is gone.
             SELECT 'unhealthy', workload_id, 'recovery:' || id, id,
                    extract(epoch FROM created_at)::float8
             FROM engine.releases
             WHERE kind = 'normal' AND source_ref = 'recovery'
               AND created_at > now() - interval '1 hour'
             UNION ALL
             -- A crash loop: Docker restarts it, so no recovery release is queued.
             SELECT 'unhealthy', workload_id, 'crash:' || id, NULL,
                    extract(epoch FROM last_at)::float8
             FROM engine.workload_events
             WHERE count >= 3 AND last_at > now() - interval '1 hour'
             UNION ALL
             SELECT 'backup', workload_id, 'backup:' || id, NULL,
                    extract(epoch FROM finished_at)::float8
             FROM engine.database_backups
             WHERE status = 'failed' AND finished_at > now() - interval '1 hour'
             UNION ALL
             SELECT 'backup_copy', '', 'copy:' || backup_id, NULL,
                    extract(epoch FROM failed_at)::float8
             FROM ({copies}) f WHERE failed_at > now() - interval '1 hour'
             UNION ALL
             SELECT 'task_failed', t.workload_id, 'task:' || r.id, NULL,
                    extract(epoch FROM r.finished_at)::float8
             FROM engine.task_runs r JOIN engine.scheduled_tasks t ON t.id = r.task_id
             WHERE r.status = 'failed' AND r.finished_at > now() - interval '1 hour'
             UNION ALL
             SELECT 'disk_low', '', 'disk:' || id || ':'
                        || floor(extract(epoch FROM now()) / 21600), NULL,
                    extract(epoch FROM now())::float8
             FROM engine.nodes
             WHERE disk_free_bytes < $1 AND last_seen_at > now() - interval '10 minutes'"),
            &[&warn_free_bytes],
        )
        .await?;
    let mut events: Vec<Event> = rows
        .iter()
        .filter_map(|row| {
            let name: &str = row.get(0);
            let (event, ..) = EVENTS.iter().find(|(event, ..)| *event == name)?;
            Some(Event {
                event,
                subject: row.get(1),
                reference: row.get(2),
                release: row.get(3),
                at: row.get(4),
            })
        })
        .collect();
    let today = client
        .query_one(
            "SELECT floor(extract(epoch FROM now()) / 86400)::bigint,
                    extract(epoch FROM now())::float8",
            &[],
        )
        .await?;
    let (day, now): (i64, f64) = (today.get(0), today.get(1));
    let late = crate::backups::problems(client).await?;
    events.extend(late.into_iter().filter(|p| p.kind == "stale").map(|p| Event {
        event: "backup",
        reference: format!("overdue:{}:{day}", p.workload),
        subject: p.workload,
        release: None,
        at: now,
    }));
    Ok(events)
}

/// Queues `event` for every channel that wants it, unless the workload is muted. A repeat of the
/// same thing is ignored; another one about the same workload too soon, or while the last message
/// about an ongoing failure has not been followed by a recovery, is recorded as suppressed.
pub async fn enqueue(client: &Client, event: &Event) -> Result<(), Error> {
    if crate::model::is_preview(&event.subject) {
        return Ok(()); // code somebody is still working on: no alarm
    }
    let minutes = EVENTS.iter().find(|e| e.0 == event.event).map_or(60, |e| e.3);
    let ongoing = ONGOING.contains(&event.event);
    client
        .execute(
            "INSERT INTO engine.notifications
                 (channel_id, event, subject, ref, release_id, status)
             SELECT c.id, $1::text, $2::text, $3::text, $4::bigint,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM engine.notifications n
                        WHERE n.channel_id = c.id AND n.event = $1 AND n.subject = $2
                          AND n.status <> 'suppressed'
                          AND n.created_at > now() - make_interval(mins => $6))
                      OR ($7 AND EXISTS (
                        SELECT 1 FROM engine.notifications n
                        WHERE n.channel_id = c.id AND n.event = $1 AND n.subject = $2
                          AND n.status IN ('queued', 'sent')
                          AND n.created_at > now() - interval '24 hours'
                          AND NOT EXISTS (
                              SELECT 1 FROM engine.notifications r
                              WHERE r.channel_id = c.id AND r.ref = 'recovered:' || n.id)))
                    THEN 'suppressed' ELSE 'queued' END
             FROM engine.notify_channels c
             WHERE c.enabled AND $1 = ANY(c.events) AND c.created_at <= to_timestamp($5)
               AND NOT EXISTS (SELECT 1 FROM engine.notify_mutes m WHERE m.workload_id = $2)
             ON CONFLICT (channel_id, ref) DO NOTHING",
            &[
                &event.event,
                &event.subject,
                &event.reference,
                &event.release,
                &event.at,
                &minutes,
                &ongoing,
            ],
        )
        .await?;
    Ok(())
}

/// Queues "düzeldi" for the newest delivered failure of each workload once what failed has worked
/// again. Once per failure (the `ref` is unique), never for a muted workload.
pub async fn recover(client: &Client, warn_free_bytes: i64) -> Result<(), Error> {
    let copies = crate::offsite::failing_sql();
    client
        .execute(
            &format!(
                "INSERT INTO engine.notifications (channel_id, event, subject, ref, status)
             SELECT n.channel_id, 'recovered:' || n.event, n.subject, 'recovered:' || n.id,
                    'queued'
             FROM engine.notifications n
             JOIN engine.notify_channels c ON c.id = n.channel_id AND c.enabled
             WHERE n.status = 'sent' AND n.created_at > now() - interval '2 days'
               AND NOT EXISTS (
                   SELECT 1 FROM engine.notifications later
                   WHERE later.channel_id = n.channel_id AND later.event = n.event
                     AND later.subject = n.subject AND later.status = 'sent' AND later.id > n.id)
               AND NOT EXISTS (
                   SELECT 1 FROM engine.notify_mutes m WHERE m.workload_id = n.subject)
               AND CASE n.event
                   WHEN 'deploy_failed' THEN EXISTS (
                       SELECT 1 FROM engine.releases r
                       WHERE r.workload_id = n.subject AND r.kind = 'normal'
                         AND r.status IN ('live', 'superseded') AND r.finished_at > n.created_at)
                   WHEN 'backup' THEN EXISTS (
                       SELECT 1 FROM engine.database_backups b
                       WHERE b.workload_id = n.subject AND b.status = 'succeeded'
                         AND b.finished_at > n.created_at)
                   WHEN 'backup_copy' THEN NOT EXISTS ({copies}) AND EXISTS (
                       SELECT 1 FROM engine.backup_copies c WHERE c.copied_at > n.created_at)
                   WHEN 'task_failed' THEN EXISTS (
                       SELECT 1 FROM engine.task_runs ok
                       JOIN engine.task_runs bad ON bad.task_id = ok.task_id
                       WHERE n.ref = 'task:' || bad.id AND ok.status = 'succeeded'
                         AND ok.finished_at > n.created_at)
                   -- Ten quiet minutes, and the workload has a live release again.
                   WHEN 'unhealthy' THEN n.created_at < now() - interval '10 minutes'
                       AND EXISTS (
                           SELECT 1 FROM engine.workloads w
                           JOIN engine.releases r ON r.id = w.current_release
                           WHERE w.id = n.subject AND w.replicas > 0 AND r.status = 'live')
                       AND NOT EXISTS (
                           SELECT 1 FROM engine.releases r
                           WHERE r.workload_id = n.subject AND r.source_ref = 'recovery'
                             AND (r.created_at > now() - interval '10 minutes'
                                  OR r.status IN ('queued', 'building', 'deploying')))
                       AND NOT EXISTS (
                           SELECT 1 FROM engine.workload_events e
                           WHERE e.workload_id = n.subject
                             AND e.last_at > now() - interval '10 minutes')
                   WHEN 'disk_low' THEN EXISTS (
                           SELECT 1 FROM engine.nodes
                           WHERE last_seen_at > now() - interval '10 minutes')
                       AND NOT EXISTS (
                           SELECT 1 FROM engine.nodes
                           WHERE disk_free_bytes < $1
                             AND last_seen_at > now() - interval '10 minutes')
                   ELSE false END
             ON CONFLICT (channel_id, ref) DO NOTHING"
            ),
            &[&warn_free_bytes],
        )
        .await?;
    Ok(())
}

/// Workloads nothing is sent about.
pub async fn mutes(client: &Client) -> Result<Vec<String>, Error> {
    let sql = "SELECT workload_id FROM engine.notify_mutes ORDER BY 1";
    Ok(client.query(sql, &[]).await?.iter().map(|row| row.get(0)).collect())
}

/// Muting also drops what was waiting to be sent.
pub async fn set_mute(client: &Client, workload_id: &str, on: bool) -> Result<(), Error> {
    let sql = if on {
        "WITH dropped AS (
             DELETE FROM engine.notifications WHERE subject = $1 AND status = 'queued')
         INSERT INTO engine.notify_mutes (workload_id) VALUES ($1) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM engine.notify_mutes WHERE workload_id = $1"
    };
    client.execute(sql, &[&workload_id]).await?;
    Ok(())
}

/// Messages whose time has come, oldest first.
pub async fn due(client: &Client, limit: i64) -> Result<Vec<Due>, Error> {
    let rows = client
        .query(
            "SELECT n.id, n.channel_id, n.event, n.subject, n.release_id,
                    to_char(n.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                    w.hosts[1]
             FROM engine.notifications n LEFT JOIN engine.workloads w ON w.id = n.subject
             WHERE n.status = 'queued' AND n.next_at <= now() ORDER BY n.id LIMIT $1",
            &[&limit],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Due {
            id: row.get(0),
            channel: row.get(1),
            event: row.get(2),
            subject: row.get(3),
            release: row.get(4),
            time: row.get(5),
            host: row.get(6),
        })
        .collect())
}

/// Records a delivery. `error` must be safe to show: no address, no token.
pub async fn delivered(client: &Client, due: &Due, error: Option<&str>) -> Result<(), Error> {
    client
        .execute(
            "UPDATE engine.notifications SET attempts = attempts + 1,
                 status = CASE WHEN $2::text IS NULL THEN 'sent'
                               WHEN attempts + 1 >= $3 THEN 'failed' ELSE 'queued' END,
                 next_at = now() + make_interval(mins => (2 ^ (attempts + 1))::integer)
             WHERE id = $1",
            &[&due.id, &error, &MAX_ATTEMPTS],
        )
        .await?;
    note(client, due.channel, error).await
}

/// The channel's last outcome, shown on its page.
pub async fn note(client: &Client, channel: i64, error: Option<&str>) -> Result<(), Error> {
    client
        .execute(
            "UPDATE engine.notify_channels SET last_error = $2,
                 last_sent_at = CASE WHEN $2::text IS NULL THEN now() ELSE last_sent_at END
             WHERE id = $1",
            &[&channel, &error],
        )
        .await?;
    Ok(())
}

/// Keeps the queue small.
pub async fn trim(client: &Client) -> Result<(), Error> {
    client
        .execute(
            "DELETE FROM engine.notifications
             WHERE created_at < now() - make_interval(days => $1)
                OR id <= (SELECT max(id) FROM engine.notifications) - $2",
            &[&KEPT_DAYS, &KEPT_ROWS],
        )
        .await?;
    Ok(())
}
