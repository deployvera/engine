// SPDX-License-Identifier: AGPL-3.0-only
//! TLS against a Postgres started with `ssl=on` and a test CA (CI does that on port 5433):
//! `ENGINE_TEST_TLS_DATABASE_URL` (with `sslmode=require`), `ENGINE_TEST_TLS_CA_FILE`, optionally
//! `ENGINE_TEST_OTHER_CA_FILE` (an unrelated CA), and `ENGINE_DATABASE_CA_FILE` for `listen`.

use contract::{TlsSettings, connect_with};

#[tokio::test]
async fn verifies_the_server_certificate_against_the_given_ca() {
    let (Ok(url), Ok(ca)) =
        (std::env::var("ENGINE_TEST_TLS_DATABASE_URL"), std::env::var("ENGINE_TEST_TLS_CA_FILE"))
    else {
        eprintln!("ENGINE_TEST_TLS_DATABASE_URL or ENGINE_TEST_TLS_CA_FILE not set, skipped");
        return;
    };

    // Trusted CA: the connection works and Postgres confirms it is encrypted.
    let trusted = TlsSettings { ca_file: Some(ca.clone().into()), allow_plaintext: false };
    let client = connect_with(&url, &trusted).await.unwrap();
    let row = client
        .query_one("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()", &[])
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0), "the session is not encrypted");

    // The system roots do not know the test CA: connecting must fail, never fall back.
    let untrusted = TlsSettings { ca_file: None, allow_plaintext: false };
    let refused = connect_with(&url, &untrusted).await;
    assert!(refused.is_err(), "a certificate from an unknown CA was accepted");

    // A CA that did not sign the server certificate is refused too (the roots file below holds
    // an unrelated certificate; any PEM that is not the test CA will do).
    let other = std::env::var("ENGINE_TEST_OTHER_CA_FILE");
    if let Ok(other) = other {
        let wrong = TlsSettings { ca_file: Some(other.into()), allow_plaintext: false };
        assert!(connect_with(&url, &wrong).await.is_err());
    }

    // listen() applies the same policy (it reads ENGINE_DATABASE_CA_FILE, which CI sets to the
    // test CA) and delivers notifications over TLS.
    let (client, mut notified) = contract::listen(&url).await.unwrap();
    client.batch_execute("LISTEN engine_tls_test").await.unwrap();
    client.batch_execute("NOTIFY engine_tls_test").await.unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), notified.recv()).await;
    assert!(first.unwrap().is_some());
}
