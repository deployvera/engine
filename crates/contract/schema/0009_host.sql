-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 9: host topology and container actions (docs/admin-ui.md).
-- Additive only: two new tables, nothing existing is touched, so older binaries keep working.
--
--   host_topology     one row: the controller's latest sanitized view of every container on the
--                     host (names, images, networks, ports, state, restarts, cpu, memory; never
--                     environment, command lines, mounts or label values). `wanted_until` is set
--                     by the API while an admin page is open; the controller collects only then.
--   container_actions the operator's start/stop/restart requests and their outcome. The API
--                     inserts (pending or refused), the controller executes (running, done,
--                     failed). Every row is kept: it is the audit trail shown in the admin UI.
CREATE TABLE engine.host_topology (
    id           boolean PRIMARY KEY DEFAULT true CHECK (id),
    snapshot     jsonb NOT NULL DEFAULT '{"containers":[]}',
    collected_at timestamptz,
    wanted_until timestamptz
);
INSERT INTO engine.host_topology (id) VALUES (true);

CREATE TABLE engine.container_actions (
    id             bigserial PRIMARY KEY,
    container_id   text NOT NULL CHECK (container_id ~ '^[0-9a-f]{12}$'),
    container_name text NOT NULL CHECK (length(container_name) <= 200),
    action         text NOT NULL CHECK (action IN ('start', 'stop', 'restart')),
    requested_by   text NOT NULL,
    status         text NOT NULL DEFAULT 'pending'
                   CHECK (status IN ('pending', 'running', 'done', 'failed', 'refused')),
    detail         text,
    created_at     timestamptz NOT NULL DEFAULT now(),
    finished_at    timestamptz
);
CREATE INDEX container_actions_open_idx ON engine.container_actions (id)
    WHERE status IN ('pending', 'running');
CREATE INDEX container_actions_by_idx ON engine.container_actions (requested_by, created_at);
