-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 26: login sessions of the admin UI, so that a restart of
-- engine-api signs nobody out. (25 is another change; the order of the two does not matter.)
-- Additive: an older API keeps its sessions in memory and ignores the table.
--
-- Neither column is a usable secret: `id_hash` is the SHA-256 of the cookie's 256-bit random id,
-- `token_hash` that of the API token the session was opened with (as in `api_tokens`).
--
-- Rollback (by hand):
--   DROP TABLE engine.admin_sessions;
--   DELETE FROM engine.schema_version WHERE version = 26;
CREATE TABLE engine.admin_sessions (
    id_hash    text PRIMARY KEY,
    token_hash text NOT NULL,
    expires_at timestamptz NOT NULL
);
