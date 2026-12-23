// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine-migrate`: applies the schema contract to the database in `ENGINE_DATABASE_URL`.
//!
//! `engine-migrate encrypt-secrets` encrypts the secret values that are still in clear text with
//! the key in `ENGINE_SECRET_KEY_FILE`; `engine-migrate decrypt-secrets` undoes it, which is
//! needed before a binary that does not know encrypted values runs. Neither touches the schema.

use contract::secret;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(url) = std::env::var("ENGINE_DATABASE_URL") else {
        eprintln!("ENGINE_DATABASE_URL is not set");
        std::process::exit(2);
    };
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let encrypt = match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => None,
        ["encrypt-secrets"] => Some(true),
        ["decrypt-secrets"] => Some(false),
        _ => {
            eprintln!("usage: engine-migrate [encrypt-secrets | decrypt-secrets]");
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
