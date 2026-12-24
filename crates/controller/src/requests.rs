// SPDX-License-Identifier: FSL-1.1-ALv2
//! Answers what the API asks (`contract::requests`): the parts of a Compose stack and their
//! restarts, what a volume holds, whether a registry login works. Its own database connection, no
//! timer beyond a slow safety tick. Every row is checked again here: a container is only ever
//! found by the engine's labels and the workload's id, a volume only among the workload's own.

use crate::runtime::{ComposeContainer, Exec, Helper, Runtime};
use builder::Tools;
use contract::requests::{
    self, Answer, Ask, Claimed, DEPLOYING, Disk, Entry, LINK, Listing, MAX_ENTRIES, MAX_FILE_BYTES,
    MAX_LOG_BYTES, NO_CONTAINER, NOT_A_FILE, NOT_FOUND, PartAction, STOPPED, TOO_LARGE,
};
use contract::{WORK_CHANNEL, registries, store};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use std::io::{Read, Seek};
use std::time::Duration;
use tokio_postgres::Client;

/// Answered at the same time.
const AT_ONCE: usize = 4;
const IDLE_TICK: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_LOG_LINES: usize = 5000;
/// One command in a reading container.
const READ_TIMEOUT: Duration = Duration::from_secs(12);
/// Of `du` per volume (seconds): a volume with millions of files stays unmeasured.
const SIZE_SECONDS: u32 = 8;
/// The container that reads volumes. shortcut: one volume is read at a time ([`requests::claim`]),
/// give each request a name of its own when several people browse at once.
const READER: &str = "engine-look";

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

struct Desk<'a, R> {
    client: &'a Client,
    runtime: &'a R,
    tools: &'a Tools,
}

