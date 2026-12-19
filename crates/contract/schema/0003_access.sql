-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 3: who may call the management API, and what they did.
-- Additive only.

-- API tokens. Only a SHA-256 of the token is stored (tokens are 256 random bits, so a plain hash is
-- enough); the token itself is shown once, when it is created. `scopes` holds read, deploy, write
-- or admin. A revoked token keeps its row so audit entries stay attributable.
CREATE TABLE engine.api_tokens (
    id           bigserial PRIMARY KEY,
    name         text NOT NULL UNIQUE,
    token_hash   text NOT NULL UNIQUE,
    scopes       text[] NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    created_by   text NOT NULL,
    last_used_at timestamptz,
    revoked_at   timestamptz
);

-- One row per state-changing API call and per refused one. Request bodies are never stored (they
-- can carry secrets); `workload_id` has no foreign key so history outlives the workload.
CREATE TABLE engine.audit_log (
    id          bigserial PRIMARY KEY,
    at          timestamptz NOT NULL DEFAULT now(),
    actor       text NOT NULL,
    method      text NOT NULL,
    path        text NOT NULL,
    status      integer NOT NULL,
    workload_id text
);
CREATE INDEX audit_log_workload_idx ON engine.audit_log (workload_id, id DESC);
