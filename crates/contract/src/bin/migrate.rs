// SPDX-License-Identifier: AGPL-3.0-only
//! `engine-migrate`: applies the schema contract to the database in `ENGINE_DATABASE_URL`.

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(url) = std::env::var("ENGINE_DATABASE_URL") else {
        eprintln!("ENGINE_DATABASE_URL is not set");
        std::process::exit(2);
    };
    let result = async {
        let mut client = contract::connect(&url).await?;
        contract::migrate(&mut client).await
    }
    .await;
    match result {
        Ok(version) => println!("engine schema is at version {version}"),
        Err(error) => {
            eprintln!("migration failed: {error}");
            std::process::exit(1);
        }
    }
}
