-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 34: deleted workloads can be brought back for seven days.
-- Additive. The row in `workloads` is really deleted; `snapshot` holds the rows that went with it
-- (see `contract::trash`). Older binaries ignore the table, but then nothing expires in it, an
-- older controller may remove the image a restore would have started (the app has to be built
-- again) and an older encrypt/decrypt-secrets step passes over the values in `snapshot`.
--
-- Rollback (by hand): bring back what is still wanted first, then
--   DROP TABLE engine.trash;
--   DELETE FROM engine.schema_version WHERE version = 34;
CREATE TABLE engine.trash (
    id           bigserial PRIMARY KEY,
    workload_id  text NOT NULL,
    kind         text NOT NULL CHECK (kind IN ('app', 'service', 'database')),
    deleted_at   timestamptz NOT NULL DEFAULT now(),
    deleted_by   text NOT NULL,
    expires_at   timestamptz NOT NULL,
    -- A later workload had the same id and was deleted too: the volumes of a Compose project
    -- carry only the id, so they may be the later one's now.
    reused       boolean NOT NULL DEFAULT false,
    snapshot     jsonb NOT NULL
);
