// SPDX-License-Identifier: FSL-1.1-ALv2
//! The edge options of a workload (`spec.edge`) reach exactly the routes of that workload, from the
//! database to the Caddy document (`ENGINE_TEST_DATABASE_URL`; CI sets it).

use contract::model::{BasicAuth, Edge, Spec};
use contract::store::{self, NewWorkload};
use edge::caddy::{self, Options};

const HASH: &str = "$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy";

#[tokio::test]
async fn only_the_hosts_of_a_workload_with_edge_options_get_them() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let (locked, open) = (format!("l{nonce:x}"), format!("o{nonce:x}"));
    let hosts = |id: &str| vec![format!("{id}.edge-opts.example")];
    for (id, edge) in [
        (
            &locked,
            Edge {
                noindex: true,
                noindex_hosts: vec![],
                basic_auth: Some(BasicAuth { username: "u".into(), password_hash: HASH.into() }),
                ..Default::default()
            },
        ),
        (&open, Edge::default()),
    ] {
        store::create_workload(
            &db,
            &NewWorkload {
                id: id.clone(),
                source: None,
                port: Some(8080),
                hosts: hosts(id),
                spec: Spec { edge, ..Spec::default() },
                replicas: 1,
                node_id: None,
            },
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO engine.routes (host, upstreams, workload_id)
             VALUES ($1, ARRAY['127.0.0.1:9']::text[], $2)",
            &[&hosts(id)[0], id],
        )
        .await
        .unwrap();
    }

    let routes = edge::load_routes(&db).await.unwrap();
    let find = |id: &str| routes.iter().find(|route| route.host == hosts(id)[0]).unwrap();
    assert!(find(&locked).edge.noindex && find(&locked).edge.basic_auth.is_some());
    assert_eq!(find(&open).edge, Edge::default());

    let options = Options {
        listen: vec![":8080".into()],
        automatic_https: false,
        on_demand_ask: None,
        internal_ca: false,
        hop: None,
        ..Default::default()
    };
    let (document, skipped) = caddy::render(&routes, &options);
    assert!(!skipped.iter().any(|host| host.contains("edge-opts")));
    let text = document["apps"]["http"]["servers"]["engine"]["routes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|route| {
            route["match"][0]["host"][0]
                .as_str()
                .is_some_and(|host| host.ends_with(".edge-opts.example"))
        })
        .map(|route| (route["match"][0]["host"][0].as_str().unwrap().to_owned(), route.to_string()))
        .collect::<Vec<_>>();
    for (host, json) in text {
        let expect = host == hosts(&locked)[0];
        assert_eq!(json.contains("X-Robots-Tag"), expect, "{host}");
        assert_eq!(json.contains("http_basic"), expect, "{host}");
    }

    // `spec.www_redirect` reaches the route of the other name only.
    let id = format!("w{nonce:x}");
    let pair = [format!("{id}.edge-opts.example"), format!("www.{id}.edge-opts.example")];
    db.execute(
        "INSERT INTO engine.workloads (id, image, hosts, spec)
         VALUES ($1, '', $2, '{\"www_redirect\": \"non-www\"}')",
        &[&id, &pair.to_vec()],
    )
    .await
    .unwrap();
    for host in &pair {
        db.execute(
            "INSERT INTO engine.routes (host, upstreams, workload_id)
             VALUES ($1, ARRAY['127.0.0.1:9']::text[], $2)",
            &[host, &id],
        )
        .await
        .unwrap();
    }
    let routes = edge::load_routes(&db).await.unwrap();
    let target = |host: &str| routes.iter().find(|r| r.host == host).unwrap().redirect.clone();
    assert_eq!(target(&pair[0]), None);
    assert_eq!(target(&pair[1]), Some(pair[0].clone()));

    for id in [&locked, &open, &id] {
        assert!(store::delete_workload(&db, id).await.unwrap());
    }
}
