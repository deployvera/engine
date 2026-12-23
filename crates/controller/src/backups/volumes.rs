// SPDX-License-Identifier: FSL-1.1-ALv2
//! Backups of the volumes of an ordinary workload, and restores into empty ones
//! (docs/databases.md).
//!
//! A [`Helper`] holds the volumes: read-only for a backup, writable for a restore, without network
//! and with a read-only root, so that extracting an archive can reach nothing but those volumes. The
//! archive is one tar.gz with a directory per volume. A live application keeps writing while it is
//! read: the copy is not one moment in time.

use super::{
    END, Good, NO_DIRECTORY, Restore, Source, TIMEOUT, backup_tag, blocking, create, ended, hash,
    partial, restore_tag, seal, strip_end, too_full, while_there_is_room,
};
use crate::disk;
use crate::runtime::{Helper, Runtime};
use crate::work::{Ctx, text};
use contract::model::{Volume, Workload, volume_name};
use contract::store;
use std::path::Path;

/// Printed to stderr when `tar` ended with 1: files changed while they were read.
const CHANGED: &str = "engine-files-changed";
const TAR_ATTRIBUTES: &str = "--numeric-owner --xattrs --xattrs-include=\"*\" --acls";

fn helper_name(tag: &str) -> String {
    format!("engine-{tag}")
}

/// `./data ./cache`: what the archive holds. The names end up in scripts, so they are checked here
/// too, not only where the spec was accepted.
fn members(volumes: &[Volume]) -> Result<Vec<String>, String> {
    let plain = |name: &str| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if volumes.is_empty() {
        return Err("the workload has no volumes".into());
    }
    if !volumes.iter().all(|volume| plain(&volume.name)) {
        return Err("a volume name cannot be a directory name".into());
    }
    Ok(volumes.iter().map(|volume| volume.name.clone()).collect())
}

fn helper(name: String, workload: &str, uid: &str, names: &[String], write: bool) -> Helper {
    Helper {
        name,
        workload: workload.to_owned(),
        uid: uid.to_owned(),
        volumes: names.iter().map(|v| (volume_name(workload, v), v.clone())).collect(),
        write,
    }
}

/// Writes the archive to stdout. `tar` ends with 1 when a file changed while it was read, which a
/// running application makes normal.
fn dump_script(names: &[String]) -> String {
    let members: Vec<String> = names.iter().map(|name| format!("./{name}")).collect();
    format!(
        "bash -o pipefail -c '{{ tar -C /v -cf - {TAR_ATTRIBUTES} {}; c=$?; \
         if [ $c = 1 ]; then echo {CHANGED} >&2; c=0; fi; (exit $c); }} | gzip' && printf {}",
        members.join(" "),
        String::from_utf8_lossy(END)
    )
}

/// Reads the whole archive twice: every member must lie in one of the volumes, then files (and hard
/// links) are counted and their sizes added up. Prints `<files> <bytes>`.
fn check_script(names: &[String]) -> String {
    format!(
        "bash -o pipefail -c 'gzip -dc | tar -tf - | awk \"!/^\\.\\/({})(\\/|\\$)/ \
         || /(^|\\/)\\.\\.(\\/|\\$)/ {{bad = 1}} END {{exit bad}}\"'",
        names.join("|")
    )
}

/// Counts the regular files and hard links of the archive and adds up their sizes.
const COUNT_SCRIPT: &str = "bash -o pipefail -c 'gzip -dc | tar -tvf - --numeric-owner \
     | awk \"/^[-h]/ {n++; s += \\$3} END {printf \\\"%d %.0f\\\", n, s}\"'";

/// Fails when a volume holds anything.
const NOT_EMPTY: &str = "find /v -mindepth 2 -print -quit";
const COUNT_RESTORED: &str = "bash -o pipefail -c 'find /v -mindepth 2 -type f -printf x | wc -c'";

/// Runs the script with the first `bytes` of `file` as its stdin.
async fn feed<R: Runtime>(
    runtime: &R,
    container: &str,
    tag: &str,
    file: &Path,
    bytes: u64,
    script: &str,
) -> Result<String, String> {
    const WHAT: &str = "reading the archive";
    let input = tokio::fs::File::open(file).await.map_err(text)?;
    let command = format!("head -c {bytes} | {script}");
    let ran = runtime.pipe(container, &command, tag, TIMEOUT, Some(input), None).await?;
    ended(WHAT, ran)
}

/// The number of files in the archive and their size, after its names were checked.
async fn check<R: Runtime>(
    runtime: &R,
    container: &str,
    tag: &str,
    file: &Path,
    bytes: u64,
    names: &[String],
) -> Result<(i64, u64), String> {
    feed(runtime, container, tag, file, bytes, &check_script(names)).await?;
    let counted = feed(runtime, container, tag, file, bytes, COUNT_SCRIPT).await?;
    counted
        .trim()
        .split_once(' ')
        .and_then(|(files, size)| Some((files.parse().ok()?, size.parse().ok()?)))
        .ok_or_else(|| "cannot count what is in the archive".to_owned())
}

