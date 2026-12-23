// SPDX-License-Identifier: FSL-1.1-ALv2
//! Answers `engine.database_jobs` (`contract::dbjobs`): the figures of a running database, and a
//! new password. A password goes to the container on stdin only, never in a process argument.

use crate::runtime::{Exec, Runtime};
use crate::work::{Ctx, text};
use contract::dbjobs::{Claimed, Kind, Stats};
use contract::model::{Database, DatabaseEngine, EnvScope, EnvVar, Workload};
use contract::store;
use std::io::{Seek, Write};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

pub async fn run<R: Runtime>(ctx: &Ctx<'_, R>, job: Claimed) {
    // Set once a command that changes the password was started: from then on the new one may be
    // the server's, so it is kept unless the job succeeds.
    let mut sent = false;
    let outcome = match job.kind {
        Kind::Stats => figures(ctx, &job).await.map(Some),
        Kind::Rotate => rotate(ctx, &job, &mut sent).await.map(|()| None),
    };
    let keep = sent && outcome.is_err();
    if let Err(error) = contract::dbjobs::finish(ctx.client, job.id, outcome, keep).await {
        eprintln!("cannot record database job {}: {error}", job.id);
    }
}

/// The database of the job, with its running container.
async fn open<R: Runtime>(
    ctx: &Ctx<'_, R>,
    job: &Claimed,
) -> Result<(Workload, Database, String), String> {
    let (workload, instance) = crate::backups::running(ctx, &job.workload, Some(&job.uid)).await?;
    let database = workload.spec.database.clone().ok_or("not a database")?;
    Ok((workload, database, instance.id))
}

/// Prints `key|value` lines (Redis: its own `key:value`), and `table|name|bytes`.
fn stats_command(engine: DatabaseEngine) -> String {
    match engine {
        DatabaseEngine::Postgres => "psql -XAtq -U postgres -d postgres -c \"\
             SELECT 'version|' || current_setting('server_version') \
             UNION ALL SELECT 'bytes|' || sum(pg_database_size(oid))::bigint FROM pg_database WHERE NOT datistemplate \
             UNION ALL SELECT 'connections|' || count(*) FROM pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'max|' || current_setting('max_connections')\" -c \"\
             SELECT 'table|' || n.nspname || '.' || c.relname || '|' || pg_total_relation_size(c.oid) \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'm') AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
             ORDER BY pg_total_relation_size(c.oid) DESC LIMIT 10\""
            .to_owned(),
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
            let (client, password) = if engine == DatabaseEngine::Mysql {
                ("mysql", "MYSQL_ROOT_PASSWORD")
            } else {
                ("mariadb", "MARIADB_ROOT_PASSWORD")
            };
            format!(
                "MYSQL_PWD=\"${password}\" {client} -uroot -NBe \"\
                 SELECT CONCAT('version|', VERSION()) \
                 UNION ALL SELECT CONCAT('bytes|', COALESCE(SUM(data_length + index_length), 0)) FROM information_schema.tables \
                 UNION ALL SELECT CONCAT('max|', @@max_connections); \
                 SHOW STATUS LIKE 'Threads_connected'\""
            )
        }
        DatabaseEngine::Redis | DatabaseEngine::Valkey => {
            let cli = if engine == DatabaseEngine::Valkey { "valkey-cli" } else { "redis-cli" };
            format!(
                "export REDISCLI_AUTH=\"$REDIS_PASSWORD\"; {cli} INFO server && {cli} INFO clients \
                 && echo \"max|$({cli} CONFIG GET maxclients | tail -n 1)\" \
                 && echo \"kib|$(du -sk /data | cut -f1)\""
            )
        }
        DatabaseEngine::Mongodb => "HOME=/tmp mongosh --quiet --norc --nodb --eval '\
             db = connect(\"mongodb://127.0.0.1/admin\"); \
             db.auth(\"root\", process.env.MONGO_INITDB_ROOT_PASSWORD); \
             const c = db.serverStatus().connections; \
             print(\"version|\" + db.version()); \
             print(\"bytes|\" + db.adminCommand({listDatabases: 1}).totalSize); \
             print(\"connections|\" + c.current); print(\"max|\" + (c.current + c.available))'"
            .to_owned(),
    }
}

