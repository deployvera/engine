// SPDX-License-Identifier: AGPL-3.0-only
//! Per-node agent. First slices: follow Docker events without polling, print container state
//! changes as JSON lines and, when configured, mirror them into the `engine.instances` table.

pub mod docker;
pub mod sink;
pub mod state;
