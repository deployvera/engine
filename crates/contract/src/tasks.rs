// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scheduled tasks and saved commands of a workload, as a client sees them (contracts 18 and 32). A
//! saved command is a task without a cron line: it runs only when somebody asks. The controller claims the
//! ticks and runs the commands; its queries are in the controller crate.

use crate::WORK_CHANNEL;
use crate::cron::Cron;
use crate::model::{check_command, default_command_timeout, valid_service_name, valid_workload_id};
use crate::store::Error;
use serde::{Deserialize, Serialize};
use tokio_postgres::{Client, Row};

pub const MAX_TASKS_PER_WORKLOAD: i64 = 20;
/// Runs kept per task; older finished ones are deleted.
pub const RUNS_KEPT: i64 = 20;

fn enabled() -> bool {
    true
}

/// What a client writes; the name is in the path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskInput {
    /// Five fields, UTC. Empty: it runs only by hand.
    #[serde(default)]
    pub cron: String,
    pub command: String,
    #[serde(default = "default_command_timeout")]
    pub timeout_seconds: u64,
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Compose workloads: the service whose container runs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Task {
    pub name: String,
    #[serde(flatten)]
    pub input: TaskInput,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Run {
    pub id: i64,
    pub task: String,
    /// `schedule` or `manual`.
    pub trigger: String,
    /// `queued`, `running`, `succeeded` or `failed`.
    pub status: String,
    pub requested_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub exit_code: Option<i64>,
    /// The end of what the command printed.
    pub output: String,
    pub error: Option<String>,
}

/// Task names follow the rule of workload ids. No message repeats the command.
pub fn check(name: &str, input: &TaskInput) -> Result<(), String> {
    if !valid_workload_id(name) {
        return Err("the task name must be 1-40 lowercase letters, digits and hyphens, not \
                    starting or ending with a hyphen"
            .into());
    }
    if !input.cron.is_empty() {
        Cron::parse(&input.cron)?;
    }
    check_command(&input.command, input.timeout_seconds)
}

/// A Compose workload has several containers, so its task names one of its `services` (empty when
/// it was never deployed: then only the form of the name is checked).
pub fn check_service(
    compose: bool,
    services: &[String],
    service: Option<&str>,
) -> Result<(), String> {
    match service {
        None if compose => Err("a task of a Compose workload needs a service".into()),
        Some(_) if !compose => Err("service only applies to Compose workloads".into()),
        Some(name)
            if !valid_service_name(name)
                || !(services.is_empty() || services.iter().any(|s| s == name)) =>
        {
            Err("the Compose file has no such service".into())
        }
        _ => Ok(()),
    }
}

const TASK_COLUMNS: &str = "name, cron, command, timeout_seconds, enabled, service";

fn to_task(row: &Row) -> Task {
    Task {
        name: row.get("name"),
        input: TaskInput {
            cron: row.get("cron"),
            command: row.get("command"),
            timeout_seconds: row.get::<_, i32>("timeout_seconds").unsigned_abs().into(),
            enabled: row.get("enabled"),
            service: row.get("service"),
        },
    }
}

pub async fn list(client: &Client, workload_id: &str) -> Result<Vec<Task>, Error> {
    let sql = format!(
        "SELECT {TASK_COLUMNS} FROM engine.scheduled_tasks WHERE workload_id = $1 ORDER BY name"
    );
    Ok(client.query(&sql, &[&workload_id]).await?.iter().map(to_task).collect())
}

/// Creates or replaces a task (checked by the caller with [`check`]). `None` when it would be one
/// more than [`MAX_TASKS_PER_WORKLOAD`].
pub async fn put(
    client: &Client,
    workload_id: &str,
    name: &str,
    input: &TaskInput,
) -> Result<Option<Task>, Error> {
    let sql = format!(
        "WITH changed AS (
             INSERT INTO engine.scheduled_tasks
                 (workload_id, name, cron, command, timeout_seconds, enabled, service)
             SELECT $1::text, $2::text, $3::text, $4::text, $5::integer, $6::boolean, $8::text
             WHERE (SELECT count(*) FROM engine.scheduled_tasks
                    WHERE workload_id = $1 AND name <> $2) < $7
             ON CONFLICT (workload_id, name) DO UPDATE
                 SET cron = EXCLUDED.cron, command = EXCLUDED.command,
                     timeout_seconds = EXCLUDED.timeout_seconds, enabled = EXCLUDED.enabled,
                     service = EXCLUDED.service
             RETURNING {TASK_COLUMNS})
         SELECT {TASK_COLUMNS}, pg_notify('{WORK_CHANNEL}', '') FROM changed"
    );
    let timeout = i32::try_from(input.timeout_seconds).unwrap_or(i32::MAX);
    let row = client
        .query_opt(
            &sql,
            &[
                &workload_id,
                &name,
                &input.cron,
                &input.command,
                &timeout,
                &input.enabled,
                &MAX_TASKS_PER_WORKLOAD,
                &input.service,
            ],
        )
        .await?;
    Ok(row.as_ref().map(to_task))
}

