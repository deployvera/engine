-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 11: shadow builds on a private repository, skipped builds.
-- Additive: one new table and one new status value for shadow releases; binaries of version 10
-- never write either and read the status as plain text.
--
-- `skipped_busy`: a shadow build that was not started because a customer build was queued or
-- building, or the host load was above `ENGINE_SHADOW_MAX_LOAD`. `build_stats` then holds
-- {"reason": "customer_build" | "host_load"}. A failed shadow build records
-- {"seconds": number, "error_class": "clone" | "build" | "timeout" | "output_limit" | "other"}.
--
-- The platform's own result of the same commit is `external` (version 6):
-- {"status": ..., "seconds": ...}; it is shown next to `build_stats` on the admin Workloads page.
--
-- Rollback (by hand; binaries of version 10 run fine against version 11, so it is only needed to
-- undo the schema itself):
--   DELETE FROM engine.releases WHERE status = 'skipped_busy';   -- or UPDATE ... SET status = 'cancelled'
--   DROP TABLE engine.release_credentials;
--   ALTER TABLE engine.releases DROP CONSTRAINT releases_status_check,
--       DROP CONSTRAINT releases_shadow_never_runs;
--   ALTER TABLE engine.releases ADD CONSTRAINT releases_status_check CHECK (status IN
--       ('queued', 'building', 'built', 'deploying', 'live', 'superseded', 'failed', 'cancelled',
--        'shadowed'));
--   ALTER TABLE engine.releases ADD CONSTRAINT releases_shadow_never_runs CHECK
--       (kind = 'normal' OR status IN ('queued', 'building', 'shadowed', 'failed', 'cancelled'));
--   DELETE FROM engine.schema_version WHERE version = 11;
ALTER TABLE engine.releases DROP CONSTRAINT IF EXISTS releases_status_check;
ALTER TABLE engine.releases ADD CONSTRAINT releases_status_check CHECK (status IN
    ('queued', 'building', 'built', 'deploying', 'live', 'superseded', 'failed', 'cancelled',
     'shadowed', 'skipped_busy'));
ALTER TABLE engine.releases DROP CONSTRAINT IF EXISTS releases_shadow_never_runs;
ALTER TABLE engine.releases ADD CONSTRAINT releases_shadow_never_runs CHECK
    (kind = 'normal'
     OR status IN ('queued', 'building', 'shadowed', 'failed', 'cancelled', 'skipped_busy'));

-- A read token for the repository of one release, supplied by the platform with the request and
-- good for an hour. It is the one place a token is stored, in clear text like `workload_env`
-- (documented exception, docs/security-review.md): never on a release row, never in a log, never
-- returned by the API. The controller reads it for the clone and deletes it when the release ends;
-- an expired row is never read and is deleted by the next request that queues a token.
CREATE TABLE engine.release_credentials (
    release_id bigint PRIMARY KEY REFERENCES engine.releases (id) ON DELETE CASCADE,
    git_token  text NOT NULL,
    expires_at timestamptz NOT NULL
);