/// Never ends; a lost connection is opened again.
pub async fn run<R: Runtime>(database_url: &str, runtime: &R, tools: &Tools) {
    loop {
        if let Err(error) = session(database_url, runtime, tools).await {
            eprintln!("answering the API stopped: {error}");
        }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

async fn session<R: Runtime>(url: &str, runtime: &R, tools: &Tools) -> Result<(), String> {
    let (client, mut notified) = contract::listen(url).await?;
    contract::check(&client).await?;
    client.batch_execute(&format!("LISTEN {}", requests::REQUESTS_CHANNEL)).await.map_err(text)?;
    // Left by a controller that was killed while it read.
    runtime.remove_helper(READER).await;
    let desk = Desk { client: &client, runtime, tools };
    let mut open = FuturesUnordered::new();
    let mut reading = false;
    loop {
        let room = AT_ONCE - open.len();
        if room > 0 {
            for one in requests::claim(&client, room as i64, !reading).await.map_err(text)? {
                reading |= one.ask.reads_a_volume();
                open.push(settle(&desk, one));
            }
        }
        tokio::select! {
            Some(read) = open.next(), if !open.is_empty() => reading &= !read,
            woken = notified.recv() => {
                if woken.is_none() {
                    return Err("database connection closed".into());
                }
            }
            () = tokio::time::sleep(IDLE_TICK) => {}
        }
    }
}

/// `true` when it read a volume.
async fn settle<R: Runtime>(desk: &Desk<'_, R>, one: Claimed) -> bool {
    let done = answer(desk, &one).await;
    if let Err(error) = requests::answer(desk.client, one.id, done).await {
        eprintln!("cannot answer request {}: {error}", one.id);
    }
    one.ask.reads_a_volume()
}

fn value(of: impl serde::Serialize) -> Result<Answer, String> {
    Ok(Answer { value: serde_json::to_value(of).map_err(text)?, content: None })
}

async fn answer<R: Runtime>(desk: &Desk<'_, R>, one: &Claimed) -> Result<Answer, String> {
    match (&one.ask, one.workload.as_deref()) {
        (Ask::Registry { host }, None) => sign_in(desk, host).await,
        (Ask::Registry { .. }, Some(_)) | (_, None) => Err("not a request of this kind".into()),
        (Ask::Parts, Some(workload)) => {
            let mut parts = Vec::new();
            for container in containers(desk, workload).await? {
                // Replaced by a deploy between the list and this look: left out.
                if let Ok(part) = desk.runtime.part(&container).await {
                    parts.push(part);
                }
            }
            parts.sort_by(|a, b| a.service.cmp(&b.service));
            value(parts)
        }
        (Ask::Act { service, action }, Some(workload)) => {
            act(desk, workload, service, *action).await
        }
        (Ask::Logs { service, lines }, Some(workload)) => {
            let id = match service {
                Some(service) => {
                    let mine = containers(desk, workload).await?;
                    mine.into_iter().find(|c| c.service == *service).map(|c| c.id)
                }
                None => {
                    let mine = desk.runtime.list().await?;
                    let mine = mine.into_iter().filter(|c| c.workload == *workload);
                    mine.max_by_key(|c| (c.running, c.release)).map(|c| c.id)
                }
            };
            let id = id.ok_or(NO_CONTAINER)?;
            let printed = desk.runtime.log_tail(&id, (*lines).min(MAX_LOG_LINES)).await;
            let from = printed.len().saturating_sub(MAX_LOG_BYTES);
            Ok(Answer { content: Some(printed.as_bytes()[from..].to_vec()), ..Answer::default() })
        }
        (Ask::Sizes, Some(workload)) => sizes(desk, workload).await,
        (Ask::Files { volume, path }, Some(workload)) => {
            let raw = read(desk, workload, volume, path, &list_script()).await?;
            value(listing(&raw))
        }
        (Ask::File { volume, path }, Some(workload)) => {
            let content = read(desk, workload, volume, path, &file_script()).await?;
            Ok(Answer { content: Some(content), ..Answer::default() })
        }
    }
}

/// The containers of the stack's newest release.
async fn containers<R: Runtime>(
    desk: &Desk<'_, R>,
    workload: &str,
) -> Result<Vec<ComposeContainer>, String> {
    let all = desk.runtime.compose_containers().await?;
    Ok(all.into_iter().filter(|container| container.workload == workload).collect())
}

async fn act<R: Runtime>(
    desk: &Desk<'_, R>,
    workload: &str,
    service: &str,
    action: PartAction,
) -> Result<Answer, String> {
    let found = store::get_workload(desk.client, workload).await.map_err(text)?;
    let found = found.ok_or("no such workload")?;
    if found.spec.compose.is_none() {
        return Err("only a Compose workload has parts".into());
    }
    if found.replicas <= 0 && action != PartAction::Stop {
        return Err(STOPPED.into());
    }
    let sql =
        "SELECT count(*) FROM engine.releases WHERE workload_id = $1 AND status = 'deploying'";
    let deploying: i64 = desk.client.query_one(sql, &[&workload]).await.map_err(text)?.get(0);
    if deploying > 0 {
        return Err(DEPLOYING.into());
    }
    let mine = containers(desk, workload).await?;
    let mine: Vec<_> = mine.into_iter().filter(|c| c.service == service).collect();
    if mine.is_empty() {
        return Err(NO_CONTAINER.into());
    }
    for container in &mine {
        eprintln!("{workload}: {action:?} of part {service}");
        desk.runtime.act(&container.id, action).await?;
    }
    // The routes follow: a stopped part loses its route, a started one has a new address.
    desk.client.execute("SELECT pg_notify($1, '')", &[&WORK_CHANNEL]).await.map_err(text)?;
    value(())
}

async fn sign_in<R: Runtime>(desk: &Desk<'_, R>, host: &str) -> Result<Answer, String> {
    let logins = registries::logins(desk.client).await.map_err(text)?;
    let login = logins
        .iter()
        .find(|login| login.host == host)
        .ok_or("the stored login cannot be read: save it again")?;
    let auth = registries::auth_config(std::iter::once(login)).unwrap_or_default();
    // The Docker client writes a login that worked into its configuration: into this directory.
    let home = tempfile::tempdir().map_err(text)?;
    builder::check_login(login.key(), &auth, &login.password, home.path(), desk.tools).await?;
    value(())
}

/// The workload's volumes, from its spec or from the accepted Compose file of its live release.
async fn disks(client: &Client, workload: &str) -> Result<(String, Vec<Disk>), String> {
    let found = store::get_workload(client, workload).await.map_err(text)?;
    let found = found.ok_or("no such workload")?;
    let file = match found.current_release {
        Some(release) if found.spec.compose.is_some() => {
            store::release_compose(client, release).await.map_err(text)?
        }
        _ => None,
    };
    let file = file.as_ref().map(|compose| &compose["file"]);
    Ok((found.uid.clone(), requests::disks(&found.id, &found.spec, file)))
}

/// Runs `script` in a container that mounts `disks` read-only and returns its stdout.
async fn look<R: Runtime>(
    desk: &Desk<'_, R>,
    workload: &str,
    uid: String,
    disks: &[Disk],
    script: &str,
) -> Result<Vec<u8>, String> {
    let helper = Helper {
        name: READER.into(),
        workload: workload.to_owned(),
        uid,
        volumes: disks.iter().map(|disk| (disk.docker.clone(), disk.name.clone())).collect(),
        write: false,
    };
    let done = async {
        let container = desk.runtime.start_helper(&helper).await?;
        let mut file = tempfile::tempfile().map_err(text)?;
        let output = tokio::fs::File::from_std(file.try_clone().map_err(text)?);
        let ran =
            desk.runtime.pipe(&container, script, READER, READ_TIMEOUT, None, Some(output)).await?;
        refusal(&ran)?;
        file.rewind().map_err(text)?;
        let mut content = Vec::new();
        file.read_to_end(&mut content).map_err(text)?;
        Ok(content)
    }
    .await;
    desk.runtime.remove_helper(READER).await;
    done
}

/// The exit codes of the scripts below.
fn refusal(ran: &Exec) -> Result<(), String> {
    Err(match ran.exit_code {
        Some(0) => return Ok(()),
        Some(3) => NOT_FOUND.into(),
        Some(4) => LINK.into(),
        Some(5) => NOT_A_FILE.into(),
        Some(6) => TOO_LARGE.into(),
        Some(code) => format!("reading the volume ended with code {code}"),
        None => format!("reading the volume took longer than {} s", READ_TIMEOUT.as_secs()),
    })
}

async fn read<R: Runtime>(
    desk: &Desk<'_, R>,
    workload: &str,
    volume: &str,
    path: &str,
    script: &str,
) -> Result<Vec<u8>, String> {
    requests::check_path(path)?;
    let (uid, disks) = disks(desk.client, workload).await?;
    let disk = disks.into_iter().find(|disk| disk.name == volume).ok_or("no such volume")?;
    let script = format!("{}{script}", locate(&disk.name, path));
    look(desk, workload, uid, std::slice::from_ref(&disk), &script).await
}

/// Sets `r` to the wanted path. The path reaches the shell as octal digits only. It must be its
/// own real path, so no part of it is a link. A link that is made after this check leads into
/// this container, which holds nothing but its image and this one volume.
fn locate(volume: &str, path: &str) -> String {
    let octal: String = path.bytes().map(|byte| format!("\\0{byte:03o}")).collect();
    format!(
        "p=$(printf %b '{octal}'); w=/v/{volume}${{p:+/$p}}; \
         r=$(realpath -e -- \"$w\" 2>/dev/null) || exit 3; [ \"$r\" = \"$w\" ] || exit 4; "
    )
}

/// `type TAB size TAB time TAB name NUL` per entry, one more than is shown.
fn list_script() -> String {
    format!(
        "[ -d \"$r\" ] || exit 3; \
         find \"$r\" -mindepth 1 -maxdepth 1 -printf '%y\\t%s\\t%T@\\t%f\\0' | head -z -n {}",
        MAX_ENTRIES + 1
    )
}

fn file_script() -> String {
    format!(
        "[ -f \"$r\" ] || exit 5; [ \"$(stat -c %s -- \"$r\")\" -le {MAX_FILE_BYTES} ] || exit 6; \
         head -c {MAX_FILE_BYTES} -- \"$r\""
    )
}

/// shortcut: which entries of a huge directory are shown is up to the disk, sort in the container
/// when somebody needs the first ones by name.
fn listing(raw: &[u8]) -> Listing {
    let mut entries: Vec<Entry> = raw
        .split(|byte| *byte == 0)
        .filter_map(|line| {
            let line = String::from_utf8_lossy(line);
            let mut fields = line.splitn(4, '\t');
            let kind = match fields.next()? {
                "f" => "file",
                "d" => "dir",
                "l" => "link",
                _ => "other",
            };
            let bytes = fields.next()?.parse().ok()?;
            let modified = fields.next()?.split('.').next()?.parse().ok()?;
            Some(Entry { name: fields.next()?.to_owned(), kind: kind.into(), bytes, modified })
        })
        .collect();
    let more = entries.len() > MAX_ENTRIES;
    entries.truncate(MAX_ENTRIES);
    entries.sort_by(|a, b| (a.kind != "dir", &a.name).cmp(&(b.kind != "dir", &b.name)));
    Listing { entries, more }
}

/// `{volume: bytes on disk}`; `null` for one that could not be measured in time.
async fn sizes<R: Runtime>(desk: &Desk<'_, R>, workload: &str) -> Result<Answer, String> {
    let (uid, disks) = disks(desk.client, workload).await?;
    if disks.is_empty() {
        return value(serde_json::json!({}));
    }
    // The names are checked: letters, digits and `._-`.
    let mut script = String::new();
    for disk in &disks {
        script.push_str(&format!(
            "( s=$(timeout {SIZE_SECONDS} du -xsB1 -- /v/{0} 2>/dev/null | cut -f1); \
             printf '%s\\t%s\\n' {0} \"$s\" ) & ",
            disk.name
        ));
    }
    script.push_str("wait");
    let raw = look(desk, workload, uid, &disks, &script).await?;
    let raw = String::from_utf8_lossy(&raw);
    let sizes: serde_json::Map<String, serde_json::Value> = raw
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, bytes)| (name.to_owned(), serde_json::json!(bytes.parse::<u64>().ok())))
        .collect();
    value(sizes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_reaches_the_shell_as_digits_only() {
        let script = locate("data", "a';rm -rf /;'%s$(id)");
        let quoted = script.split('\'').nth(1).unwrap();
        assert!(quoted.chars().all(|c| c == '\\' || c.is_ascii_digit()), "{script}");
        assert_eq!(quoted.len(), 5 * 20);
        assert!(locate("data", "").contains("printf %b ''"));
    }

    #[test]
    fn a_listing_is_sorted_cut_and_keeps_odd_names() {
        let raw = b"f\t3\t1798045400.44\tb\tc\0d\t4096\t1.0\tz\0l\t4\t1.0\ta\0garbage\0";
        let found = listing(raw);
        let names: Vec<_> = found.entries.iter().map(|e| (&*e.name, &*e.kind)).collect();
        assert_eq!(names, [("z", "dir"), ("a", "link"), ("b\tc", "file")]);
        assert_eq!((found.entries[2].bytes, found.entries[2].modified), (3, 1_798_045_400));
        assert!(!found.more);
        let many = b"f\t0\t0.0\tx\0".repeat(MAX_ENTRIES + 1);
        let found = listing(&many);
        assert!(found.more && found.entries.len() == MAX_ENTRIES);
    }
}
