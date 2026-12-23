// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scheduled tasks: claim the ticks that are due, run the queued runs inside the workload's
//! running container, record what happened.
//!
//! A tick is the current minute only, so nothing missed while the controller was down is
//! replayed. One statement claims it, and a unique index allows one queued or running run per
//! task.

use crate::runtime::{ComposeContainer, Instance, Runtime};
use crate::work::{Ctx, text};
use contract::cron::Cron;
use contract::store;
use contract::tasks::RUNS_KEPT;
use std::collections::HashSet;
use std::time::Duration;
use tokio_postgres::Client;

/// Runs at the same time on this node; the rest stay queued.
pub const MAX_RUNNING: i64 = 4;

/// A run that was just marked `running`.
#[derive(Debug)]
pub struct Due {
    run: i64,
    task: i64,
    workload: String,
    /// Compose workloads: whose container runs it.
    service: Option<String>,
    command: String,
    timeout: Duration,
}

#[derive(Debug, Default)]
pub struct Pass {
    pub runs: Vec<Due>,
    /// When to look again; `None` while no task is enabled.
    pub next_minute: Option<Duration>,
}

/// Claims the tick of `minute` (Unix time / 60) for one task and queues its run. `false` when the
/// tick was claimed already, the task is off, the workload is stopped or asleep, or a run of the
/// task is still open (that tick is dropped).
pub async fn claim_tick(client: &Client, task: i64, minute: i64) -> Result<bool, String> {
    let queued = client
        .execute(
            "WITH due AS (
                 UPDATE engine.scheduled_tasks t SET last_tick = $2
                 FROM engine.workloads w
                 WHERE t.id = $1 AND t.enabled AND (t.last_tick IS NULL OR t.last_tick < $2)
                   AND w.id = t.workload_id AND w.replicas > 0 AND NOT w.asleep
                 RETURNING t.id
             )
             INSERT INTO engine.task_runs (task_id, trigger, status)
             SELECT id, 'schedule', 'queued' FROM due
             ON CONFLICT (task_id) WHERE status IN ('queued', 'running') DO NOTHING",
            &[&task, &minute],
        )
        .await
        .map_err(text)?;
    Ok(queued > 0)
}

/// Marks as many queued runs `running` as the node has room for.
pub async fn start_queued(client: &Client) -> Result<Vec<Due>, String> {
    let rows = client
        .query(
            "UPDATE engine.task_runs r SET status = 'running', started_at = now()
             FROM engine.scheduled_tasks t
             WHERE t.id = r.task_id AND r.id IN (
                 SELECT id FROM engine.task_runs WHERE status = 'queued' ORDER BY id
                 LIMIT (SELECT greatest($1 - count(*), 0) FROM engine.task_runs
                        WHERE status = 'running')
                 FOR UPDATE SKIP LOCKED)
             RETURNING r.id, t.id, t.workload_id, t.command, t.timeout_seconds, t.service",
            &[&MAX_RUNNING],
        )
        .await
        .map_err(text)?;
    Ok(rows
        .iter()
        .map(|row| Due {
            run: row.get(0),
            task: row.get(1),
            workload: row.get(2),
            service: row.get(5),
            command: row.get(3),
            timeout: Duration::from_secs(row.get::<_, i32>(4).unsigned_abs().into()),
        })
        .collect())
}

pub async fn pass(client: &Client) -> Result<Pass, String> {
    // The database's clock and calendar, in UTC.
    let rows = client
        .query(
            "SELECT t.id, t.cron, n.tick, extract(minute FROM n.utc)::int,
                    extract(hour FROM n.utc)::int, extract(day FROM n.utc)::int,
                    extract(month FROM n.utc)::int, extract(dow FROM n.utc)::int,
                    extract(second FROM n.utc)::float8
             FROM engine.scheduled_tasks t,
                  (SELECT now() AT TIME ZONE 'UTC' AS utc,
                          floor(extract(epoch FROM now()) / 60)::bigint AS tick) n
             WHERE t.enabled AND t.cron <> ''",
            &[],
        )
        .await
        .map_err(text)?;
    let mut next_minute = None;
    for row in &rows {
        next_minute = Some(Duration::from_secs_f64((60.5 - row.get::<_, f64>(8)).max(0.5)));
        let field = |i: usize| row.get::<_, i32>(i).unsigned_abs();
        let cron = Cron::parse(row.get(1));
        if cron.is_ok_and(|c| c.matches(field(3), field(4), field(5), field(6), field(7))) {
            claim_tick(client, row.get(0), row.get(2)).await?;
        }
    }
    Ok(Pass { runs: start_queued(client).await?, next_minute })
}

