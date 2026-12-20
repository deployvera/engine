-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 7: scale to zero (docs/scale-to-zero.md).
-- Additive only. Nothing reads these columns unless the components run with ENGINE_SLEEP=true.

--   sleep_after_secs  seconds without requests before the workload sleeps; NULL = never sleeps
--   asleep            the container is stopped (kept, not removed) and the route points at the waker
--   last_active_at    last time the edge saw a request or an open connection for one of its hosts
ALTER TABLE engine.workloads
    ADD COLUMN sleep_after_secs integer CHECK (sleep_after_secs IS NULL OR sleep_after_secs > 0),
    ADD COLUMN asleep           boolean NOT NULL DEFAULT false,
    ADD COLUMN last_active_at   timestamptz;
