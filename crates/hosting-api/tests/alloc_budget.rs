//! Allocation budget for one request through the router (measurement
//! standard MS-4, audit 2026-12-09 wave 2): `GET /healthz` end-to-end
//! through the production router wiring, with the counting allocator
//! installed. The committed `alloc_budget.budget` is the ceiling.
//!
//! Probe-only: `alloc-kit` wraps the system allocator; the library
//! itself stays unsafe-free.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hosting_api::AppState;
use metrics_kit::Registry;
use tower::ServiceExt;

#[global_allocator]
static TRACKING: alloc_kit::Tracking = alloc_kit::Tracking;

#[tokio::test]
async fn alloc_budget_healthz_request() {
    // Setup stays outside the measured window.
    let tmp = tempfile::tempdir().expect("tempdir");
    let tenant_root = tmp.path().join("tenants");
    std::fs::create_dir_all(&tenant_root).expect("tenant root");
    let jobs_dir = tmp.path().join("jobs");
    std::fs::create_dir_all(&jobs_dir).expect("jobs dir");
    let backup_script = tmp.path().join("tenant-backup.sh");
    std::fs::write(&backup_script, "#!/bin/sh\nexit 0\n").expect("backup script");
    let state = Arc::new(
        AppState::new(
            tenant_root,
            backup_script,
            Arc::new(Registry::new()),
            jobs_dir,
            None,
            false,
        )
        .expect("state"),
    );
    let app = state.router();

    // Warmup on a clone: the first request pays lazy init (router
    // layers, tracker), and `app` stays alive so nothing allocated
    // before the window is freed inside it.
    let warm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("warmup");
    assert_eq!(warm.status(), StatusCode::OK);
    drop(warm);

    alloc_kit::reset();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("infallible router");
    assert_eq!(response.status(), StatusCode::OK);
    std::hint::black_box(&response);

    let snap = alloc_kit::snapshot();
    let path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/alloc_budget.budget"
    ));
    let budgets = alloc_kit::load_budget_file(path).expect("budget file loads");
    let (name, budget) = budgets
        .iter()
        .find(|(n, _)| n == "hosting-api-healthz-request")
        .expect("hosting-api-healthz-request entry");
    budget
        .check(name, snap)
        .unwrap_or_else(|v| panic!("{v}; snapshot {snap:?}"));
}
