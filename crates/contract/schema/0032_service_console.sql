-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 32: questions the API asks the controller, private registry
-- logins, and the Compose service a task runs in. Additive: binaries of version 30 keep working
-- and ignore all of it. A task without a cron line (a saved command) never matches a minute for
-- them, and they fail a run of a Compose workload's task with "no running container".
--
-- `node_requests` is UNLOGGED: a row lives for seconds, holds file content of a volume in clear
-- text until the API has read it, and must not end up in the write-ahead log.
--
-- Rollback (by hand; stop the new controller and API first):
--   DROP TABLE engine.node_requests, engine.registry_credentials;
--   DELETE FROM engine.scheduled_tasks WHERE cron = '';
--   ALTER TABLE engine.scheduled_tasks DROP COLUMN service;
--   DELETE FROM engine.schema_version WHERE version = 32;
CREATE UNLOGGED TABLE engine.node_requests (
    id           bigserial PRIMARY KEY,
    -- NULL: a question about the node, not about a workload.
    workload_id  text REFERENCES engine.workloads (id) ON DELETE CASCADE,
    ask          jsonb NOT NULL,
    status       text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'done')),
    answer       jsonb,
    content      bytea,
    error        text,
    requested_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE engine.registry_credentials (
    host          text PRIMARY KEY,
    username      text NOT NULL,
    -- Always encrypted: the API refuses to store one without a key. NULL: the login was deleted.
    -- The row stays, because images it brought may still be on the node.
    password      text,
    -- May workloads of customers (`contract::model::is_customer`) pull with it too?
    for_customers boolean NOT NULL DEFAULT false,
    updated_at    timestamptz NOT NULL DEFAULT now()
);

-- NULL for a single-container workload.
ALTER TABLE engine.scheduled_tasks ADD COLUMN service text;
