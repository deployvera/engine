// SPDX-License-Identifier: AGPL-3.0-only
//! Runs against a real Postgres when `ENGINE_TEST_DATABASE_URL` is set (CI sets it).

use agent::sink::{self, Message};
use agent::state::Change;
use std::time::Duration;
use tokio_postgres::Client;

fn change(id: &str, state: &str, exit_code: Option<i64>) -> Change {
    Change {
        time: 1,
        id: id.into(),
        name: format!("{id}-name"),
        image: "alpine:3".into(),
        action: "start".into(),
        state: state.into(),
        exit_code,
        health: None,
    }
}

async fn states(client: &Client, node: &str) -> Vec<(String, String)> {
    let rows = client
        .query("SELECT id, state FROM engine.instances WHERE node_id = $1 ORDER BY id", &[&node])
        .await
        .unwrap();
    rows.iter().map(|row| (row.get(0), row.get(1))).collect()
}

async fn wait_for(client: &Client, node: &str, expected: &[(&str, &str)]) {
    let expected: Vec<(String, String)> =
        expected.iter().map(|(id, state)| (id.to_string(), state.to_string())).collect();
    for _ in 0..200 {
        if states(client, node).await == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("expected {expected:?}, found {:?}", states(client, node).await);
}

#[tokio::test]
async fn mirrors_changes_and_prunes_stale_containers() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();

    let node = format!("test-node-{}", std::process::id());
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let writer = tokio::spawn(sink::run(receiver, url, node.clone()));

    sender.send(Message::Change(change("a", "running", None))).unwrap();
    sender.send(Message::Change(change("b", "running", None))).unwrap();
    wait_for(&client, &node, &[("a", "running"), ("b", "running")]).await;

    sender.send(Message::Change(change("a", "exited", Some(3)))).unwrap();
    wait_for(&client, &node, &[("a", "exited"), ("b", "running")]).await;
    let code: Option<i64> = client
        .query_one(
            "SELECT exit_code FROM engine.instances WHERE node_id = $1 AND id = 'a'",
            &[&node],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(code, Some(3));

    sender.send(Message::Change(change("b", "removed", None))).unwrap();
    wait_for(&client, &node, &[("a", "exited")]).await;

    // A container that vanished while the agent was down is removed by the prune.
    sender.send(Message::Change(change("c", "running", None))).unwrap();
    wait_for(&client, &node, &[("a", "exited"), ("c", "running")]).await;
    sender.send(Message::Prune(vec!["c".into()])).unwrap();
    wait_for(&client, &node, &[("c", "running")]).await;

    drop(sender);
    writer.await.unwrap();
    client.execute("DELETE FROM engine.instances WHERE node_id = $1", &[&node]).await.unwrap();
}
