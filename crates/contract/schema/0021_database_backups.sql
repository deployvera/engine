-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 21: scheduled backups of managed databases and restores into new
-- ones. Additive: binaries of version 18 keep working and ignore the three tables. Migrate before
-- starting the new controller and API.
--
-- `database_backups` has no foreign key on purpose: the files outlive the workload, and a restore
-- needs the row. `workload_uid` tells a deleted database from a later one with the same id.
-- `spec` is the database's spec at that time, so a restore can create the same kind of database.
-- `last_tick` is the last minute (Unix time / 60) the controller claimed.
--
-- Rollback (by hand; the backup files stay where they are, without a record of them):
--   DROP TABLE engine.database_restores, engine.database_backups, engine.backup_schedules;
--   DELETE FROM engine.schema_version WHERE version = 21;
CREATE TABLE engine.backup_schedules (
    workload_id text PRIMARY KEY REFERENCES engine.workloads (id) ON DELETE CASCADE,
    cron        text NOT NULL,
    keep        integer NOT NULL CHECK (keep >= 1),
    enabled     boolean NOT NULL DEFAULT true,
    last_tick   bigint,
    changed_at  timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE engine.database_backups (
    id           bigserial PRIMARY KEY,
    workload_id  text NOT NULL,
    workload_uid uuid NOT NULL,
    spec         jsonb NOT NULL,
    trigger      text NOT NULL CHECK (trigger IN ('schedule', 'manual')),
    status       text NOT NULL CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
    requested_at timestamptz NOT NULL DEFAULT now(),
    started_at   timestamptz,
    finished_at  timestamptz,
    bytes        bigint,
    sha256       text,
    items        bigint,
    note         text,
    error        text,
    removed_at   timestamptz,
    -- A backup is good only with everything a restore checks.
    CHECK (status <> 'succeeded'
           OR (bytes IS NOT NULL AND sha256 IS NOT NULL AND items IS NOT NULL))
);
CREATE INDEX database_backups_workload_idx ON engine.database_backups (workload_id, id DESC);
-- At most one backup of a database at a time, however many processes insert.
CREATE UNIQUE INDEX database_backups_open_idx ON engine.database_backups (workload_uid)
    WHERE status IN ('queued', 'running');

CREATE TABLE engine.database_restores (
    id           bigserial PRIMARY KEY,
    backup_id    bigint NOT NULL REFERENCES engine.database_backups (id),
    target_id    text NOT NULL,
    -- One restore per database, ever: a restore only goes into a database made for it.
    target_uid   uuid NOT NULL UNIQUE,
    status       text NOT NULL CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
    requested_at timestamptz NOT NULL DEFAULT now(),
    started_at   timestamptz,
    finished_at  timestamptz,
    items        bigint,
    error        text
);
CREATE INDEX database_restores_backup_idx ON engine.database_restores (backup_id);
