-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 30: traffic per workload and hour, written by the edge
-- (crates/contract/src/traffic.rs), and a change of `spec.edge` (maintenance mode, redirects,
-- headers, password) now reaches the edge at once instead of at its next resync.
-- Additive: older binaries ignore the table; an older edge only reads the routes it is told about.
--
-- Rollback (by hand):
--   DROP TRIGGER workloads_edge_notify ON engine.workloads;
--   DROP TABLE engine.traffic;
--   DELETE FROM engine.schema_version WHERE version = 30;
CREATE TABLE engine.traffic (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    hour        timestamptz NOT NULL,
    data        jsonb NOT NULL,
    PRIMARY KEY (workload_id, hour)
);

CREATE TRIGGER workloads_edge_notify
    AFTER UPDATE OF spec ON engine.workloads
    FOR EACH ROW WHEN (OLD.spec -> 'edge' IS DISTINCT FROM NEW.spec -> 'edge')
    EXECUTE FUNCTION engine.notify_routes();
