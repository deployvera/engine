-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 8: an index for the queue.
-- Additive only: an index, no column or constraint changes.

-- The controller reads releases that are not finished on every pass (the build
-- queue, the shadow-build yield check, the work loop, /v1/status), always with a filter on these
-- four states. Terminal releases (live, superseded, failed, cancelled, shadowed) only ever pile up,
-- so without this every one of those reads scanned the whole table. The partial index holds only
-- the few rows that are in flight.
CREATE INDEX releases_open_idx ON engine.releases (status)
    WHERE status IN ('queued', 'building', 'built', 'deploying');
