-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 15: the engine's own copy of the Coolify inventory
-- (docs/admin-ui.md), so the admin map has customers right after a restart and while Coolify is
-- down. Additive: one new table, so binaries of version 14 keep working and ignore it. Migrate
-- before starting the new API.
--
-- One row, written by the API after each successful fetch: only the fields its allow-list keeps
-- (never environment values, passwords, tokens or connection URLs).
--
-- Rollback (by hand; binaries of version 14 do not read the table):
--   DROP TABLE engine.coolify_inventory;
--   DELETE FROM engine.schema_version WHERE version = 15;
CREATE TABLE engine.coolify_inventory (
    id       boolean PRIMARY KEY DEFAULT true CHECK (id),
    data     jsonb NOT NULL,
    taken_at timestamptz NOT NULL
);