pub(super) async fn back_up<R: Runtime>(
    ctx: &Ctx<'_, R>,
    id: i64,
    source: &Source,
) -> Result<Good, String> {
    let policy = &ctx.config.policy;
    let dir = policy.backup_dir.as_deref().ok_or(NO_DIRECTORY)?;
    let names = members(&source.volumes)?;
    store::get_workload(ctx.client, &source.workload)
        .await
        .map_err(text)?
        .filter(|workload| workload.uid == source.uid)
        .ok_or("the workload was deleted")?;
    if let Some(reason) = too_full(dir, policy.min_free_bytes).await {
        return Err(reason);
    }
    let file = source.file(dir, id)?;
    let partial = partial(&file);
    let output = {
        let partial = partial.clone();
        blocking(move || create(&partial)).await?
    };
    let tag = backup_tag(id);
    let name = helper_name(&tag);
    let done = async {
        let spec = helper(name.clone(), &source.workload, &source.uid, &names, false);
        let container = ctx.runtime.start_helper(&spec).await?;
        let output = tokio::fs::File::from_std(output);
        let dumped = async {
            let command = dump_script(&names);
            let ran =
                ctx.runtime.pipe(&container, &command, &tag, TIMEOUT, None, Some(output)).await?;
            let changed = ran.output.contains(CHANGED);
            ended("the archive", ran)?;
            let path = partial.clone();
            let size = blocking(move || strip_end(&path)).await?;
            let (items, _) = check(ctx.runtime, &container, &tag, &partial, size, &names).await?;
            let (from, to) = (partial.clone(), file.clone());
            let sha256 = blocking(move || seal(&from, &to, size)).await?;
            let note = changed.then(|| "files changed while they were read".to_owned());
            Ok(Good { bytes: size, sha256, items, note })
        };
        while_there_is_room(dir, policy.min_free_bytes, dumped).await
    }
    .await;
    ctx.runtime.remove_helper(&name).await;
    if done.is_err()
        && let Err(error) = tokio::fs::remove_file(&partial).await
    {
        eprintln!("cannot remove {}: {error}", partial.display());
    }
    done
}

/// The target must be stopped and have every volume of the backup.
fn check_target(target: &Workload, uid: &str, names: &[String]) -> Result<(), String> {
    if target.uid != uid {
        return Err("the workload to restore into was deleted".into());
    }
    if target.spec.database.is_some() || target.replicas > 0 {
        return Err("the workload must be stopped (and no database): nothing was restored".into());
    }
    let has = |name: &String| target.spec.volumes.iter().any(|volume| &volume.name == name);
    match names.iter().find(|name| !has(name)) {
        Some(missing) => Err(format!("the workload has no volume named {missing}")),
        None => Ok(()),
    }
}

/// Fills the empty volumes of the stopped target and returns how many files they hold afterwards.
pub(super) async fn fill<R: Runtime>(ctx: &Ctx<'_, R>, restore: &Restore) -> Result<i64, String> {
    let dir = ctx.config.policy.backup_dir.as_deref().ok_or(NO_DIRECTORY)?;
    let file = restore.source.file(dir, restore.backup)?;
    let path = file.clone();
    let (bytes, sha256) = blocking(move || hash(&path)).await?;
    if i64::try_from(bytes) != Ok(restore.bytes) || sha256 != restore.sha256 {
        return Err("the backup file is not the one that was recorded (size or sha256)".into());
    }
    let names = members(&restore.source.volumes)?;
    let target = store::get_workload(ctx.client, &restore.target)
        .await
        .map_err(text)?
        .ok_or("the workload to restore into was deleted")?;
    check_target(&target, &restore.target_uid, &names)?;
    if ctx.runtime.list().await?.iter().any(|i| i.running && i.workload == target.id) {
        return Err("a container of the workload is still running: nothing was restored".into());
    }
    let tag = restore_tag(restore.id);
    let name = helper_name(&tag);
    let done = async {
        let spec = helper(name.clone(), &target.id, &target.uid, &names, true);
        let container = ctx.runtime.start_helper(&spec).await?;
        let found = ctx.runtime.exec(&container, NOT_EMPTY, &tag, TIMEOUT).await?;
        if !ended("looking at the volumes", found)?.trim().is_empty() {
            return Err("the volumes are not empty: nothing was restored".into());
        }
        let (files, size) = check(ctx.runtime, &container, &tag, &file, bytes, &names).await?;
        let min = ctx.config.policy.min_free_bytes;
        if min > 0 && disk::measure().await.is_some_and(|space| space.free < min + size) {
            return Err("too little free space on the Docker root (ENGINE_MIN_FREE_GB)".into());
        }
        let extract = format!(
            "bash -o pipefail -c 'gzip -dc | tar -C /v -xpf - --same-owner {TAR_ATTRIBUTES} \
             && sync'"
        );
        feed(ctx.runtime, &container, &tag, &file, bytes, &extract).await?;
        let counted = ctx.runtime.exec(&container, COUNT_RESTORED, &tag, TIMEOUT).await?;
        let found: i64 = ended("counting the files", counted)?.trim().parse().map_err(text)?;
        if found != files || found != restore.items {
            return Err(format!(
                "{found} files after the restore, the backup has {}",
                restore.items
            ));
        }
        Ok(found)
    }
    .await;
    ctx.runtime.remove_helper(&name).await;
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scripts_name_only_checked_volumes_and_quotes_do_not_nest() {
        let volume = |name: &str| Volume { name: name.into(), path: "/data".into() };
        assert!(members(&[]).is_err());
        assert!(members(&[volume("a b")]).is_err() && members(&[volume("..")]).is_err());
        let names = members(&[volume("data"), volume("up-2")]).unwrap();
        let dump = dump_script(&names);
        assert!(dump.contains("./data ./up-2;"), "{dump}");
        assert_eq!(dump.matches('\'').count(), 2, "{dump}");
        assert!(dump.ends_with("| gzip' && printf engine-dump-complete"), "{dump}");
        assert!(check_script(&names).contains("(data|up-2)"));
    }
}
