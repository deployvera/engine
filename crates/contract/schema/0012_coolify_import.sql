-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 12: the mapping written by the admin UI's manual "Import from
-- Coolify" page (docs/migration.md, docs/admin-ui.md). Additive: one new table, nothing existing
-- is touched, so binaries of version 11 keep working and ignore it. Migrate before starting the
-- new API.
--
-- One row per Coolify resource the operator copied into a workload. `spec_hash` is the SHA-256 of
-- the fields the import maps (git URL, ref, strategy, port): when Coolify's current hash differs,
-- the page says "changed" and only an operator action (a new import) updates the workload.
-- `env_names` records the names (never the values) of the resource's environment variables so the
-- operator knows what to copy by hand at cutover. Deleting the workload deletes its row.
--
-- Rollback (by hand; binaries of version 11 do not read the table):
--   DROP TABLE engine.coolify_import;
--   DELETE FROM engine.schema_version WHERE version = 12;
CREATE TABLE engine.coolify_import (
    coolify_uuid text PRIMARY KEY CHECK (length(coolify_uuid) BETWEEN 20 AND 32),
    kind         text NOT NULL CHECK (kind IN ('application', 'database', 'service')),
    workload_id  text NOT NULL UNIQUE REFERENCES engine.workloads (id) ON DELETE CASCADE,
    spec_hash    text NOT NULL CHECK (spec_hash ~ '^[0-9a-f]{64}$'),
    env_names    text[] NOT NULL DEFAULT '{}',
    imported_at  timestamptz NOT NULL DEFAULT now(),
    imported_by  text NOT NULL
);
