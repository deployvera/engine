// SPDX-License-Identifier: FSL-1.1-ALv2
//! Per-node agent. First slices: follow Docker events without polling, print container state
//! changes as JSON lines and, when configured, mirror them into the `engine.instances` table.

pub mod docker;
pub mod sink;
pub mod state;
