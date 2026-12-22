-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Ties a route the controller wrote to its workload. Without this a deploy that ended while its
-- workload was being deleted could write the route again after the delete: nobody owned it, nothing
-- removed it, and its host could not be used again. Routes left behind that way are removed here.
-- Hand-written routes (workload_id NULL) are not touched. Binaries of version 16 keep working.
--
-- Rollback (by hand):
--   ALTER TABLE engine.routes DROP CONSTRAINT routes_workload_id_fkey;
--   DELETE FROM engine.schema_version WHERE version = 17;
DELETE FROM engine.routes r
 WHERE r.workload_id IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM engine.workloads w WHERE w.id = r.workload_id);
ALTER TABLE engine.routes
    ADD CONSTRAINT routes_workload_id_fkey
    FOREIGN KEY (workload_id) REFERENCES engine.workloads (id) ON DELETE CASCADE;
