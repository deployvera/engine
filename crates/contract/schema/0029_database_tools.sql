-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 29: what the database page of the admin UI needs. Uploaded
-- dumps, restores into the same database, questions to a running database (its size, a new
-- password) and one VPN port per database. Additive: older binaries keep working; an older
-- controller refuses an in-place restore ("the new database is not empty") and ignores the rest.
-- Migrate before starting the new controller and API.
--
-- `database_jobs.secret` is the new password of a rotation, encrypted like a variable; it is
-- emptied when the job ends.
--
-- Rollback (by hand; first switch off every "VPN üzerinden bağlan", an older binary cannot read
-- a spec with `vpn_port`; uploaded files stay on disk):
--   DROP TABLE engine.database_jobs;
--   DROP INDEX engine.workloads_vpn_port_idx, engine.database_restores_once_idx,
--       engine.database_restores_in_place_idx;
--   DELETE FROM engine.database_restores WHERE in_place OR backup_id IN
--       (SELECT id FROM engine.database_backups WHERE trigger = 'upload');
--   DELETE FROM engine.database_backups WHERE trigger = 'upload';
--   ALTER TABLE engine.database_restores DROP COLUMN in_place,
--       ADD CONSTRAINT database_restores_target_uid_key UNIQUE (target_uid);
--   ALTER TABLE engine.database_backups DROP CONSTRAINT database_backups_trigger_check,
--       ADD CONSTRAINT database_backups_trigger_check CHECK (trigger IN ('schedule', 'manual'));
--   DELETE FROM engine.schema_version WHERE version = 29;
ALTER TABLE engine.database_backups
    DROP CONSTRAINT database_backups_trigger_check,
    ADD CONSTRAINT database_backups_trigger_check
        CHECK (trigger IN ('schedule', 'manual', 'upload'));

-- A restore still goes into a database made for it once; into its own database any number of
-- times, one at a time.
ALTER TABLE engine.database_restores
    ADD COLUMN in_place boolean NOT NULL DEFAULT false,
    DROP CONSTRAINT database_restores_target_uid_key;
CREATE UNIQUE INDEX database_restores_once_idx ON engine.database_restores (target_uid)
    WHERE NOT in_place;
CREATE UNIQUE INDEX database_restores_in_place_idx ON engine.database_restores (target_uid)
    WHERE in_place AND status IN ('queued', 'running');

CREATE TABLE engine.database_jobs (
    id           bigserial PRIMARY KEY,
    workload_id  text NOT NULL,
    workload_uid uuid NOT NULL,
    kind         text NOT NULL CHECK (kind IN ('stats', 'rotate')),
    status       text NOT NULL CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
    secret       text,
    result       jsonb,
    error        text,
    requested_at timestamptz NOT NULL DEFAULT now(),
    finished_at  timestamptz
);
CREATE UNIQUE INDEX database_jobs_open_idx ON engine.database_jobs (workload_uid, kind)
    WHERE status IN ('queued', 'running');

CREATE UNIQUE INDEX workloads_vpn_port_idx ON engine.workloads ((spec ->> 'vpn_port'))
    WHERE spec ? 'vpn_port';
