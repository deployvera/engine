-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 35: the operator's projects and environments for the engine's
-- own workloads. Additive; 34, 36 and 37 belong to other branches. Kept out of `spec` so that an
-- older binary, which refuses unknown spec fields, still reads every workload. Older binaries
-- ignore both tables.
--
-- A project with workloads cannot be deleted (the foreign key refuses). A deleted workload takes
-- its membership with it.
--
-- Rollback (by hand):
--   DROP TABLE engine.workload_projects, engine.projects;
--   DELETE FROM engine.schema_version WHERE version = 35;
CREATE TABLE engine.projects (
    id   bigserial PRIMARY KEY,
    name text NOT NULL UNIQUE
);

CREATE TABLE engine.workload_projects (
    workload_id text PRIMARY KEY REFERENCES engine.workloads (id) ON DELETE CASCADE,
    project_id  bigint NOT NULL REFERENCES engine.projects (id),
    environment text NOT NULL
);
