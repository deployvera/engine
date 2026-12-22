-- SPDX-License-Identifier: FSL-1.1-ALv2
-- Engine schema contract, version 5: liveness of the components.
-- Additive only. Each long-running component upserts its own row every time it finishes a pass
-- (at most every few seconds), so "is the controller alive" is one read, not a guess.

CREATE TABLE engine.heartbeats (
    component text PRIMARY KEY,                  -- controller | edge
    seen_at   timestamptz NOT NULL DEFAULT now(),
    detail    jsonb NOT NULL DEFAULT '{}'        -- small facts, e.g. {"routes": 12}
);
