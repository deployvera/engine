-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 4: where an environment variable applies.
-- Additive only: existing rows keep their meaning (runtime).

--   runtime = in the running container (the default, as before)
--   build   = only while building (BuildKit secret; never in the image or the container)
--   both    = both of the above
ALTER TABLE engine.workload_env
    ADD COLUMN scope text NOT NULL DEFAULT 'runtime'
        CHECK (scope IN ('runtime', 'build', 'both'));
