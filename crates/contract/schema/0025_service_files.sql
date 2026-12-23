-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 25: small files the operator mounts read-only into the services
-- of a Compose workload whose text is stored in the engine (`spec.compose.text`). Additive: older
-- binaries ignore the table, but they cannot read a workload that has `spec.compose.text`, so
-- create such a workload only after the controller and the API are both updated.
-- Migrate before starting the new controller and API.
--
-- `content` is sealed like an environment value; `bytes` is the size of the clear text.
--
-- Rollback (by hand; delete the workloads that have `spec.compose.text` first):
--   DROP TABLE engine.service_files;
--   DELETE FROM engine.schema_version WHERE version = 25;
CREATE TABLE engine.service_files (
    workload_id text NOT NULL REFERENCES engine.workloads (id) ON DELETE CASCADE,
    service     text NOT NULL,
    path        text NOT NULL,
    content     text NOT NULL,
    bytes       integer NOT NULL,
    PRIMARY KEY (workload_id, service, path)
);
