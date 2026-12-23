-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 27: what a release was made with, and "build without cache".
-- Additive: older binaries ignore both columns (an older controller builds with the cache).
--
-- `snapshot` maps a setting or variable name to a digest of its value, never to a value
-- (`contract::snapshot`); the admin UI compares it to say what changed since the live release.
--
-- Rollback (by hand):
--   ALTER TABLE engine.releases DROP COLUMN no_cache, DROP COLUMN snapshot;
--   DELETE FROM engine.schema_version WHERE version = 27;
ALTER TABLE engine.releases
    ADD COLUMN no_cache boolean NOT NULL DEFAULT false,
    ADD COLUMN snapshot jsonb;
