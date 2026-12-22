-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 20: the admin UI's copy of what it otherwise asks Coolify and the
-- platform API live (docs/admin-ui.md, "The copy"), so its pages stay complete after Coolify is
-- switched off. Additive: one new table, binaries of version 19 keep working and ignore it. Migrate
-- before starting the new API.
--
-- Written by the API only, and only with fields its allow-lists keep: never environment values,
-- passwords, keys, webhook secrets or connection URLs. `log` is a build log with secrets blanked,
-- 2 MiB at most (Postgres compresses it); NULL means Coolify did not hand it out.
--
-- | kind | id | parent | data |
-- |---|---|---|---|
-- | project, environment, application, database, service | its uuid (environment: id) | '' (environment: project) | its fields |
-- | deployment | Coolify's deployment uuid | application | status, commit, message, what started it, times |
-- | backup_run | the execution's uuid | database | status, size, times, schedule |
-- | settings, variables | application | application | auto-deploy; variable names with flags |
-- | traffic | days (1, 7, 30) | '' | the last report of that window |
-- | run | last | '' | the last copy run: times and counts |
--
-- A row Coolify stopped returning keeps everything and gets `gone_at`; nothing deletes rows.
--
-- Rollback (by hand; binaries of version 19 do not read the table):
--   DROP TABLE engine.admin_copy;
--   DELETE FROM engine.schema_version WHERE version = 20;
CREATE TABLE engine.admin_copy (
    kind      text NOT NULL,
    id        text NOT NULL,
    parent    text NOT NULL DEFAULT '',
    data      jsonb NOT NULL,
    log       text CHECK (octet_length(log) <= 2097152),
    copied_at timestamptz NOT NULL DEFAULT now(),
    gone_at   timestamptz,
    PRIMARY KEY (kind, id)
);
-- An application's history, newest first (Coolify's times are ISO 8601 in UTC, so text sorts).
CREATE INDEX admin_copy_history_idx
    ON engine.admin_copy (kind, parent, (data ->> 'created_at') DESC, id DESC);
