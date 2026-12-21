-- SPDX-License-Identifier: AGPL-3.0-only
-- Engine schema contract, version 10: host maintenance actions (docs/admin-ui.md).
-- Loosens two CHECK constraints of engine.container_actions (version 9) so that a row can name the
-- host itself (container_id 'host') and the two maintenance actions. Nothing is removed; binaries of
-- version 9 never write such rows and ignore them.
ALTER TABLE engine.container_actions
    DROP CONSTRAINT container_actions_container_id_check,
    DROP CONSTRAINT container_actions_action_check;
ALTER TABLE engine.container_actions
    ADD CONSTRAINT container_actions_container_id_check
        CHECK (container_id ~ '^[0-9a-f]{12}$' OR container_id = 'host'),
    ADD CONSTRAINT container_actions_action_check
        CHECK (action IN ('start', 'stop', 'restart', 'prune-builder', 'prune-images'));
