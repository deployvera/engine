// SPDX-License-Identifier: FSL-1.1-ALv2
//! Shared variables (contract 24): sets defined once and used by the workloads they are attached
//! to. A workload's own variable of the same name wins; between two sets the first name wins.
//! [`crate::store::env_pairs`] and [`crate::store::build_pairs`] merge them.

use crate::model::{EnvScope, EnvVar};
use crate::secret;
use crate::store::Error;
use tokio_postgres::Client;

pub const MAX_SETS: i64 = 50;
pub const MAX_VARS: i64 = 100;

/// What a set's values are sealed as (a workload id cannot hold a colon).
pub(crate) fn sealed_as(set: &str) -> String {
    format!("envset:{set}")
}

/// Names and scopes; never the values.
#[derive(Debug, Clone, Default)]
pub struct Set {
    pub name: String,
    pub vars: Vec<(String, EnvScope)>,
    pub workloads: Vec<String>,
}

fn scope(text: &str) -> Result<EnvScope, Error> {
    EnvScope::parse(text).ok_or_else(|| Error::Data(format!("unknown environment scope {text:?}")))
}

pub async fn list(client: &Client) -> Result<Vec<Set>, Error> {
    let rows = client
        .query(
            "SELECT s.name,
                    ARRAY(SELECT v.key FROM engine.env_set_vars v
                          WHERE v.set_name = s.name ORDER BY v.key),
                    ARRAY(SELECT v.scope FROM engine.env_set_vars v
                          WHERE v.set_name = s.name ORDER BY v.key),
                    ARRAY(SELECT a.workload_id FROM engine.workload_env_sets a
                          WHERE a.set_name = s.name ORDER BY a.workload_id)
             FROM engine.env_sets s ORDER BY s.name",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let keys: Vec<String> = row.get(1);
            let scopes: Vec<String> = row.get(2);
            let vars = keys
                .into_iter()
                .zip(&scopes)
                .map(|(key, text)| Ok((key, scope(text)?)))
                .collect::<Result<_, Error>>()?;
            Ok(Set { name: row.get(0), vars, workloads: row.get(3) })
        })
        .collect()
}

/// `false` when there are [`MAX_SETS`] already. A unique violation: the name is taken.
pub async fn create(client: &Client, name: &str) -> Result<bool, Error> {
    let made = client
        .execute(
            "INSERT INTO engine.env_sets (name)
             SELECT $1::text WHERE (SELECT count(*) FROM engine.env_sets) < $2",
            &[&name, &MAX_SETS],
        )
        .await?;
    Ok(made > 0)
}

/// A foreign key violation: a workload still uses it.
pub async fn delete(client: &Client, name: &str) -> Result<bool, Error> {
    Ok(client.execute("DELETE FROM engine.env_sets WHERE name = $1", &[&name]).await? > 0)
}

/// The workloads of `$1` changed, like after a change of their own variables.
const BUMP: &str = "WITH bumped AS (
    UPDATE engine.workloads SET generation = generation + 1, updated_at = now()
    WHERE id IN (SELECT workload_id FROM engine.workload_env_sets WHERE set_name = $1))";

/// Adds or changes one variable. `false`: no such set, or it holds [`MAX_VARS`] others.
pub async fn set_var(client: &Client, set: &str, var: &EnvVar) -> Result<bool, Error> {
    let value = secret::seal(&sealed_as(set), &var.key, &var.value).map_err(Error::Data)?;
    let sql = format!(
        "{BUMP}
         INSERT INTO engine.env_set_vars (set_name, key, value, scope)
         SELECT name, $2::text, $3::text, $4::text FROM engine.env_sets
         WHERE name = $1
           AND (SELECT count(*) FROM engine.env_set_vars WHERE set_name = $1 AND key <> $2) < $5
         ON CONFLICT (set_name, key) DO UPDATE SET value = EXCLUDED.value, scope = EXCLUDED.scope"
    );
    let changed =
        client.execute(&sql, &[&set, &var.key, &value, &var.scope.as_str(), &MAX_VARS]).await?;
    Ok(changed > 0)
}

pub async fn remove_var(client: &Client, set: &str, key: &str) -> Result<bool, Error> {
    let sql = format!("{BUMP} DELETE FROM engine.env_set_vars WHERE set_name = $1 AND key = $2");
    Ok(client.execute(&sql, &[&set, &key]).await? > 0)
}

/// Attaches (`on`) or detaches. A foreign key violation: no such set or workload.
pub async fn attach(client: &Client, workload: &str, set: &str, on: bool) -> Result<(), Error> {
    let change = if on {
        "INSERT INTO engine.workload_env_sets (workload_id, set_name) VALUES ($1, $2)
         ON CONFLICT DO NOTHING RETURNING workload_id"
    } else {
        "DELETE FROM engine.workload_env_sets WHERE workload_id = $1 AND set_name = $2
         RETURNING workload_id"
    };
    let sql = format!(
        "WITH changed AS ({change})
         UPDATE engine.workloads SET generation = generation + 1, updated_at = now()
         WHERE id IN (SELECT workload_id FROM changed)"
    );
    client.execute(&sql, &[&workload, &set]).await?;
    Ok(())
}
