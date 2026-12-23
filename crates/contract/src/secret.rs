// SPDX-License-Identifier: FSL-1.1-ALv2
//! Encryption of the secret values kept in the engine schema: environment variables, the pinned
//! Compose file (it holds interpolated variables), service files, registry passwords and repository
//! tokens. Only this
//! crate seals and opens them. Copies of backup files are encrypted with keys derived from the same
//! key ([`crate::sealed_file`]).
//!
//! The key is a file named by `ENGINE_SECRET_KEY_FILE` (32 random bytes, hex or base64). Without
//! it values are written in clear text; clear rows stay readable with it. A stored value is
//! `engine-sealed:v1:<key id>:<base64 of nonce, ciphertext and tag>` (AES-256-GCM). The workload
//! and the name of the value are authenticated, so a row copied to another place does not open.

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{SHA256, digest as hash_of};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::OnceLock;
use tokio_postgres::Client;

const PREFIX: &str = "engine-sealed:v1:";
const KEY_LEN: usize = 32;
/// Refused on the key file: write access of the group and every access of others.
const FORBIDDEN_MODE: u32 = 0o027;

/// Names of the sealed values that are not environment variables (a variable has no dot).
pub(crate) const COMPOSE_FILE: &str = "releases.compose";
pub(crate) const GIT_TOKEN: &str = "release_credentials.git_token";
pub(crate) const PUSH_SECRET: &str = "push_deploy.secret";

pub(crate) struct Key {
    /// Derived from the key and stored with every value, so a value names the key it needs.
    id: String,
    aead: LessSafeKey,
    mac: hmac::Key,
    /// Derives the key of every encrypted file.
    files: hmac::Key,
}

impl Key {
    fn new(bytes: &[u8; KEY_LEN]) -> Result<Self, String> {
        let hash = hash_of(&SHA256, &[b"engine-secret-key-id:", bytes.as_slice()].concat());
        let id = hash.as_ref()[..4].iter().map(|byte| format!("{byte:02x}")).collect();
        let key = UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| "unusable key".to_owned())?;
        let mac =
            hmac::Key::new(hmac::HMAC_SHA256, &[b"engine-digest:", bytes.as_slice()].concat());
        let files =
            hmac::Key::new(hmac::HMAC_SHA256, &[b"engine-backup-file:", bytes.as_slice()].concat());
        Ok(Self { id, aead: LessSafeKey::new(key), mac, files })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The key of the file with this header.
    pub(crate) fn file_key(&self, header: &[u8]) -> LessSafeKey {
        let derived = hmac::sign(&self.files, header);
        let key = UnboundKey::new(&AES_256_GCM, derived.as_ref()).expect("HMAC-SHA256 is 32 bytes");
        LessSafeKey::new(key)
    }

    #[cfg(test)]
    pub(crate) fn test(byte: u8) -> Self {
        Self::new(&[byte; KEY_LEN]).unwrap()
    }

    fn read(path: &Path) -> Result<Self, String> {
        let text =
            |error: std::io::Error| format!("ENGINE_SECRET_KEY_FILE {}: {error}", path.display());
        let mode = std::fs::metadata(path).map_err(text)?.permissions().mode();
        if mode & FORBIDDEN_MODE != 0 {
            return Err(format!(
                "ENGINE_SECRET_KEY_FILE {} has mode {:04o}: use 0600, or 0640 when the daemons \
                 read it through their group",
                path.display(),
                mode & 0o7777
            ));
        }
        let content = std::fs::read_to_string(path).map_err(text)?;
        let bytes = decode_key(content.trim()).ok_or_else(|| {
            format!(
                "ENGINE_SECRET_KEY_FILE {} does not hold {KEY_LEN} bytes in hex or base64",
                path.display()
            )
        })?;
        Self::new(&bytes)
    }
}

fn decode_key(text: &str) -> Option<[u8; KEY_LEN]> {
    if text.len() == 2 * KEY_LEN && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let mut key = [0; KEY_LEN];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[2 * index..2 * index + 2], 16).ok()?;
        }
        return Some(key);
    }
    STANDARD.decode(text).ok()?.try_into().ok()
}

