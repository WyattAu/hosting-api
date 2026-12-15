//! Drift gate for the generated attack-surface report: the committed
//! `docs/SECURITY-SURFACE.md` must equal what the generator renders from
//! the current router source. Regenerate with
//! `cargo run -p hosting-api --example security_surface -- --write`.

#![allow(clippy::expect_used)]

#[allow(dead_code)]
#[path = "../examples/security_surface.rs"]
mod security_surface;

use std::path::Path;

/// Repo-root artifact, relative to this crate.
fn artifact_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/SECURITY-SURFACE.md")
}

#[test]
fn committed_report_matches_the_router() {
    let rendered = security_surface::render().expect("generator runs");
    let committed = std::fs::read_to_string(artifact_path()).expect("artifact exists");
    assert_eq!(
        committed, rendered,
        "docs/SECURITY-SURFACE.md is stale; regenerate with `cargo run -p hosting-api --example security_surface -- --write`"
    );
}
