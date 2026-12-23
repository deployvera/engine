-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 36: previews of pull requests. (34, 35 and 37 are other changes;
-- the order does not matter.) Additive: older binaries ignore it and see a preview as one more
-- workload.
--
-- `preview_env.value` is always an `engine-sealed:...` text, like `git_access.secret`.
-- A row of `previews` stays after the pull request is closed: it is what tells a late or repeated
-- event from a new one. `preview_id` is the workload made for it. The trigger removes that workload
-- with the row, so deleting the parent (which cascades here) never leaves a preview behind,
-- whoever deletes it.
--
-- Rollback (by hand; preview variables are lost, previews are deleted first):
--   DELETE FROM engine.previews;
--   DROP TABLE engine.previews, engine.preview_env;
--   DROP FUNCTION engine.delete_preview_workload();
--   ALTER TABLE engine.push_deploy DROP COLUMN previews;
--   DELETE FROM engine.schema_version WHERE version = 36;
ALTER TABLE engine.push_deploy ADD COLUMN previews boolean NOT NULL DEFAULT false;

CREATE TABLE engine.preview_env (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    key         text NOT NULL,
    value       text NOT NULL,
    scope       text NOT NULL CHECK (scope IN ('runtime', 'build', 'both')),
    PRIMARY KEY (workload_id, key)
);

CREATE TABLE engine.previews (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    number      bigint NOT NULL,
    title       text NOT NULL,
    state       text NOT NULL
                CHECK (state IN ('open', 'refused', 'closed', 'removed', 'expired', 'off')),
    -- Why it is `refused`.
    reason      text,
    commit_id   text,
    -- When the pull request last changed, by the forge's clock, in seconds since the epoch.
    event_at    bigint NOT NULL,
    -- The last push that was built, or refused.
    pushed_at   timestamptz NOT NULL DEFAULT now(),
    preview_id  text UNIQUE,
    UNIQUE (workload_id, number)
);

CREATE FUNCTION engine.delete_preview_workload() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM engine.workloads WHERE id = OLD.preview_id;
    RETURN NULL;
END $$;

CREATE TRIGGER delete_preview_workload AFTER DELETE ON engine.previews
    FOR EACH ROW EXECUTE FUNCTION engine.delete_preview_workload();