/// The configured key, read once per process.
pub(crate) fn configured() -> Result<Option<&'static Key>, String> {
    static KEY: OnceLock<Result<Option<Key>, String>> = OnceLock::new();
    KEY.get_or_init(|| {
        std::env::var_os("ENGINE_SECRET_KEY_FILE").map(|path| Key::read(path.as_ref())).transpose()
    })
    .as_ref()
    .map(Option::as_ref)
    .map_err(Clone::clone)
}

/// Whether new values are stored encrypted. What would store a new credential refuses without.
pub fn enabled() -> bool {
    matches!(configured(), Ok(Some(_)))
}

/// Fails when `ENGINE_SECRET_KEY_FILE` is set but cannot be used. For the start of a daemon.
pub fn check() -> Result<(), String> {
    configured().map(|_| ())
}

/// Names the configured key without telling anything about it; in the header of every value and file
/// it encrypted.
pub fn key_id() -> Option<&'static str> {
    configured().ok().flatten().map(Key::id)
}

/// Whether new values are encrypted. What may never be stored in clear is refused without.
pub fn has_key() -> bool {
    matches!(configured(), Ok(Some(_)))
}

fn aad(workload: &str, name: &str) -> Aad<Vec<u8>> {
    // Postgres text cannot hold a NUL, so the pair is unambiguous.
    Aad::from(format!("{workload}\0{name}").into_bytes())
}

fn seal_with(key: Option<&Key>, workload: &str, name: &str, value: &str) -> Result<String, String> {
    let Some(key) = key else {
        // Would be taken for an encrypted value by every later read.
        if value.starts_with(PREFIX) {
            return Err(format!("{name} of {workload}: a value cannot start with {PREFIX:?}"));
        }
        return Ok(value.to_owned());
    };
    let mut nonce = [0; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(|_| "no randomness".to_owned())?;
    let mut sealed = value.as_bytes().to_vec();
    key.aead
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            aad(workload, name),
            &mut sealed,
        )
        .map_err(|_| format!("{name} of {workload} cannot be encrypted"))?;
    Ok(format!("{PREFIX}{}:{}", key.id, STANDARD.encode([nonce.as_slice(), &sealed].concat())))
}

fn open_with(
    key: Option<&Key>,
    workload: &str,
    name: &str,
    stored: &str,
) -> Result<String, String> {
    let Some((id, data)) =
        stored.strip_prefix(PREFIX).map(|rest| rest.split_once(':').unwrap_or((rest, "")))
    else {
        return Ok(stored.to_owned());
    };
    let Some(key) = key else {
        return Err(format!(
            "{name} of {workload} is encrypted and ENGINE_SECRET_KEY_FILE is not set"
        ));
    };
    if id != key.id {
        return Err(format!(
            "{name} of {workload} was encrypted with another key than the configured one ({})",
            key.id
        ));
    }
    let damaged = || format!("{name} of {workload} cannot be decrypted: damaged or moved");
    let mut data = STANDARD.decode(data).map_err(|_| damaged())?;
    let (nonce, sealed) = data.split_at_mut_checked(NONCE_LEN).ok_or_else(damaged)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| damaged())?;
    let value =
        key.aead.open_in_place(nonce, aad(workload, name), sealed).map_err(|_| damaged())?;
    String::from_utf8(value.to_vec()).map_err(|_| damaged())
}

/// What to store for `value`: encrypted when a key is configured, else the value itself.
pub(crate) fn seal(workload: &str, name: &str, value: &str) -> Result<String, String> {
    seal_with(configured()?, workload, name, value)
}

/// The value behind a stored text. An encrypted one that does not open is an error.
pub(crate) fn open(workload: &str, name: &str, stored: &str) -> Result<String, String> {
    open_with(configured()?, workload, name, stored)
}

/// A short fingerprint of a value, only to tell whether it changed: keyed with the secret key
/// (`k:`), else salted with the workload's uid (`s:`; the value is stored in clear then anyway).
pub(crate) fn digest(uid: &str, name: &str, value: &str) -> Result<String, String> {
    Ok(digest_with(configured()?, uid, name, value))
}

