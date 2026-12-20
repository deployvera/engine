// SPDX-License-Identifier: AGPL-3.0-only
//! Runs against a real Postgres when `ENGINE_TEST_DATABASE_URL` is set (CI sets it).

#[tokio::test]
async fn migrate_is_idempotent_and_creates_the_contract_tables() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    assert_eq!(contract::migrate(&mut client).await.unwrap(), contract::SCHEMA_VERSION);
    assert_eq!(contract::migrate(&mut client).await.unwrap(), contract::SCHEMA_VERSION);
    contract::check(&client).await.unwrap();

    let tables = client
        .query(
            "SELECT table_name::text FROM information_schema.tables
             WHERE table_schema = 'engine' ORDER BY 1",
            &[],
        )
        .await
        .unwrap();
    let names: Vec<String> = tables.iter().map(|row| row.get(0)).collect();
    assert_eq!(
        names,
        [
            "api_tokens",
            "audit_log",
            "heartbeats",
            "instances",
            "nodes",
            "releases",
            "routes",
            "schema_version",
            "workload_env",
            "workloads"
        ]
    );
}
