-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 33: locked variables, muted workloads, e-mail channels and
-- token expiry. Additive; 32 belongs to another branch. Older binaries ignore the two tables and
-- the column, so an older API accepts an expired token: revoke before rolling back.
--
-- `env_locks` is a table of its own so that writing variables (which deletes and re-inserts rows)
-- can never drop a lock. A lock is never removed: a name once locked stays locked.
--
-- Rollback (by hand):
--   DROP TABLE engine.env_locks, engine.notify_mutes;
--   ALTER TABLE engine.api_tokens DROP COLUMN expires_at;
--   DELETE FROM engine.notify_channels WHERE kind = 'email';
--   ALTER TABLE engine.notify_channels DROP CONSTRAINT notify_channels_kind_check,
--     ADD CONSTRAINT notify_channels_kind_check
--       CHECK (kind IN ('discord', 'slack', 'telegram', 'webhook'));
--   DELETE FROM engine.schema_version WHERE version = 33;
CREATE TABLE engine.env_locks (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    key         text NOT NULL,
    PRIMARY KEY (workload_id, key)
);

CREATE TABLE engine.notify_mutes (
    workload_id text PRIMARY KEY REFERENCES engine.workloads (id) ON DELETE CASCADE
);

ALTER TABLE engine.notify_channels DROP CONSTRAINT notify_channels_kind_check,
    ADD CONSTRAINT notify_channels_kind_check
        CHECK (kind IN ('discord', 'slack', 'telegram', 'webhook', 'email'));

ALTER TABLE engine.api_tokens ADD COLUMN expires_at timestamptz;
