-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 13: Docker Compose workloads (strategy `compose`). Additive: one
-- nullable column and one small table, nothing existing changes, so binaries of version 12 keep
-- working and ignore both. Migrate before starting the new controller and API.
--
-- `releases.compose` holds what a compose release runs: the sanitized, engine-owned Compose file
-- the controller wrote (never the repository's own file) with its images pinned, so a rollback
-- starts exactly that file again.
--   { "hash": "<sha256 of file>", "checkout": "<id of the release whose checkout holds the bind
--     mounts>", "images": { "<service>": { "ref": "<image reference>", "id": "sha256:..." } },
--     "file": { ... } }
-- It contains the values the workload's variables had at build time (interpolation), so it is as
-- sensitive as `workload_env`; the management API never returns it.
--
-- `compose_purge` is a request to delete the named volumes of a workload's project when the
-- controller removes the project of a deleted workload. The API writes it before it deletes the
-- workload; without a row the volumes are kept.
--
-- Rollback (by hand; binaries of version 12 do not read either):
--   ALTER TABLE engine.releases DROP COLUMN compose;
--   DROP TABLE engine.compose_purge;
--   DELETE FROM engine.schema_version WHERE version = 13;
ALTER TABLE engine.releases ADD COLUMN compose jsonb;

CREATE TABLE engine.compose_purge (
    workload_id  text PRIMARY KEY,
    requested_at timestamptz NOT NULL DEFAULT now()
);
