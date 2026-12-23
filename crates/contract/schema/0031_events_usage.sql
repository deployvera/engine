-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 31: container crashes and out-of-memory kills, and CPU/memory
-- history. Additive: older binaries ignore both tables. 28 to 30 belong to other branches.
-- The controller also starts to fill engine.instances (version 1), which nothing wrote before.
--
-- `workload_events`: one row per burst (a crash loop raises `count` instead of adding rows).
-- `usage_samples`: 5-minute buckets; `subject` is a workload id, or '' for the server. `cpu` is
-- the average percent (of one core for a workload, of the whole machine for the server), `mem` the
-- peak in bytes, `n` the number of samples behind the average.
--
-- Rollback (by hand):
--   DROP TABLE engine.workload_events, engine.usage_samples;
--   DELETE FROM engine.instances;
--   DELETE FROM engine.schema_version WHERE version = 31;
CREATE TABLE engine.workload_events (
    id          bigserial PRIMARY KEY,
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    kind        text NOT NULL CHECK (kind IN ('crash', 'oom')),
    first_at    timestamptz NOT NULL,
    last_at     timestamptz NOT NULL,
    count       integer NOT NULL DEFAULT 1,
    exit_code   integer
);
CREATE INDEX workload_events_idx ON engine.workload_events (workload_id, kind, id DESC);

CREATE TABLE engine.usage_samples (
    subject   text NOT NULL,
    at        timestamptz NOT NULL,
    cpu       real,
    mem       bigint NOT NULL,
    mem_limit bigint,
    n         integer NOT NULL DEFAULT 1,
    PRIMARY KEY (subject, at)
);
CREATE INDEX usage_samples_at_idx ON engine.usage_samples (at);
