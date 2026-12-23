-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 37: copies of backups in an S3-compatible bucket. Additive;
-- 36 belongs to another branch. Older binaries ignore both tables: they make no copies, and
-- an older controller may delete the row of a backup whose file is gone, which also deletes the
-- record of its copy here (the object stays in the bucket, its manifest names it).
--
-- Channels that hear of failed backups also hear of failed copies.
--
-- Rollback (by hand; the objects in the bucket stay):
--   DROP TABLE engine.backup_copies, engine.backup_target;
--   UPDATE engine.notify_channels SET events = array_remove(events, 'backup_copy');
--   DELETE FROM engine.schema_version WHERE version = 37;

-- One target for the server.
CREATE TABLE engine.backup_target (
    single     boolean PRIMARY KEY DEFAULT true CHECK (single),
    endpoint   text NOT NULL,
    region     text NOT NULL,
    bucket     text NOT NULL,
    prefix     text NOT NULL,
    access_key text NOT NULL,
    -- Always encrypted (contract::secret).
    secret_key text NOT NULL,
    -- Copies older than this are removed from the bucket; 0: never.
    keep_days  integer NOT NULL DEFAULT 0 CHECK (keep_days BETWEEN 0 AND 3650),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE engine.backup_copies (
    backup_id   bigint PRIMARY KEY REFERENCES engine.database_backups (id) ON DELETE CASCADE,
    status      text NOT NULL DEFAULT 'waiting'
        CHECK (status IN ('waiting', 'uploading', 'copied', 'failed', 'deleting', 'deleted')),
    attempts    integer NOT NULL DEFAULT 0,
    next_at     timestamptz NOT NULL DEFAULT now(),
    error       text,
    failed_at   timestamptz,
    -- `endpoint/bucket` and the object's name there, of a finished copy only: a copy that is made
    -- again elsewhere is known here until the new one is complete.
    place       text,
    object      text,
    -- The same of the upload that is under way or failed, and its open multipart upload, to be
    -- aborted if the controller stops in the middle.
    upload_place  text,
    upload_object text,
    upload_id   text,
    bytes       bigint,
    copied_at   timestamptz,
    -- The operator wants the file back on this server.
    fetch_at    timestamptz,
    fetch_error text,
    CHECK (status <> 'copied' OR (place IS NOT NULL AND object IS NOT NULL))
);
CREATE INDEX backup_copies_open_idx ON engine.backup_copies (next_at)
    WHERE status IN ('waiting', 'uploading', 'deleting') OR fetch_at IS NOT NULL;

UPDATE engine.notify_channels SET events = array_append(events, 'backup_copy')
WHERE 'backup' = ANY (events) AND NOT 'backup_copy' = ANY (events);
