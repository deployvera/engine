// SPDX-License-Identifier: FSL-1.1-ALv2
//! What the controller saw happen to containers (contract 31): crashes and out-of-memory kills,
//! the latest state of each container (`engine.instances`), and CPU/memory history. The
//! controller writes, the admin UI reads.

use tokio_postgres::{Client, Error};

/// A repeat within this long of the previous one belongs to the same crash loop.
pub const DEDUP_SECS: i64 = 600;
/// Width of one history bucket.
pub const BUCKET_SECS: i64 = 300;
pub const KEEP_SAMPLE_DAYS: i32 = 7;
pub const KEEP_EVENT_DAYS: i32 = 30;
pub const KEEP_EVENTS_PER_WORKLOAD: i64 = 200;
/// `engine.usage_samples.subject` of the server itself; no workload id is empty.
pub const SERVER: &str = "";

/// Start of the `size`-wide bucket `epoch` falls into.
pub fn bucket(epoch: i64, size: i64) -> i64 {
    epoch - epoch.rem_euclid(size)
}

/// One crash or out-of-memory kill. Adds to the running burst of that kind, or starts one. An
/// unknown workload (deleted meanwhile) is ignored.
pub async fn record(
    client: &Client,
    workload: &str,
    kind: &str,
    at: i64,
    exit_code: Option<i32>,
) -> Result<(), Error> {
    let at = at as f64;
    let window = DEDUP_SECS as f64;
    let repeated = client
        .execute(
            "UPDATE engine.workload_events
             SET count = count + 1, last_at = greatest(last_at, to_timestamp($3)), exit_code = $5
             WHERE id = (SELECT id FROM engine.workload_events
                         WHERE workload_id = $1 AND kind = $2 ORDER BY id DESC LIMIT 1)
               AND last_at >= to_timestamp($3::float8 - $4::float8)",
            &[&workload, &kind, &at, &window, &exit_code],
        )
        .await?;
    if repeated == 0 {
        client
            .execute(
                "INSERT INTO engine.workload_events (workload_id, kind, first_at, last_at, exit_code)
                 SELECT id, $2, to_timestamp($3), to_timestamp($3), $4
                 FROM engine.workloads WHERE id = $1",
                &[&workload, &kind, &at, &exit_code],
            )
            .await?;
    }
    Ok(())
}

/// Retention of both tables.
pub async fn prune(client: &Client) -> Result<(), Error> {
    client
        .execute(
            "DELETE FROM engine.usage_samples WHERE at < now() - make_interval(days => $1)",
            &[&KEEP_SAMPLE_DAYS],
        )
        .await?;
    client
        .execute(
            "DELETE FROM engine.workload_events WHERE id IN (
                 SELECT id FROM (
                     SELECT id, last_at, row_number() OVER
                         (PARTITION BY workload_id ORDER BY id DESC) AS n
                     FROM engine.workload_events) e
                 WHERE n > $1 OR last_at < now() - make_interval(days => $2))",
            &[&KEEP_EVENTS_PER_WORKLOAD, &KEEP_EVENT_DAYS],
        )
        .await?;
    Ok(())
}

/// One measurement of a workload or the server.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub subject: String,
    /// Percent; `None` when there is nothing to compare with yet.
    pub cpu: Option<f32>,
    pub mem: i64,
    pub mem_limit: Option<i64>,
}

/// Folds one round of samples into the bucket `at` falls into, in one statement.
pub async fn add_samples(client: &Client, at: i64, samples: &[Sample]) -> Result<(), Error> {
    let at = bucket(at, BUCKET_SECS) as f64;
    let subjects: Vec<&str> = samples.iter().map(|s| s.subject.as_str()).collect();
    let cpus: Vec<Option<f32>> = samples.iter().map(|s| s.cpu).collect();
    let mems: Vec<i64> = samples.iter().map(|s| s.mem).collect();
    let limits: Vec<Option<i64>> = samples.iter().map(|s| s.mem_limit).collect();
    client
        .execute(
            "INSERT INTO engine.usage_samples AS u (subject, at, cpu, mem, mem_limit)
             SELECT s.subject, to_timestamp($1), s.cpu, s.mem, s.mem_limit
             FROM unnest($2::text[], $3::real[], $4::bigint[], $5::bigint[])
                  AS s(subject, cpu, mem, mem_limit)
             ON CONFLICT (subject, at) DO UPDATE SET
                 cpu = CASE WHEN EXCLUDED.cpu IS NULL THEN u.cpu
                            ELSE (coalesce(u.cpu, EXCLUDED.cpu) * u.n + EXCLUDED.cpu) / (u.n + 1) END,
                 mem = greatest(u.mem, EXCLUDED.mem),
                 mem_limit = EXCLUDED.mem_limit,
                 n = u.n + 1",
            &[&at, &subjects, &cpus, &mems, &limits],
        )
        .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub at: i64,
    pub cpu: Option<f64>,
    pub mem: f64,
    pub mem_limit: Option<i64>,
}

