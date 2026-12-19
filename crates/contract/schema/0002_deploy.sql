-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 2: building and running applications on a node.
-- Additive only: new columns are nullable or defaulted, existing columns keep their meaning.

-- Where the workload's code comes from, and how far the controller has applied the spec.
--   source = {"kind": "git", "url": "...", "ref": "main"}  or  {"kind": "image", "image": "..."}
--   image  = the image of the live release; empty until the first release is live.
ALTER TABLE engine.workloads
    ADD COLUMN source              jsonb,
    ADD COLUMN observed_generation bigint NOT NULL DEFAULT 0,
    ADD COLUMN current_release     bigint;

-- A route belongs to a workload when the controller wrote it; routes written by a client for a
-- static setup keep workload_id NULL and are never touched by the controller.
ALTER TABLE engine.routes
    ADD COLUMN workload_id text;

-- One row per deploy attempt: build (queued, building), start (built, deploying), outcome.
--   queued     waiting for a build
--   building   source is being fetched and built
--   built      an image exists and waits for the swap (also: restart and rollback releases)
--   deploying  the new container is starting and being health-checked
--   live       serving traffic
--   superseded was live, replaced by a newer release (kept for rollback)
--   failed     build or start failed; the previous release keeps serving
--   cancelled  a newer queued release replaced it before it started building
CREATE TABLE engine.releases (
    id          bigserial PRIMARY KEY,
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    status      text NOT NULL CHECK (status IN
                    ('queued', 'building', 'built', 'deploying', 'live', 'superseded', 'failed', 'cancelled')),
    source_ref  text,                            -- commit of a git build; "image", "restart", "rollback of N"
    image       text,
    log         text NOT NULL DEFAULT '',        -- build and deploy log
    error       text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);
CREATE INDEX releases_workload_idx ON engine.releases (workload_id, id DESC);

-- Environment variables of a workload. Values are stored in clear text for now and are never
-- returned by the management API; an encrypted secret store comes with a later contract version.
CREATE TABLE engine.workload_env (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    key         text NOT NULL,
    value       text NOT NULL,
    PRIMARY KEY (workload_id, key)
);

-- Wakes the controller. It reacts to new work, never to its own bookkeeping, so releases only
-- fire on INSERT (log and status updates would otherwise wake it in a loop).
CREATE FUNCTION engine.notify_work() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('engine_work', '');
    RETURN NULL;
END
$$;

CREATE TRIGGER workloads_notify
    AFTER INSERT OR UPDATE OR DELETE ON engine.workloads
    FOR EACH STATEMENT EXECUTE FUNCTION engine.notify_work();

CREATE TRIGGER releases_notify
    AFTER INSERT ON engine.releases
    FOR EACH STATEMENT EXECUTE FUNCTION engine.notify_work();
