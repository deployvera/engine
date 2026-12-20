-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 6: shadow builds.
-- Additive only: existing rows are normal releases and keep their meaning.

-- A shadow release is built and measured, its image removed, and it is never started: it ends as
-- `shadowed` (or `failed` / `cancelled` as any release). It never becomes live, is never rolled
-- back to and never counts for image or log retention of the normal releases.
--   external    = what the platform reports about the other builder:
--                 {"status": "finished" | "failed" | "cancelled", "seconds": number}
--   build_stats = what the engine measured: {"seconds": number, "image_bytes": number | null,
--                 "strategy": "dockerfile" | "railpack"}
ALTER TABLE engine.releases
    ADD COLUMN kind        text NOT NULL DEFAULT 'normal' CHECK (kind IN ('normal', 'shadow')),
    ADD COLUMN external    jsonb,
    ADD COLUMN build_stats jsonb;

ALTER TABLE engine.releases DROP CONSTRAINT IF EXISTS releases_status_check;
ALTER TABLE engine.releases ADD CONSTRAINT releases_status_check CHECK (status IN
    ('queued', 'building', 'built', 'deploying', 'live', 'superseded', 'failed', 'cancelled',
     'shadowed'));

-- Defence in depth: whatever the controller does, a shadow release cannot reach a deploy state.
ALTER TABLE engine.releases ADD CONSTRAINT releases_shadow_never_runs CHECK
    (kind = 'normal' OR status IN ('queued', 'building', 'shadowed', 'failed', 'cancelled'));

-- The report and the queue limit read shadow releases only.
CREATE INDEX releases_shadow_idx ON engine.releases (created_at) WHERE kind = 'shadow';
