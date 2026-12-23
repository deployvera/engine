// SPDX-License-Identifier: FSL-1.1-ALv2
//! Small files of a Compose workload whose text the engine stores (contract 25): the operator
//! names a service and a path, the controller mounts the content there read-only. The content can
//! hold secrets: it is sealed like an environment value, and only [`contents`] (the controller's)
//! gives it back.

use crate::model::{valid_mount_path, valid_service_name, within};
use crate::secret;
use crate::store::Error;
use serde::{Deserialize, Serialize};
use tokio_postgres::Client;

pub const MAX_FILES: usize = 10;
pub const MAX_FILE_BYTES: usize = 64 * 1024;
pub const MAX_TOTAL_BYTES: usize = 256 * 1024;

/// What may be shown of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileEntry {
    pub service: String,
    pub path: String,
    pub bytes: i32,
}

/// No `Debug`: the content must never reach a log through a derived impl.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceFile {
    pub service: String,
    pub path: String,
    pub content: String,
}

/// What the content is sealed as (an environment name has no colon).
fn sealed_as(service: &str, path: &str) -> String {
    format!("file:{service}:{path}")
}

/// Judges a new or replaced file next to the ones the workload has. Messages never carry content.
pub fn check(file: &ServiceFile, existing: &[FileEntry]) -> Result<(), String> {
    let ServiceFile { service, path, content } = file;
    if !valid_service_name(service) {
        return Err(format!("files: {service:?} is not a service name"));
    }
    // Compose would read a `$` in the mount as a variable of the controller's environment.
    if !valid_mount_path(path) || path.contains('$') {
        return Err(format!(
            "files: path {path:?} must be an absolute, normalized file path without ':' or '$', \
             outside /proc, /sys, /dev, /etc, /run and /var/run"
        ));
    }
    if content.len() > MAX_FILE_BYTES || content.contains('\0') {
        return Err(format!("files: content must be text of at most {MAX_FILE_BYTES} bytes"));
    }
    let others = || existing.iter().filter(|f| f.service != *service || f.path != *path);
    if others().count() >= MAX_FILES {
        return Err(format!("files: at most {MAX_FILES} files per workload"));
    }
    let used: usize = others().map(|f| usize::try_from(f.bytes).unwrap_or(0)).sum();
    if used + content.len() > MAX_TOTAL_BYTES {
        return Err(format!("files: at most {MAX_TOTAL_BYTES} bytes in all"));
    }
    if let Some(other) =
        others().find(|f| f.service == *service && (within(path, &f.path) || within(&f.path, path)))
    {
        return Err(format!("files: {path} and {} are nested inside each other", other.path));
    }
    Ok(())
}

/// Names and sizes, never the content.
pub async fn list(client: &Client, workload: &str) -> Result<Vec<FileEntry>, Error> {
    let rows = client
        .query(
            "SELECT service, path, bytes FROM engine.service_files
             WHERE workload_id = $1 ORDER BY service, path",
            &[&workload],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| FileEntry { service: row.get(0), path: row.get(1), bytes: row.get(2) })
        .collect())
}

/// Adds the file or replaces the one at the same place; the caller ran [`check`].
pub async fn put(client: &Client, workload: &str, file: &ServiceFile) -> Result<(), Error> {
    let name = sealed_as(&file.service, &file.path);
    let content = secret::seal(workload, &name, &file.content).map_err(Error::Data)?;
    let bytes =
        i32::try_from(file.content.len()).map_err(|error| Error::Data(error.to_string()))?;
    client
        .execute(
            "INSERT INTO engine.service_files (workload_id, service, path, content, bytes)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (workload_id, service, path)
                 DO UPDATE SET content = EXCLUDED.content, bytes = EXCLUDED.bytes",
            &[&workload, &file.service, &file.path, &content, &bytes],
        )
        .await?;
    Ok(())
}

pub async fn remove(
    client: &Client,
    workload: &str,
    service: &str,
    path: &str,
) -> Result<bool, Error> {
    Ok(client
        .execute(
            "DELETE FROM engine.service_files
             WHERE workload_id = $1 AND service = $2 AND path = $3",
            &[&workload, &service, &path],
        )
        .await?
        > 0)
}

/// The files with their content: for the controller, and one at a time for an administrator who
/// opens it (audited).
pub async fn contents(client: &Client, workload: &str) -> Result<Vec<ServiceFile>, Error> {
    let rows = client
        .query(
            "SELECT service, path, content FROM engine.service_files
             WHERE workload_id = $1 ORDER BY service, path",
            &[&workload],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let (service, path): (String, String) = (row.get(0), row.get(1));
            let content = secret::open(workload, &sealed_as(&service, &path), row.get(2))
                .map_err(Error::Data)?;
            Ok(ServiceFile { service, path, content })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(service: &str, path: &str, bytes: usize) -> ServiceFile {
        ServiceFile { service: service.into(), path: path.into(), content: "x".repeat(bytes) }
    }

    fn entry(path: &str, bytes: usize) -> FileEntry {
        FileEntry { service: "web".into(), path: path.into(), bytes: bytes as i32 }
    }

    #[test]
    fn dangerous_and_ambiguous_paths_are_refused() {
        assert!(check(&file("web", "/code/templates/a.html", 5), &[]).is_ok());
        for path in [
            "",
            "/",
            "a",
            "../a",
            "/a/../b",
            "/a/",
            "/a//b",
            "/a:b",
            "/etc/passwd",
            "/proc/1",
            "/run/docker.sock",
            "/var/run/docker.sock",
            "/sys/x",
            "/dev/x",
            "/a/${HOME}",
            "/a\nb",
        ] {
            assert!(check(&file("web", path, 5), &[]).is_err(), "{path:?}");
        }
        assert!(check(&file("../web", "/a", 5), &[]).is_err());
    }

    #[test]
    fn sizes_counts_and_nesting_are_limited_and_a_replacement_counts_once() {
        assert!(check(&file("web", "/a", MAX_FILE_BYTES), &[]).is_ok());
        assert!(check(&file("web", "/a", MAX_FILE_BYTES + 1), &[]).is_err());
        let ten: Vec<_> = (0..MAX_FILES).map(|n| entry(&format!("/f{n}"), 1)).collect();
        assert!(check(&file("web", "/g", 1), &ten).is_err());
        assert!(check(&file("web", "/f3", 1), &ten).is_ok());
        let full: Vec<_> = (0..4).map(|n| entry(&format!("/f{n}"), MAX_FILE_BYTES)).collect();
        assert!(check(&file("web", "/g", 1), &full).is_err());
        assert!(check(&file("web", "/f0", MAX_FILE_BYTES), &full).is_ok());
        assert!(check(&file("web", "/f0/x", 1), &[entry("/f0", 1)]).is_err());
        assert!(check(&file("db", "/f0/x", 1), &[entry("/f0", 1)]).is_ok());
        let nul = ServiceFile { content: "a\0".into(), ..file("web", "/a", 0) };
        assert!(check(&nul, &[]).is_err());
    }
}
