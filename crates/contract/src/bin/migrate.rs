// SPDX-License-Identifier: AGPL-3.0-only
//! `engine-migrate`: applies the schema contract to the database in `ENGINE_DATABASE_URL`.

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(url) = std::env::var("ENGINE_DATABASE_URL") else {
        eprintln!("ENGINE_DATABASE_URL is not set");
        std::process::exit(2);
    };
    let result: Result<i32, String> = async {
        let mut client = contract::connect(&url).await?;
        contract::migrate(&mut client).await.map_err(|error| error.to_string())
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
