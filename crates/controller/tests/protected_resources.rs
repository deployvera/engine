// SPDX-License-Identifier: FSL-1.1-ALv2
//! A malformed `ENGINE_PROTECTED_RESOURCES` stops `engine-controller` before it opens anything.

#[test]
fn a_malformed_protected_resource_list_refuses_to_start() {
    let work = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_engine-controller"))
        .env_clear()
        .env("ENGINE_DATABASE_URL", "postgres://nobody@127.0.0.1:1/none")
        .env("ENGINE_WORK_DIR", work.path())
        .env("ENGINE_PROTECTED_RESOURCES", "not-a-uuid")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ENGINE_PROTECTED_RESOURCES"), "{stderr}");
}