fn parse_stats(output: &str) -> Stats {
    let mut stats = Stats::default();
    let mut valkey = String::new();
    for line in output.lines().map(|line| line.trim_end_matches('\r')) {
        if let Some(rest) = line.strip_prefix("table|") {
            if let Some((name, bytes)) = rest.rsplit_once('|')
                && let Ok(bytes) = bytes.parse()
            {
                stats.tables.push((name.to_owned(), bytes));
            }
            continue;
        }
        let Some((key, value)) = line.split_once(['|', ':', '\t']) else { continue };
        let number = value.trim().parse().ok();
        match key {
            "version" | "redis_version" => stats.version = value.to_owned(),
            "valkey_version" => valkey = value.to_owned(),
            "bytes" => stats.bytes = number,
            "kib" => stats.bytes = number.map(|kib: i64| kib * 1024),
            "connections" | "connected_clients" | "Threads_connected" => stats.connections = number,
            "max" => stats.max_connections = number,
            _ => {}
        }
    }
    if !valkey.is_empty() {
        stats.version = valkey; // Valkey also reports the Redis version it imitates.
    }
    stats
}

/// The first line only: what follows can quote data.
fn ended(ran: Exec) -> Result<String, String> {
    match ran.exit_code {
        Some(0) => Ok(ran.output),
        Some(code) => Err(format!("the command exited with code {code}")),
        None => Err("the database did not answer in time".into()),
    }
}

async fn figures<R: Runtime>(ctx: &Ctx<'_, R>, job: &Claimed) -> Result<Stats, String> {
    let (_, database, container) = open(ctx, job).await?;
    let command = stats_command(database.engine);
    let tag = format!("dbjob-{}", job.id);
    let ran = ctx.runtime.exec(&container, &command, &tag, TIMEOUT).await?;
    Ok(parse_stats(&ended(ran)?))
}

/// Reads `<new password> <earlier attempts>...` from the first line of stdin and makes the new one
/// the server's. To log in it tries the stored password, then the earlier attempts, then the new
/// one: a rotation can run again, and after one whose end is unknown. `None`: the server reads it
/// from its environment at the start, so a restart is the whole change.
fn rotate_command(engine: DatabaseEngine) -> Option<String> {
    let mysql = |client: &str, password: &str| {
        format!(
            "read -r NEW EARLIER && {{ OLD=\"$NEW\"; for P in $EARLIER \"${password}\"; do \
             MYSQL_PWD=\"$P\" {client} -uroot -e \"SELECT 1\" >/dev/null 2>&1 && OLD=\"$P\"; done; \
             printf \"ALTER USER IF EXISTS %s@%s IDENTIFIED BY %s, %s@%s IDENTIFIED BY %s;\\n\" \
             \"'root'\" \"'localhost'\" \"'$NEW'\" \"'root'\" \"'%'\" \"'$NEW'\" \
             | MYSQL_PWD=\"$OLD\" {client} -uroot; }}"
        )
    };
    match engine {
        // The socket of the image trusts the container's user. The statement is kept out of the log.
        DatabaseEngine::Postgres => Some(
            "read -r NEW EARLIER && printf \"SET log_statement = %s; SET log_min_error_statement = %s; \
             ALTER ROLE postgres PASSWORD %s;\\n\" \"'none'\" \"'panic'\" \"'$NEW'\" \
             | psql -XAtq -v ON_ERROR_STOP=1 -U postgres -d postgres"
                .to_owned(),
        ),
        DatabaseEngine::Mysql => Some(mysql("mysql", "MYSQL_ROOT_PASSWORD")),
        DatabaseEngine::Mariadb => Some(mysql("mariadb", "MARIADB_ROOT_PASSWORD")),
        DatabaseEngine::Mongodb => Some(
            "read -r ENGINE_NEW ENGINE_EARLIER && export ENGINE_NEW ENGINE_EARLIER && \
             HOME=/tmp mongosh --quiet --norc --nodb --eval '\
             db = connect(\"mongodb://127.0.0.1/admin\"); \
             const tries = [process.env.MONGO_INITDB_ROOT_PASSWORD, \
             ...process.env.ENGINE_EARLIER.split(\" \").filter(Boolean), process.env.ENGINE_NEW]; \
             if (!tries.some(p => { try { return db.auth(\"root\", p) } catch (e) { return false } })) \
             quit(1); \
             db.changeUserPassword(\"root\", process.env.ENGINE_NEW)'"
                .to_owned(),
        ),
        DatabaseEngine::Redis | DatabaseEngine::Valkey => None,
    }
}