/// `false` when there is no such task.
pub async fn set_enabled(
    client: &Client,
    workload_id: &str,
    name: &str,
    enabled: bool,
) -> Result<bool, Error> {
    let sql = format!(
        "WITH changed AS (
             UPDATE engine.scheduled_tasks SET enabled = $3
             WHERE workload_id = $1 AND name = $2 RETURNING 1)
         SELECT pg_notify('{WORK_CHANNEL}', '') FROM changed"
    );
    Ok(!client.query(&sql, &[&workload_id, &name, &enabled]).await?.is_empty())
}

/// Deletes the task and its history. A run in progress is not stopped. `false`: no such task.
pub async fn delete(client: &Client, workload_id: &str, name: &str) -> Result<bool, Error> {
    let gone = client
        .execute(
            "DELETE FROM engine.scheduled_tasks WHERE workload_id = $1 AND name = $2",
            &[&workload_id, &name],
        )
        .await?;
    Ok(gone > 0)
}

const RUN_COLUMNS: &str = "r.id, t.name AS task, r.trigger, r.status, r.exit_code, r.output, \
    r.error, \
    to_char(r.requested_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS requested_at, \
    to_char(r.started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS started_at, \
    to_char(r.finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS finished_at";

fn to_run(row: &Row) -> Run {
    Run {
        id: row.get("id"),
        task: row.get("task"),
        trigger: row.get("trigger"),
        status: row.get("status"),
        requested_at: row.get("requested_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        exit_code: row.get("exit_code"),
        output: row.get("output"),
        error: row.get("error"),
    }
}

/// Queues a run now. `None`: no such task. A unique violation: one is queued or running already.
pub async fn request_run(
    client: &Client,
    workload_id: &str,
    name: &str,
) -> Result<Option<Run>, Error> {
    let sql = format!(
        "WITH r AS (
             INSERT INTO engine.task_runs (task_id, trigger, status)
             SELECT id, 'manual', 'queued' FROM engine.scheduled_tasks
             WHERE workload_id = $1 AND name = $2
             RETURNING *)
         SELECT {RUN_COLUMNS}, pg_notify('{WORK_CHANNEL}', '')
         FROM r JOIN engine.scheduled_tasks t ON t.id = r.task_id"
    );
    Ok(client.query_opt(&sql, &[&workload_id, &name]).await?.as_ref().map(to_run))
}

/// Newest first; of one task, or of all the workload's tasks.
pub async fn runs(
    client: &Client,
    workload_id: &str,
    name: Option<&str>,
    limit: i64,
) -> Result<Vec<Run>, Error> {
    let sql = format!(
        "SELECT {RUN_COLUMNS}
         FROM engine.task_runs r JOIN engine.scheduled_tasks t ON t.id = r.task_id
         WHERE t.workload_id = $1 AND ($2::text IS NULL OR t.name = $2)
         ORDER BY r.id DESC LIMIT $3"
    );
    let rows = client.query(&sql, &[&workload_id, &name, &limit]).await?;
    Ok(rows.iter().map(to_run).collect())
}