/// The last `hours` of one subject in steps of `step` seconds (average cpu, peak memory).
pub async fn series(
    client: &Client,
    subject: &str,
    hours: i32,
    step: i64,
) -> Result<Vec<Point>, Error> {
    let step_f = step as f64;
    let rows = client
        .query(
            "SELECT (floor(extract(epoch FROM at)::float8 / $3::float8) * $3::float8),
                    avg(cpu)::float8, max(mem)::float8, max(mem_limit)
             FROM engine.usage_samples
             WHERE subject = $1 AND at > now() - make_interval(hours => $2)
             GROUP BY 1 ORDER BY 1",
            &[&subject, &hours, &step_f],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Point {
            at: row.get::<_, f64>(0) as i64,
            cpu: row.get(1),
            mem: row.get(2),
            mem_limit: row.get(3),
        })
        .collect())
}

/// One container of an engine workload, as the last round saw it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Instance {
    pub id: String,
    pub workload: String,
    pub name: String,
    pub image: String,
    /// Docker's word: `running`, `restarting`, `exited`, ...
    pub state: String,
    /// `healthy`, `unhealthy`, `starting` or none.
    pub health: Option<String>,
    /// Unix time since which the state has been the same (read only).
    pub since: i64,
}

/// Replaces this node's rows, keeping the time of a state that did not change. One statement, so a
/// reader never sees a half written round.
pub async fn put_instances(client: &Client, instances: &[Instance]) -> Result<(), Error> {
    let column = |get: fn(&Instance) -> &str| instances.iter().map(get).collect::<Vec<_>>();
    let ids = column(|i| &i.id);
    let workloads = column(|i| &i.workload);
    let names = column(|i| &i.name);
    let images = column(|i| &i.image);
    let states = column(|i| &i.state);
    let health: Vec<Option<&str>> = instances.iter().map(|i| i.health.as_deref()).collect();
    client
        .execute(
            "WITH seen AS (
                 INSERT INTO engine.instances AS i
                     (node_id, id, workload_id, name, image, state, health)
                 SELECT 'local', s.* FROM unnest($1::text[], $2::text[], $3::text[], $4::text[],
                     $5::text[], $6::text[]) AS s(id, workload_id, name, image, state, health)
                 ON CONFLICT (node_id, id) DO UPDATE SET
                     workload_id = EXCLUDED.workload_id, name = EXCLUDED.name,
                     image = EXCLUDED.image, state = EXCLUDED.state, health = EXCLUDED.health,
                     updated_at = CASE WHEN i.state = EXCLUDED.state
                                        AND i.health IS NOT DISTINCT FROM EXCLUDED.health
                                       THEN i.updated_at ELSE now() END)
             DELETE FROM engine.instances WHERE node_id = 'local' AND NOT (id = ANY($1))",
            &[&ids, &workloads, &names, &images, &states, &health],
        )
        .await?;
    Ok(())
}

pub async fn instances(client: &Client) -> Result<Vec<Instance>, Error> {
    let rows = client
        .query(
            "SELECT id, coalesce(workload_id, ''), name, image, state, health,
                    extract(epoch FROM updated_at)::bigint FROM engine.instances
             WHERE node_id = 'local'",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Instance {
            id: row.get(0),
            workload: row.get(1),
            name: row.get(2),
            image: row.get(3),
            state: row.get(4),
            health: row.get(5),
            since: row.get(6),
        })
        .collect())
}

/// The newest burst of each kind of each workload that happened in the last `seconds`.
#[derive(Debug, Clone, PartialEq)]
pub struct Burst {
    pub workload: String,
    pub kind: String,
    pub first_at: i64,
    pub last_at: i64,
    pub count: i32,
    pub exit_code: Option<i32>,
}

/// Bursts newest first; `workload` narrows to one.
pub async fn bursts(
    client: &Client,
    workload: Option<&str>,
    seconds: i64,
    limit: i64,
) -> Result<Vec<Burst>, Error> {
    let seconds = seconds as f64;
    let rows = client
        .query(
            "SELECT workload_id, kind, extract(epoch FROM first_at)::bigint,
                    extract(epoch FROM last_at)::bigint, count, exit_code
             FROM engine.workload_events
             WHERE ($1::text IS NULL OR workload_id = $1)
               AND last_at > now() - make_interval(secs => $2)
             ORDER BY last_at DESC LIMIT $3",
            &[&workload, &seconds, &limit],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Burst {
            workload: row.get(0),
            kind: row.get(1),
            first_at: row.get(2),
            last_at: row.get(3),
            count: row.get(4),
            exit_code: row.get(5),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_falls_into_the_bucket_it_starts() {
        assert_eq!(bucket(0, 300), 0);
        assert_eq!(bucket(299, 300), 0);
        assert_eq!(bucket(300, 300), 300);
        assert_eq!(bucket(1_700_000_123, 1800), 1_699_999_200);
        assert_eq!(bucket(-1, 300), -300);
    }
}
