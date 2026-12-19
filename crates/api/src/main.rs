// SPDX-License-Identifier: AGPL-3.0-only
//! `engine-api`: the management API of the engine.
//!
//! Configuration (environment):
//! - `ENGINE_DATABASE_URL` (required): Postgres holding the engine schema.
//! - `ENGINE_API_TOKEN` (required, at least 16 characters): bearer token every `/v1` call needs.
//! - `ENGINE_API_LISTEN`: listen address (default `127.0.0.1:8080`). The API has no TLS of its
//!   own: put it behind the edge or keep it on a private network.
//! - `ENGINE_ALLOW_LOCAL_SOURCES=true`: accept `file://` repositories (local trials only).

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = serve().await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn serve() -> Result<(), String> {
    let database_url =
        std::env::var("ENGINE_DATABASE_URL").map_err(|_| "ENGINE_DATABASE_URL is not set")?;
    let token = std::env::var("ENGINE_API_TOKEN").map_err(|_| "ENGINE_API_TOKEN is not set")?;
    let listen =
        std::env::var("ENGINE_API_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".to_owned());
    let allow_local = std::env::var("ENGINE_ALLOW_LOCAL_SOURCES").as_deref() == Ok("true");

    let state = api::AppState::new(&database_url, &token, allow_local)?;
    state.check_schema().await?;
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(|error| format!("cannot listen on {listen}: {error}"))?;
    eprintln!("management API listening on {listen}");
    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|error| error.to_string())
}
