// SPDX-License-Identifier: AGPL-3.0-only
//! Builder: runs BuildKit (with the Railpack frontend) on a dedicated build host to produce
//! small multi-stage images and push them to the registry. Nothing is built on a production node.
//!
//! No code yet: the flow is described in `docs/tr/mimari.md` section 3.2.