/// Workloads with a task waiting or running: scale to zero must not stop them.
pub async fn busy_workloads(client: &Client) -> Result<HashSet<String>, String> {
    let rows = client
        .query(
            "SELECT t.workload_id FROM engine.task_runs r
             JOIN engine.scheduled_tasks t ON t.id = r.task_id
             WHERE r.status IN ('queued', 'running')",
            &[],
        )
        .await
        .map_err(text)?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// The end of one run: status, output, and the history trimmed.
async fn finish(
    client: &Client,
    due: &Due,
    exit_code: Option<i64>,
    output: &str,
    error: Option<&str>,
) -> Result<(), String> {
    let status = if error.is_none() { "succeeded" } else { "failed" };
    client
        .execute(
            "UPDATE engine.task_runs SET status = $2, exit_code = $3, output = $4, error = $5,
                 finished_at = now() WHERE id = $1",
            &[&due.run, &status, &exit_code, &output, &error],
        )
        .await
        .map_err(text)?;
    client
        .execute(
            "DELETE FROM engine.task_runs WHERE task_id = $1 AND status IN ('succeeded', 'failed')
               AND id NOT IN (SELECT id FROM engine.task_runs WHERE task_id = $1
                              ORDER BY id DESC LIMIT $2)",
            &[&due.task, &RUNS_KEPT],
        )
        .await
        .map_err(text)?;
    Ok(())
}

fn tag(task: i64) -> String {
    format!("task-{task}")
}

pub async fn run<R: Runtime>(ctx: &Ctx<'_, R>, due: Due) {
    let outcome = execute(ctx, &due).await;
    let recorded = match &outcome {
        Ok(done) => {
            let error = match done.exit_code {
                Some(0) => None,
                Some(code) => Some(format!("exited with code {code}")),
                None => Some(format!("did not finish within {} s", due.timeout.as_secs())),
            };
            finish(ctx.client, &due, done.exit_code, &done.output, error.as_deref()).await
        }
        Err(reason) => finish(ctx.client, &due, None, "", Some(reason)).await,
    };
    if let Err(error) = recorded {
        eprintln!("cannot record run {} of {}: {error}", due.run, due.workload);
    }
}

async fn execute<R: Runtime>(ctx: &Ctx<'_, R>, due: &Due) -> Result<crate::runtime::Exec, String> {
    let current = store::get_workload(ctx.client, &due.workload)
        .await
        .map_err(text)?
        .and_then(|workload| workload.current_release);
    let id = match &due.service {
        // A stack is replaced in place: whatever runs under this name is the current one.
        Some(service) => {
            let stack = ctx.runtime.compose_containers().await?;
            let mine = |c: &ComposeContainer| {
                c.running && c.workload == due.workload && &c.service == service
            };
            let found = stack.into_iter().find(mine);
            found.ok_or_else(|| format!("the service {service} has no running container"))?.id
        }
        None => {
            let instances = ctx.runtime.list().await?;
            let mine = |i: &Instance| {
                i.running && i.workload == due.workload && Some(i.release) == current
            };
            instances.into_iter().find(mine).ok_or("no running container")?.id
        }
    };
    ctx.runtime.exec(&id, &due.command, &tag(due.task), due.timeout).await
}

/// Runs a stopped controller left open cannot be picked up again: they are closed, and what may
/// still run in a container is killed so that the next tick cannot overlap it.
pub async fn recover<R: Runtime>(ctx: &Ctx<'_, R>) -> Result<(), String> {
    let rows = ctx
        .client
        .query(
            "UPDATE engine.task_runs r SET status = 'failed', finished_at = now(),
                 error = 'interrupted by a controller restart'
             FROM engine.scheduled_tasks t
             WHERE t.id = r.task_id AND r.status IN ('queued', 'running')
             RETURNING t.id, t.workload_id",
            &[],
        )
        .await
        .map_err(text)?;
    if rows.is_empty() {
        return Ok(());
    }
    let instances = ctx.runtime.list().await.unwrap_or_default();
    let stacks = ctx.runtime.compose_containers().await.unwrap_or_default();
    let running: Vec<(&str, &str)> = instances
        .iter()
        .filter(|i| i.running)
        .map(|i| (i.workload.as_str(), i.id.as_str()))
        .chain(stacks.iter().filter(|c| c.running).map(|c| (c.workload.as_str(), c.id.as_str())))
        .collect();
    for row in rows {
        let (task, workload): (i64, String) = (row.get(0), row.get(1));
        for (_, container) in running.iter().filter(|(of, _)| *of == workload) {
            ctx.runtime.kill_tagged(container, &tag(task)).await;
        }
    }
    Ok(())
}
