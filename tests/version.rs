//! `--version` names the commit the binary was built from; the deploy checks images with it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

#[test]
fn version_prints_the_build_marker_without_starting_the_router() {
    let out = Command::new(env!("CARGO_BIN_EXE_graphrt-router"))
        .arg("--version")
        // No router settings at all: it must answer before reading them.
        .env_clear()
        .output()
        .expect("run the router");
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf8");
    assert!(text.contains(graphrt_router::build_info::MARKER), "{text}");
    assert!(text.starts_with("graphrt-router "), "{text}");
}
