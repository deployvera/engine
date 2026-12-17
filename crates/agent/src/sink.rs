// SPDX-License-Identifier: AGPL-3.0-only
//! Database sink: mirrors container state into `engine.instances` (see docs/schema.md).

use crate::state::Change;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_postgres::{Client, Error};

const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Messages kept while the database is unreachable; the oldest are dropped beyond this.
const MAX_PENDING: usize = 10_000;

const UPSERT: &str =
    "INSERT INTO engine.instances (node_id, id, name, image, state, exit_code, health)
     VALUES ($1, $2, $3, $4, $5, $6, $7)
     ON CONFLICT (node_id, id) DO UPDATE SET name = $3, image = $4, state = $5,
         exit_code = $6, health = $7, updated_at = now()";
const DELETE: &str = "DELETE FROM engine.instances WHERE node_id = $1 AND id = $2";
const PRUNE: &str = "DELETE FROM engine.instances WHERE node_id = $1 AND id <> ALL($2)";

#[derive(Debug, Clone)]
pub enum Message {
    Change(Change),
    /// Everything of this node that is not in the list is gone (sent after each snapshot).
    Prune(Vec<String>),
}

/// Writes messages in order until the channel closes and everything is flushed. While the
/// database is down, messages queue up in memory and are retried.
pub async fn run(mut receiver: UnboundedReceiver<Message>, url: String, node_id: String) {
    let mut pending: VecDeque<Message> = VecDeque::new();
    let mut client: Option<Client> = None;
    loop {
        if pending.is_empty() {
            match receiver.recv().await {
                Some(message) => pending.push_back(message),
                None => return,
            }
        }
        while let Ok(message) = receiver.try_recv() {
            pending.push_back(message);
        }
        while pending.len() > MAX_PENDING {
            pending.pop_front();
        }
        if client.as_ref().is_none_or(Client::is_closed) {
            client = match connect(&url).await {
                Ok(connected) => Some(connected),
                Err(error) => {
                    eprintln!("database not ready: {error}");
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
            };
        }
        let Some(connected) = client.as_ref() else { continue };
        match write(connected, &node_id, &pending).await {
            Ok(()) => pending.clear(),
            Err(error) => {
                eprintln!("database write failed, will retry: {error}");
                client = None;
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    }
}

async fn connect(url: &str) -> Result<Client, String> {
    let client = contract::connect(url).await.map_err(|error| error.to_string())?;
    contract::check(&client).await?;
    Ok(client)
}

async fn write(client: &Client, node_id: &str, pending: &VecDeque<Message>) -> Result<(), Error> {
    for message in pending {
        match message {
            Message::Change(change) if change.state == "removed" => {
                client.execute(DELETE, &[&node_id, &change.id]).await?;
            }
            Message::Change(change) => {
                let params: [&(dyn tokio_postgres::types::ToSql + Sync); 7] = [
                    &node_id,
                    &change.id,
                    &change.name,
                    &change.image,
                    &change.state,
                    &change.exit_code,
                    &change.health,
                ];
                client.execute(UPSERT, &params).await?;
            }
            Message::Prune(ids) => {
                client.execute(PRUNE, &[&node_id, ids]).await?;
            }
        }
    }
    Ok(())
}
