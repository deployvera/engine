// SPDX-License-Identifier: FSL-1.1-ALv2
//! Previews in a real Postgres (`ENGINE_TEST_DATABASE_URL`): the ones that end without an event.

use contract::previews::{self, Event, MAX_IDLE_DAYS};
use contract::store;

#[tokio::test]
async fn a_preview_ends_after_a_week_without_a_push_and_with_its_application() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    // Shared with nobody: another test's housekeeping would see these rows.
    let client = client.transaction().await.unwrap();
    let client = client.client();
    let make = "INSERT INTO engine.workloads (id, image) VALUES ($1, 'x')";
    client.execute(make, &[&"app-with-previews"]).await.unwrap();
    let mut made = Vec::new();
    for (number, days) in [(1, 0), (2, MAX_IDLE_DAYS), (3, MAX_IDLE_DAYS - 1)] {
        let commit = "a".repeat(40);
        let event = Event { number, title: "t", commit: &commit, at: 1 };
        let row = previews::save(client, "app-with-previews", &event, "open", None).await.unwrap();
        let id = format!("pull-preview-{row}");
        client.execute(make, &[&id]).await.unwrap();
        previews::attach(client, row, &id).await.unwrap();
        let sql =
            "UPDATE engine.previews SET pushed_at = now() - make_interval(days => $2, mins => 1)
                   WHERE id = $1";
        client.execute(sql, &[&row, &days]).await.unwrap();
        made.push(id);
    }
    assert_eq!(previews::housekeeping(client).await.unwrap(), 1);
    assert_eq!(previews::housekeeping(client).await.unwrap(), 0, "a second run finds nothing");
    let exists = async |id: &str| store::get_workload(client, id).await.unwrap().is_some();
    assert!(exists(&made[0]).await && !exists(&made[1]).await && exists(&made[2]).await);
    let known = previews::find(client, "app-with-previews", 2).await.unwrap().unwrap();
    assert_eq!(known.state, "expired");

    // Deleting the application, by whatever path, takes the rest along.
    assert!(store::delete_workload(client, "app-with-previews").await.unwrap());
    assert!(!exists(&made[0]).await && !exists(&made[2]).await);
}

#[tokio::test]
async fn a_removal_waits_for_an_event_in_progress_and_leaves_no_workload_behind() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut forge = contract::connect(&url).await.unwrap();
    contract::migrate(&mut forge).await.unwrap();
    let mut hand = contract::connect(&url).await.unwrap();
    let app = format!("race-{}", std::process::id());
    let make = "INSERT INTO engine.workloads (id, image) VALUES ($1, 'x')";
    forge.execute(make, &[&app]).await.unwrap();
    let push = "INSERT INTO engine.push_deploy (workload_id, secret) VALUES ($1, 'x')";
    forge.execute(push, &[&app]).await.unwrap();
    let commit = "a".repeat(40);
    let event = Event { number: 1, title: "t", commit: &commit, at: 1 };
    let row = previews::save(&forge, &app, &event, "refused", Some("node_full")).await.unwrap();

    // As `engine-api` does it for an event: the switch's row, the preview's row, its workload.
    let preview = format!("pull-preview-{row}");
    let busy = forge.transaction().await.unwrap();
    let lock = "SELECT 1 FROM engine.push_deploy WHERE workload_id = $1 FOR UPDATE";
    busy.execute(lock, &[&app]).await.unwrap();
    previews::save(busy.client(), &app, &event, "open", None).await.unwrap();
    let id = app.clone();
    let removal = tokio::spawn(async move { previews::remove(&mut hand, &id, 1).await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!removal.is_finished());
    busy.execute(make, &[&preview]).await.unwrap();
    previews::attach(busy.client(), row, &preview).await.unwrap();
    busy.commit().await.unwrap();
    assert!(removal.await.unwrap());
    assert!(store::get_workload(&forge, &preview).await.unwrap().is_none());
    store::delete_workload(&forge, &app).await.unwrap();
}
