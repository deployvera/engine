// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator's projects (contract 35): a name, and which workload sits in which environment of
//! it. Only the admin UI reads or writes them; nothing about running a workload depends on them.

use crate::store::Error;
use std::collections::HashMap;
use tokio_postgres::Client;

/// What a workload gets when no environment is named.
pub const DEFAULT_ENVIRONMENT: &str = "Canlı";
pub const MAX_NAME_CHARS: usize = 60;
pub const MAX_ENVIRONMENT_CHARS: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub workloads: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub project: i64,
    pub environment: String,
}

fn label(text: &str, max: usize, what: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > max || text.chars().any(char::is_control) {
        return Err(format!("{what} 1 ile {max} karakter arasında olmalı"));
    }
    Ok(text.to_owned())
}

/// The name as it is stored.
pub fn name(text: &str) -> Result<String, String> {
    label(text, MAX_NAME_CHARS, "Proje adı")
}

/// The environment as it is stored; empty is [`DEFAULT_ENVIRONMENT`].
pub fn environment(text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Ok(DEFAULT_ENVIRONMENT.to_owned());
    }
    label(text, MAX_ENVIRONMENT_CHARS, "Ortam adı")
}

pub async fn list(client: &Client) -> Result<Vec<Project>, Error> {
    let rows = client
        .query(
            "SELECT p.id, p.name, count(w.workload_id) FROM engine.projects p
             LEFT JOIN engine.workload_projects w ON w.project_id = p.id
             GROUP BY p.id ORDER BY lower(p.name), p.id",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Project { id: row.get(0), name: row.get(1), workloads: row.get(2) })
        .collect())
}

/// A unique violation: the name is taken.
pub async fn create(client: &Client, name: &str) -> Result<i64, Error> {
    let sql = "INSERT INTO engine.projects (name) VALUES ($1) RETURNING id";
    Ok(client.query_one(sql, &[&name]).await?.get(0))
}

/// `false`: no such project. A unique violation: the name is taken.
pub async fn rename(client: &Client, id: i64, name: &str) -> Result<bool, Error> {
    let sql = "UPDATE engine.projects SET name = $2 WHERE id = $1";
    Ok(client.execute(sql, &[&id, &name]).await? > 0)
}

/// `false`: no such project. A foreign key violation: it still holds workloads.
pub async fn delete(client: &Client, id: i64) -> Result<bool, Error> {
    Ok(client.execute("DELETE FROM engine.projects WHERE id = $1", &[&id]).await? > 0)
}

/// Where every placed workload is, by workload id.
pub async fn places(client: &Client) -> Result<HashMap<String, Place>, Error> {
    let sql = "SELECT workload_id, project_id, environment FROM engine.workload_projects";
    let rows = client.query(sql, &[]).await?;
    Ok(rows
        .iter()
        .map(|row| (row.get(0), Place { project: row.get(1), environment: row.get(2) }))
        .collect())
}

/// Puts the workload in a project, or with `None` in no project. A foreign key violation: no such
/// project or workload.
pub async fn place(client: &Client, workload: &str, place: Option<&Place>) -> Result<(), Error> {
    match place {
        Some(place) => {
            client
                .execute(
                    "INSERT INTO engine.workload_projects (workload_id, project_id, environment)
                     VALUES ($1, $2, $3) ON CONFLICT (workload_id) DO UPDATE
                     SET project_id = EXCLUDED.project_id, environment = EXCLUDED.environment",
                    &[&workload, &place.project, &place.environment],
                )
                .await?;
        }
        None => {
            let sql = "DELETE FROM engine.workload_projects WHERE workload_id = $1";
            client.execute(sql, &[&workload]).await?;
        }
    }
    Ok(())
}