async fn rotate<R: Runtime>(
    ctx: &Ctx<'_, R>,
    job: &Claimed,
    sent: &mut bool,
) -> Result<(), String> {
    let new = job.secret.as_deref().ok_or("no password")?;
    // They go into SQL between quotes and are split at spaces.
    let plain = |p: &str| p.bytes().all(|b| b.is_ascii_alphanumeric());
    if !plain(new) {
        return Err("the new password has characters that need quoting".into());
    }
    let (workload, database, container) = open(ctx, job).await?;
    if let Some(command) = rotate_command(database.engine) {
        let mut line = new.to_owned();
        for earlier in job.earlier.iter().filter(|p| plain(p)) {
            line.push(' ');
            line.push_str(earlier);
        }
        let mut input = tempfile::tempfile().map_err(text)?;
        writeln!(input, "{line}").and_then(|()| input.rewind()).map_err(text)?;
        let input = Some(tokio::fs::File::from_std(input));
        let tag = format!("dbjob-{}", job.id);
        *sent = true;
        let ran = ctx.runtime.pipe(&container, &command, &tag, TIMEOUT, input, None).await?;
        ended(ran).map_err(|error| format!("the password was not changed: {error}"))?;
    }
    let var = EnvVar {
        key: database.password_key().to_owned(),
        value: new.to_owned(),
        scope: EnvScope::Runtime,
    };
    store::set_env_var(ctx.client, &workload.id, &var).await.map_err(text)?;
    // Postgres reads the variable at its first start only. The others get it with a new container.
    if database.engine != DatabaseEngine::Postgres {
        store::enqueue_image(ctx.client, &workload.id, &workload.image, "rotate")
            .await
            .map_err(text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [DatabaseEngine; 6] = DatabaseEngine::ALL;

    #[test]
    fn no_command_carries_a_password_and_redis_needs_none() {
        for engine in ALL {
            let restart_only = matches!(engine, DatabaseEngine::Redis | DatabaseEngine::Valkey);
            let command = rotate_command(engine);
            assert_eq!(command.is_none(), restart_only, "{engine:?}");
            if let Some(command) = command {
                assert!(command.starts_with("read -r "), "{command}");
                assert!(!command.contains("--password") && !command.contains(" -p"), "{command}");
            }
            assert!(!stats_command(engine).is_empty());
        }
    }

    #[test]
    fn figures_are_read_from_every_kind_of_answer() {
        let postgres = "version|18.1\nbytes|1024\nconnections|3\nmax|100\ntable|public.a|b|512\n";
        let found = parse_stats(postgres);
        assert_eq!(
            (found.bytes, found.connections, found.max_connections),
            (Some(1024), Some(3), Some(100))
        );
        assert_eq!(found.tables, [("public.a|b".to_owned(), 512)]);
        let mysql = parse_stats("version|8.4.3\nbytes|10\nmax|151\nThreads_connected\t2\n");
        assert_eq!((mysql.version.as_str(), mysql.connections), ("8.4.3", Some(2)));
        let valkey = "redis_version:7.2.4\r\nvalkey_version:9.0.0\r\nconnected_clients:1\r\nmax|10000\nkib|4\n";
        let found = parse_stats(valkey);
        assert_eq!((found.version.as_str(), found.bytes), ("9.0.0", Some(4096)));
    }
}
