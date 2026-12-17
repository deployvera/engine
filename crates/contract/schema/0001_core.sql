-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 1. See docs/schema.md for ownership and semantics.
-- Rules: additive changes only within a major contract; every change is a new numbered file.

-- Desired state: written by a client (an operator, a control panel, a script).
CREATE TABLE engine.nodes (
    id         text PRIMARY KEY,
    address    text NOT NULL,                    -- private address the edge and controller use
    draining   boolean NOT NULL DEFAULT false,   -- true: never place new workloads here
    labels     jsonb NOT NULL DEFAULT '{}',
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE engine.workloads (
    id         text PRIMARY KEY,
    image      text NOT NULL,                    -- image reference, ideally pinned by digest
    replicas   integer NOT NULL DEFAULT 1 CHECK (replicas >= 0),
    node_id    text REFERENCES engine.nodes (id),-- NULL: the scheduler chooses
    port       integer CHECK (port BETWEEN 1 AND 65535),
    hosts      text[] NOT NULL DEFAULT '{}',     -- domain names served by this workload
    spec       jsonb NOT NULL DEFAULT '{}',      -- limits, env references, health check
    generation bigint NOT NULL DEFAULT 1,        -- bump on every change of the desired spec
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Observed state: written by the per-node agent. No foreign key to nodes on purpose:
-- an agent may report before an operator has registered its node.
CREATE TABLE engine.instances (
    node_id     text NOT NULL,
    id          text NOT NULL,                   -- container id
    workload_id text,
    name        text NOT NULL,
    image       text NOT NULL,
    state       text NOT NULL,                   -- created | running | paused | exited | ...
    exit_code   bigint,
    health      text,                            -- healthy | unhealthy | starting | NULL
    updated_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (node_id, id)
);
CREATE INDEX instances_workload_idx ON engine.instances (workload_id);

-- Routing table: written by the controller from ready instances (or by a client for static
-- setups), read by the edge. Every change fires NOTIFY engine_routes.
CREATE TABLE engine.routes (
    host       text PRIMARY KEY,
    upstreams  text[] NOT NULL CHECK (cardinality(upstreams) > 0), -- "address:port"
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE FUNCTION engine.notify_routes() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('engine_routes', '');
    RETURN NULL;
END
$$;

CREATE TRIGGER routes_notify
    AFTER INSERT OR UPDATE OR DELETE ON engine.routes
    FOR EACH STATEMENT EXECUTE FUNCTION engine.notify_routes();