fn digest_with(key: Option<&Key>, uid: &str, name: &str, value: &str) -> String {
    let text = format!("{uid}\0{name}\0{value}");
    let (kind, bytes) = match key {
        Some(key) => ("k", hmac::sign(&key.mac, text.as_bytes()).as_ref().to_vec()),
        None => ("s", hash_of(&SHA256, text.as_bytes()).as_ref().to_vec()),
    };
    let hex: String = bytes[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{kind}:{hex}")
}

/// Every place a sealed value is stored: how to read (workload, name, stored text, row address)
/// and how to write it back, encrypted and in clear text.
const PLACES: [(&str, &str, &str); 14] = [
    (
        "SELECT workload_id, 'database_jobs.secret', secret, ctid::text FROM engine.database_jobs
         WHERE secret IS NOT NULL",
        "UPDATE engine.database_jobs SET secret = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.database_jobs SET secret = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT workload_id, key, value, ctid::text FROM engine.workload_env",
        "UPDATE engine.workload_env SET value = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.workload_env SET value = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT workload_id, 'releases.compose', compose #>> '{file}', ctid::text
         FROM engine.releases WHERE compose #>> '{file}' IS NOT NULL",
        "UPDATE engine.releases SET compose = jsonb_set(compose, '{file}', to_jsonb($1::text))
         WHERE ctid = $2::text::tid",
        "UPDATE engine.releases SET compose = jsonb_set(compose, '{file}', $1::text::jsonb)
         WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT r.workload_id, 'release_credentials.git_token', c.git_token, c.ctid::text
         FROM engine.release_credentials c JOIN engine.releases r ON r.id = c.release_id",
        "UPDATE engine.release_credentials SET git_token = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.release_credentials SET git_token = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT 'envset:' || set_name, key, value, ctid::text FROM engine.env_set_vars",
        "UPDATE engine.env_set_vars SET value = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.env_set_vars SET value = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT 'notify:' || name, 'notify.target', target, ctid::text FROM engine.notify_channels",
        "UPDATE engine.notify_channels SET target = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.notify_channels SET target = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT 'notify:' || name, 'notify.extra', extra, ctid::text FROM engine.notify_channels",
        "UPDATE engine.notify_channels SET extra = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.notify_channels SET extra = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT workload_id, 'file:' || service || ':' || path, content, ctid::text
         FROM engine.service_files",
        "UPDATE engine.service_files SET content = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.service_files SET content = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT workload_id, 'git_access.' || kind, secret, ctid::text FROM engine.git_access",
        "UPDATE engine.git_access SET secret = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.git_access SET secret = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT workload_id, 'push_deploy.secret', secret, ctid::text FROM engine.push_deploy",
        "UPDATE engine.push_deploy SET secret = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.push_deploy SET secret = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT 'registry:' || host, 'registry.password', password, ctid::text
         FROM engine.registry_credentials WHERE password IS NOT NULL",
        "UPDATE engine.registry_credentials SET password = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.registry_credentials SET password = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT 'backup:target', 'backup_target.secret_key', secret_key, ctid::text
         FROM engine.backup_target",
        "UPDATE engine.backup_target SET secret_key = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.backup_target SET secret_key = $1 WHERE ctid = $2::text::tid",
    ),
    (
        "SELECT 'preview:' || workload_id, key, value, ctid::text FROM engine.preview_env",
        "UPDATE engine.preview_env SET value = $1 WHERE ctid = $2::text::tid",
        "UPDATE engine.preview_env SET value = $1 WHERE ctid = $2::text::tid",
    ),
    // One row holds many values: the address is its id and the path inside `snapshot`.
    (
        "SELECT CASE v.part WHEN 'preview_env' THEN 'preview:' ELSE '' END || t.workload_id,
                v.name, v.stored,
                format('%s|{%s,%s,%s}', t.id, v.part, v.ord - 1, v.field)
         FROM engine.trash t CROSS JOIN LATERAL (
             SELECT 'workload_env' AS part, 'value' AS field, ord, e->>'key' AS name,
                    e->>'value' AS stored
             FROM jsonb_array_elements(t.snapshot->'workload_env') WITH ORDINALITY x (e, ord)
             UNION ALL
             SELECT 'service_files', 'content', ord,
                    'file:' || (e->>'service') || ':' || (e->>'path'), e->>'content'
             FROM jsonb_array_elements(t.snapshot->'service_files') WITH ORDINALITY x (e, ord)
             UNION ALL
             SELECT 'git_access', 'secret', ord, 'git_access.' || (e->>'kind'), e->>'secret'
             FROM jsonb_array_elements(t.snapshot->'git_access') WITH ORDINALITY x (e, ord)
             UNION ALL
             SELECT 'push_deploy', 'secret', ord, 'push_deploy.secret', e->>'secret'
             FROM jsonb_array_elements(t.snapshot->'push_deploy') WITH ORDINALITY x (e, ord)
             UNION ALL
             SELECT 'preview_env', 'value', ord, e->>'key', e->>'value'
             FROM jsonb_array_elements(t.snapshot->'preview_env') WITH ORDINALITY x (e, ord)
         ) v WHERE v.stored IS NOT NULL",
        TRASH_WRITE,
        TRASH_WRITE,
    ),
];

const TRASH_WRITE: &str = "UPDATE engine.trash
     SET snapshot = jsonb_set(snapshot, split_part($2, '|', 2)::text[], to_jsonb($1::text))
     WHERE id = split_part($2, '|', 1)::bigint";

/// Encrypts every clear value (`encrypt`), or brings every encrypted one back to clear text, in
/// one transaction. Values already in the wanted form are opened as a check and left alone, so it
/// can run again. Returns how many were changed.
pub async fn convert(client: &mut Client, encrypt: bool) -> Result<u64, String> {
    let key = configured()?.ok_or("ENGINE_SECRET_KEY_FILE is not set")?;
    let text = |error: tokio_postgres::Error| format!("database error: {error}");
    let transaction = client.transaction().await.map_err(text)?;
    // Writers wait, so no row moves between its read and its update.
    transaction
        .batch_execute(
            "LOCK TABLE engine.workload_env, engine.releases, engine.release_credentials,
                 engine.env_set_vars, engine.notify_channels, engine.service_files,
                 engine.git_access, engine.push_deploy, engine.registry_credentials,
                  engine.database_jobs, engine.backup_target, engine.trash, engine.preview_env
             IN SHARE ROW EXCLUSIVE MODE",
        )
        .await
        .map_err(text)?;
    let mut changed = 0;
    for (read, write_sealed, write_clear) in PLACES {
        for row in transaction.query(read, &[]).await.map_err(text)? {
            let (workload, name): (&str, &str) = (row.get(0), row.get(1));
            let (stored, address): (&str, &str) = (row.get(2), row.get(3));
            let value = open_with(Some(key), workload, name, stored)?;
            if stored.starts_with(PREFIX) == encrypt {
                continue;
            }
            let (sql, to) = if encrypt { (write_sealed, Some(key)) } else { (write_clear, None) };
            let new = seal_with(to, workload, name, &value)?;
            changed += transaction.execute(sql, &[&new, &address]).await.map_err(text)?;
        }
    }
    transaction.commit().await.map_err(text)?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: &str = "postgres://u:pässword@db/app\nline two";

    fn key(byte: u8) -> Key {
        Key::new(&[byte; KEY_LEN]).unwrap()
    }

    fn refused(key: Option<&Key>, workload: &str, name: &str, stored: &str) -> String {
        let error = open_with(key, workload, name, stored).unwrap_err();
        assert!(!error.contains("pässword") && !error.contains(stored), "{error}");
        error
    }

    #[test]
    fn a_value_comes_back_and_never_looks_the_same_twice() {
        let key = key(1);
        for value in [VALUE, "", PREFIX] {
            let stored = seal_with(Some(&key), "w", "DB", value).unwrap();
            assert!(stored.starts_with(&format!("{PREFIX}{}:", key.id)));
            assert_eq!(open_with(Some(&key), "w", "DB", &stored).unwrap(), value);
            assert_ne!(seal_with(Some(&key), "w", "DB", value).unwrap(), stored);
        }
    }

    #[test]
    fn a_digest_tells_change_and_holds_no_value() {
        let keyed = digest_with(Some(&key(1)), "u", "DB", VALUE);
        assert_eq!(keyed, digest_with(Some(&key(1)), "u", "DB", VALUE));
        assert_ne!(keyed, digest_with(Some(&key(2)), "u", "DB", VALUE));
        assert_ne!(keyed, digest_with(Some(&key(1)), "other", "DB", VALUE));
        assert!(keyed.starts_with("k:") && digest_with(None, "u", "DB", VALUE).starts_with("s:"));
        assert!(!keyed.contains("assword") && keyed.len() == 34);
    }

    #[test]
    fn a_wrong_or_missing_key_is_an_error() {
        let stored = seal_with(Some(&key(1)), "w", "DB", VALUE).unwrap();
        assert!(refused(Some(&key(2)), "w", "DB", &stored).contains("another key"));
        assert!(refused(None, "w", "DB", &stored).contains("is not set"));
        // The right id on a value of another key: the tag still refuses it.
        let forged = stored.replace(&key(1).id, &key(2).id);
        assert!(refused(Some(&key(2)), "w", "DB", &forged).contains("cannot be decrypted"));
    }

    #[test]
    fn a_moved_or_changed_value_is_an_error() {
        let key = key(1);
        let stored = seal_with(Some(&key), "w", "DB", VALUE).unwrap();
        refused(Some(&key), "other", "DB", &stored);
        refused(Some(&key), "w", "OTHER", &stored);
        let head = format!("{PREFIX}{}:", key.id);
        let mut data = STANDARD.decode(&stored[head.len()..]).unwrap();
        for index in 0..data.len() {
            data[index] ^= 1;
            refused(Some(&key), "w", "DB", &format!("{head}{}", STANDARD.encode(&data)));
            data[index] ^= 1;
        }
        for broken in [&head[..head.len() - 1], &head, &stored[..stored.len() - 4]] {
            assert!(open_with(Some(&key), "w", "DB", broken).is_err());
        }
        assert!(open_with(Some(&key), "w", "DB", &format!("{head}%%")).is_err());
    }

    #[test]
    fn without_a_key_values_stay_clear_and_clear_values_open_with_one() {
        assert_eq!(seal_with(None, "w", "DB", VALUE).unwrap(), VALUE);
        assert_eq!(open_with(None, "w", "DB", VALUE).unwrap(), VALUE);
        assert_eq!(open_with(Some(&key(1)), "w", "DB", VALUE).unwrap(), VALUE);
        assert!(seal_with(None, "w", "DB", &format!("{PREFIX}x")).is_err());
    }

    #[test]
    fn the_key_file_must_be_private_and_hold_32_bytes() {
        let path = std::env::temp_dir().join(format!("engine-key-{}", std::process::id()));
        let read = |content: &str, mode: u32| {
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            Key::read(&path).map(|key| key.id)
        };
        let (hex, base64) = ("07".repeat(KEY_LEN), STANDARD.encode([7; KEY_LEN]));
        assert_eq!(read(&format!("{hex}\n"), 0o600).unwrap(), key(7).id);
        assert_eq!(read(&base64, 0o640).unwrap(), key(7).id);
        for mode in [0o644, 0o660, 0o604, 0o601] {
            assert!(read(&hex, mode).unwrap_err().contains("mode"), "{mode:o}");
        }
        for bad in ["", "short-secret", &hex[2..], &format!("{hex}07"), &"zz".repeat(KEY_LEN)] {
            let error = read(bad, 0o600).unwrap_err();
            assert!(error.contains("does not hold"), "{error}");
            assert!(bad.is_empty() || !error.contains(bad));
        }
        std::fs::remove_file(&path).unwrap();
        assert!(Key::read(&path).is_err());
    }
}
