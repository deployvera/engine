// SPDX-License-Identifier: FSL-1.1-ALv2
//! Runs the Node tests of the Edge view's layout (`tests/js/layout.test.cjs`). The layout is plain
//! JavaScript that the admin UI serves as a static file, so its checks (frames do not overlap, no link runs
//! over a card, no two links lie on top of each other, services are grouped) live next to it in Node's own
//! test runner. Skipped, loudly, where `node` is not installed.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn the_edge_layout_holds_at_the_size_of_a_real_board() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/js/layout.test.cjs");
    let out = match Command::new("node").arg("--test").arg(&file).output() {
        Ok(out) => out,
        Err(e) => {
            eprintln!("skipped: node is not available ({e})");
            return;
        }
    };
    assert!(
        out.status.success(),
        "node --test failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
