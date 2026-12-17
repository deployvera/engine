// SPDX-License-Identifier: AGPL-3.0-only
//! `engine-agent`: prints container state changes as JSON lines on stdout (errors on stderr).
//!
//! Configuration (environment):
//! - `DOCKER_HOST`: Docker endpoint (default: the local socket).
//! - `ENGINE_DATABASE_URL` and `ENGINE_NODE_ID`: set both to also mirror state into Postgres.

use agent::sink::{self, Message};
use agent::{docker, state::Change, state::Containers};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

const RECONNECT_DELAY: Duration = Duration::from_secs(2);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), bollard::errors::Error> {
    let sender = match start_sink() {
        Ok(sender) => sender,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let publish = |change: Change| {
        print(&change);
        if let Some(sender) = &sender {
            let _ = sender.send(Message::Change(change));
        }
    };

    let client = bollard::Docker::connect_with_local_defaults()?;
    let mut containers = Containers::default();
    loop {
        // Taken before the list: events between the list and the stream are replayed.
        let since = docker::unix_now();
        match docker::snapshot(&client).await {
            Ok(snapshot) => {
                containers.replace(since, snapshot).into_iter().for_each(publish);
                if let Some(sender) = &sender {
                    let _ = sender.send(Message::Prune(containers.ids()));
                }
            }
            Err(error) => {
                eprintln!("could not list containers: {error}");
                tokio::time::sleep(RECONNECT_DELAY).await;
                continue;
            }
        }
        tokio::select! {
            result = docker::follow(&client, &mut containers, since, publish) => match result {
                Ok(()) => eprintln!("event stream closed, reconnecting"),
                Err(error) => eprintln!("event stream failed ({error}), reconnecting"),
            },
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

/// Starts the database writer when configured. `Ok(None)`: stdout only.
fn start_sink() -> Result<Option<UnboundedSender<Message>>, String> {
    let url = std::env::var("ENGINE_DATABASE_URL").ok();
    let node_id = std::env::var("ENGINE_NODE_ID").ok();
    let (Some(url), Some(node_id)) = (url.clone(), node_id.clone()) else {
        if url.is_some() || node_id.is_some() {
            return Err("ENGINE_DATABASE_URL and ENGINE_NODE_ID must be set together".into());
        }
        return Ok(None);
    };
    let (sender, receiver) = unbounded_channel();
    tokio::spawn(sink::run(receiver, url, node_id));
    Ok(Some(sender))
}

fn print(change: &Change) {
    match serde_json::to_string(change) {
        Ok(line) => println!("{line}"),
        Err(error) => eprintln!("could not serialize change: {error}"),
    }
}
