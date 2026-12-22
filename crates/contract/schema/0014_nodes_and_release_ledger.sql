-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 14: the node record and the release ledger of
-- docs/multi-node.md (sections 3 and 4). Additive: new nullable or defaulted columns, one new
-- row and one partial index; binaries of version 13 keep working and ignore them. Migrate before
-- starting the new controller and API.
--
-- `engine.nodes`: roles, capacity and a liveness stamp. `node_id IS NULL` on a workload still
-- means "the local node"; the `local` row is that node, so nothing written so far is rewritten.
--
-- `engine.releases`: who claimed the build and how often (`claimed_by`, `claimed_at`, `attempts`;
-- `lease_expires_at` is reserved, nothing renews or reaps leases yet), what the build produced
-- (`image_digest`, `image_bytes`, `built_node_id`), the caller's idempotency key
-- (`client_request_id`, unique per workload) and when the pruner removed the image
-- (`image_purged_at`, written by the disk guard).
--
-- Rollback (by hand; binaries of version 13 do not read the columns):
--   DROP INDEX engine.releases_client_request_idx;
--   ALTER TABLE engine.releases DROP COLUMN image_digest, DROP COLUMN image_bytes,
--       DROP COLUMN built_node_id, DROP COLUMN claimed_by, DROP COLUMN claimed_at,
--       DROP COLUMN lease_expires_at, DROP COLUMN attempts, DROP COLUMN client_request_id,
--       DROP COLUMN image_purged_at;
--   DELETE FROM engine.nodes WHERE id = 'local';   -- only if no workload names it
--   ALTER TABLE engine.nodes DROP COLUMN roles, DROP COLUMN memory_mb, DROP COLUMN cpus,
--       DROP COLUMN disk_total_bytes, DROP COLUMN disk_free_bytes, DROP COLUMN last_seen_at;
--   DELETE FROM engine.schema_version WHERE version = 14;
ALTER TABLE engine.nodes
    ADD COLUMN roles            text[] NOT NULL DEFAULT '{control,run,build,edge}',
    ADD COLUMN memory_mb        integer,
    ADD COLUMN cpus             numeric,
    ADD COLUMN disk_total_bytes bigint,
    ADD COLUMN disk_free_bytes  bigint,
    ADD COLUMN last_seen_at     timestamptz;

INSERT INTO engine.nodes (id, address) VALUES ('local', '127.0.0.1') ON CONFLICT DO NOTHING;

ALTER TABLE engine.releases
    ADD COLUMN image_digest     text,
    ADD COLUMN image_bytes      bigint,
    ADD COLUMN built_node_id    text,
    ADD COLUMN claimed_by       text,
    ADD COLUMN claimed_at       timestamptz,
    ADD COLUMN lease_expires_at timestamptz,
    ADD COLUMN attempts         integer NOT NULL DEFAULT 0,
    ADD COLUMN client_request_id text,
    ADD COLUMN image_purged_at  timestamptz;

CREATE UNIQUE INDEX releases_client_request_idx
    ON engine.releases (workload_id, client_request_id) WHERE client_request_id IS NOT NULL;
