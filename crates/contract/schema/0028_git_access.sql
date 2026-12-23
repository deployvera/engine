-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 28: private repositories and deploy on push. (27 is another
-- change; the order of the two does not matter.) Additive: older binaries ignore the tables.
--
-- `git_access.secret` (an SSH private key or an access token) and `push_deploy.secret` are always
-- `engine-sealed:...` texts: the engine refuses to store them without ENGINE_SECRET_KEY_FILE (only
-- `engine-migrate decrypt-secrets` brings them to clear text).
-- `git_access.host` is `host:port`. A token is sent to that host only; an SSH `host_key` is trusted
-- for that host only.
--
-- Rollback (by hand; stored keys, tokens and hook secrets are lost):
--   DROP TABLE engine.push_deliveries, engine.push_deploy, engine.git_access;
--   DELETE FROM engine.schema_version WHERE version = 28;
CREATE TABLE engine.git_access (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    kind        text NOT NULL CHECK (kind IN ('ssh', 'token')),
    secret      text NOT NULL,
    public_key  text,
    host        text,
    host_key    text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workload_id, kind)
);

CREATE TABLE engine.push_deploy (
    workload_id     text PRIMARY KEY REFERENCES engine.workloads (id) ON DELETE CASCADE,
    secret          text NOT NULL,
    enabled         boolean NOT NULL DEFAULT true,
    watch_paths     text[] NOT NULL DEFAULT '{}',
    -- Set by a rollback: pushes are recorded and not deployed until someone resumes.
    paused_at       timestamptz,
    -- The last call with a wrong signature, at most one update a minute.
    last_refused_at timestamptz
);

-- One row per accepted push; the two unique keys make a repeat of a deployed one a no-op (a repeat
-- of one that deployed nothing replaces it).
CREATE TABLE engine.push_deliveries (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workload_id text NOT NULL REFERENCES engine.push_deploy (workload_id) ON DELETE CASCADE,
    delivery    text NOT NULL,
    body_hash   text NOT NULL,
    branch      text,
    commit_id   text,
    result      text NOT NULL,
    release_id  bigint REFERENCES engine.releases (id) ON DELETE SET NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workload_id, delivery),
    UNIQUE (workload_id, body_hash)
);
