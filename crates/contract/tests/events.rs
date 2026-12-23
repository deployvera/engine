// SPDX-License-Identifier: FSL-1.1-ALv2
//! Runs against a real Postgres when `ENGINE_TEST_DATABASE_URL` is set (CI sets it).

use contract::events::{self, Instance, Sample};
use contract::model::Spec;
use contract::store::{self, NewWorkload};

#[tokio::test]
async fn a_crash_loop_is_one_row_and_samples_fold_into_buckets() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let id = format!("e{nonce:x}");
    let new = NewWorkload {
        id: id.clone(),
        source: None,
        port: None,
        hosts: vec![],
        spec: Spec::default(),
        replicas: 1,
        node_id: None,
    };
    store::create_workload(&client, &new).await.unwrap();
    let now = nonce as i64;
    for n in 0..18 {
        events::record(&client, &id, "crash", now - 2000 + n * 30, Some(1)).await.unwrap();
    }
    // Long quiet, then again: a second burst.
    events::record(&client, &id, "crash", now, Some(2)).await.unwrap();
    events::record(&client, &id, "oom", now, None).await.unwrap();
    events::record(&client, "no-such-workload", "crash", now, None).await.unwrap();
    let found = events::bursts(&client, Some(&id), 86_400, 10).await.unwrap();
    let mut counts: Vec<(String, i32)> = found.iter().map(|b| (b.kind.clone(), b.count)).collect();
    counts.sort();
    assert_eq!(counts, [("crash".into(), 1), ("crash".into(), 18), ("oom".into(), 1)]);

    let sample = |cpu, mem| Sample { subject: id.clone(), cpu, mem, mem_limit: Some(1000) };
    let at = events::bucket(now - 600, events::BUCKET_SECS);
    events::add_samples(&client, at + 10, &[sample(None, 100)]).await.unwrap();
    events::add_samples(&client, at + 70, &[sample(Some(10.0), 300)]).await.unwrap();
    events::add_samples(&client, at + 130, &[sample(Some(30.0), 200)]).await.unwrap();
    let series = events::series(&client, &id, 24, events::BUCKET_SECS).await.unwrap();
    assert_eq!(series.len(), 1);
    assert_eq!((series[0].at, series[0].mem, series[0].mem_limit), (at, 300.0, Some(1000)));
    // The first sample had no cpu: the average starts with the second.
    assert!(series[0].cpu.is_some_and(|cpu| cpu > 10.0 && cpu < 30.0), "{series:?}");

    let one = Instance {
        id: format!("c{id}"),
        workload: id.clone(),
        name: format!("engine-{id}-r1"),
        image: "i".into(),
        state: "running".into(),
        ..Instance::default()
    };
    events::put_instances(&client, std::slice::from_ref(&one)).await.unwrap();
    let first = events::instances(&client).await.unwrap();
    let since = first.iter().find(|i| i.id == one.id).unwrap().since;
    events::put_instances(&client, std::slice::from_ref(&one)).await.unwrap();
    let again = events::instances(&client).await.unwrap();
    assert_eq!(again.iter().find(|i| i.id == one.id).unwrap().since, since);
    events::put_instances(&client, &[]).await.unwrap();
    assert!(events::instances(&client).await.unwrap().iter().all(|i| i.id != one.id));
    events::prune(&client).await.unwrap();
    assert!(store::delete_workload(&client, &id).await.unwrap());
}
