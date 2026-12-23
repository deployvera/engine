-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 24: the operator's notification channels and their queue, and
-- shared environment variable sets. Additive: older binaries ignore the five tables, but an older
-- controller deploys without the shared variables, so attach a set only after it is updated.
-- Migrate before starting the new controller and API.
--
-- `target`, `extra` and `env_set_vars.value` are sealed like environment values.
--
-- Rollback (by hand):
--   DROP TABLE engine.notifications, engine.notify_channels,
--              engine.workload_env_sets, engine.env_set_vars, engine.env_sets;
--   DELETE FROM engine.schema_version WHERE version = 24;
CREATE TABLE engine.notify_channels (
    id           bigserial PRIMARY KEY,
    name         text NOT NULL UNIQUE,
    kind         text NOT NULL CHECK (kind IN ('discord', 'slack', 'telegram', 'webhook')),
    target       text NOT NULL,
    extra        text NOT NULL DEFAULT '',
    events       text[] NOT NULL,
    enabled      boolean NOT NULL DEFAULT true,
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_sent_at timestamptz,
    last_error   text
);

-- `ref` names what happened (a release, a run), so it is queued once; `subject` is what the
-- repeat limit counts (a workload).
CREATE TABLE engine.notifications (
    id         bigserial PRIMARY KEY,
    channel_id bigint NOT NULL REFERENCES engine.notify_channels (id) ON DELETE CASCADE,
    event      text NOT NULL,
    subject    text NOT NULL,
    ref        text NOT NULL,
    release_id bigint,
    status     text NOT NULL CHECK (status IN ('queued', 'sent', 'failed', 'suppressed')),
    attempts   integer NOT NULL DEFAULT 0,
    next_at    timestamptz NOT NULL DEFAULT now(),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (channel_id, ref)
);
CREATE INDEX notifications_due_idx ON engine.notifications (next_at) WHERE status = 'queued';
CREATE INDEX notifications_repeat_idx
    ON engine.notifications (channel_id, event, subject, created_at);

CREATE TABLE engine.env_sets (
    name       text PRIMARY KEY,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE engine.env_set_vars (
    set_name text NOT NULL REFERENCES engine.env_sets (name) ON DELETE CASCADE,
    key      text NOT NULL,
    value    text NOT NULL,
    scope    text NOT NULL CHECK (scope IN ('runtime', 'build', 'both')),
    PRIMARY KEY (set_name, key)
);

-- No cascade from the set: a set in use is not deleted by accident.
CREATE TABLE engine.workload_env_sets (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    set_name    text NOT NULL REFERENCES engine.env_sets (name),
    PRIMARY KEY (workload_id, set_name)
);
