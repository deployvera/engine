// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine-migrate`: applies the schema contract to the database in `ENGINE_DATABASE_URL`.
//!
//! `engine-migrate encrypt-secrets` encrypts the secret values that are still in clear text with
//! the key in `ENGINE_SECRET_KEY_FILE`; `engine-migrate decrypt-secrets` undoes it, which is
//! needed before a binary that does not know encrypted values runs. Neither touches the schema.
//!
//! `engine-migrate decrypt-backup <encrypted file> <new file>` turns a copy from the bucket back
//! into the backup. It needs the key file only: no database and no running engine.

use contract::sealed_file::Opener;
use contract::secret;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;

/// Makes `to`, which must not exist. It has that name only when the whole file opened; until then
/// it is `to` with `.partial`, removed again on an error.
fn decrypt_backup(from: &str, to: &str) -> Result<String, String> {
    let at = |path: &str| {
        let path = path.to_owned();
        move |error: std::io::Error| format!("{path}: {error}")
    };
    let mut opener = Opener::new()?;
    let mut input = std::fs::File::open(from).map_err(at(from))?;
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(format!("{to}: this file exists already"));
    }
    let partial = &format!("{to}.partial");
    let mut options = std::fs::OpenOptions::new();
    let options = options.write(true).create_new(true).mode(0o600);
    let mut output = options.open(partial).map_err(at(partial))?;
    let write = || {
        let (mut buffer, mut plain, mut bytes) = (vec![0; 1 << 20], Vec::new(), 0);
        loop {
            let read = input.read(&mut buffer).map_err(at(from))?;
            if read == 0 {
                break;
            }
            opener.push(&buffer[..read], &mut plain)?;
            output.write_all(&plain).map_err(at(to))?;
            bytes += plain.len();
            plain.clear();
        }
        opener.finish(&mut plain)?;
        output.write_all(&plain).map_err(at(to))?;
        output.sync_all().map_err(at(to))?;
        std::fs::rename(partial, to).map_err(at(to))?;
        Ok(format!("wrote {} bytes to {to}", bytes + plain.len()))
    };
    write().inspect_err(|_| drop(std::fs::remove_file(partial)))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let [step, from, to] = &arguments[..]
        && step == "decrypt-backup"
    {
        match decrypt_backup(from, to) {
            Ok(message) => return println!("{message}"),
            Err(error) => {
                eprintln!("decrypting failed: {error}");
                std::process::exit(1);
            }
        }
    }
    let Ok(url) = std::env::var("ENGINE_DATABASE_URL") else {
        eprintln!("ENGINE_DATABASE_URL is not set");
        std::process::exit(2);
    };
    let encrypt = match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => None,
        ["encrypt-secrets"] => Some(true),
        ["decrypt-secrets"] => Some(false),
        _ => {
            eprintln!(
                "usage: engine-migrate [encrypt-secrets | decrypt-secrets | decrypt-backup FROM TO]"
            );
            std::process::exit(2);
        }
    };
    let result: Result<String, String> = async {
        let mut client = contract::connect(&url).await?;
        let Some(encrypt) = encrypt else {
            let version = contract::migrate(&mut client).await.map_err(|error| {
                if error.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE) {
                    "another transaction holds a lock the migration needs; nothing was changed, \
                         run engine-migrate again"
                        .to_owned()
                } else {
                    error.to_string()
                }
            })?;
            return Ok(format!("engine schema is at version {version}"));
        };
        contract::check(&client).await?;
        let changed = secret::convert(&mut client, encrypt).await?;
        Ok(format!("{} {changed} value(s)", if encrypt { "encrypted" } else { "decrypted" }))
    }
    .await;
    match result {
        Ok(message) => println!("{message}"),
        Err(error) => {
            eprintln!("migration failed: {error}");
            std::process::exit(1);
        }
    }
}
