-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 18: scheduled tasks of a workload and their runs. Additive:
-- binaries of version 17 keep working and ignore both tables. They cannot read a workload whose
-- spec holds `post_deploy`, so set that only after every component is updated. Migrate before
-- starting the new controller and API.
--
-- `last_tick` is the last minute (Unix time / 60) the controller claimed for the task.
--
-- Rollback (by hand; remove `post_deploy` from every spec first):
--   DROP TABLE engine.task_runs, engine.scheduled_tasks;
--   DELETE FROM engine.schema_version WHERE version = 18;
CREATE TABLE engine.scheduled_tasks (
    id              bigserial PRIMARY KEY,
    workload_id     text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    name            text NOT NULL,
    cron            text NOT NULL,
    command         text NOT NULL,
    timeout_seconds integer NOT NULL,
    enabled         boolean NOT NULL DEFAULT true,
    last_tick       bigint,
    UNIQUE (workload_id, name)
);

CREATE TABLE engine.task_runs (
    id           bigserial PRIMARY KEY,
    task_id      bigint NOT NULL REFERENCES engine.scheduled_tasks (id) ON DELETE CASCADE,
    trigger      text NOT NULL CHECK (trigger IN ('schedule', 'manual')),
    status       text NOT NULL CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
    requested_at timestamptz NOT NULL DEFAULT now(),
    started_at   timestamptz,
    finished_at  timestamptz,
    exit_code    bigint,
    output       text NOT NULL DEFAULT '',
    error        text
);
CREATE INDEX task_runs_task_idx ON engine.task_runs (task_id, id DESC);
-- At most one run of a task at a time, however many processes insert.
CREATE UNIQUE INDEX task_runs_open_idx ON engine.task_runs (task_id)
    WHERE status IN ('queued', 'running');
