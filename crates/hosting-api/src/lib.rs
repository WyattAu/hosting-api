//! Hosting control-plane API.
//!
//! Reads tenant state from the on-disk layout produced by
//! `ops/tenant-provision.sh` (SIS) and wraps `tenant-backup.sh` behind an
//! authenticated-by-network-position HTTP surface. Designed to bind on
//! `127.0.0.1` inside the hosting VM and be exposed only through the edge
//! proxy with auth in front of it.
//!
//! # Endpoints
//!
//! | Method | Path | Purpose |
//! |--------|------|---------|
//! | GET | `/healthz` | liveness (estate `healthkit`) |
//! | GET | `/readyz` | readiness over real dependencies (backup script, job store) |
//! | GET | `/metrics` | Prometheus exposition |
//! | GET | `/api/tenants` | all tenants with live status |
//! | GET | `/api/tenants/{tenant}` | one tenant |
//! | POST | `/api/tenants/{tenant}/backup?offsite=true` | trigger backup |
//! | GET | `/api/usage` | metered usage and price for every tenant |
//! | GET | `/api/tenants/{tenant}/usage` | metered usage and price for one tenant |
//! | GET | `/api/tenants/{tenant}/ledger` | durable charge statement (ledger-kit) |
//!
//! Secrets from `.credentials` are parsed server-side but never serialised.

pub mod auth;
pub mod backup;
pub mod error;
pub mod jobs;
pub mod ledger;
pub mod nightly;
pub mod passkeys;
mod runtime_metrics;
pub mod tenants;
pub mod usage;

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use metrics_kit::{Counter, Gauge, Registry};
use serde::Deserialize;
use webauthn_kit::{AuthenticationResponse, RegistrationResponse};

use crate::backup::BackupGate;
use crate::jobs::JobStore;
use crate::tenants::TenantRoot;

/// Shared handler state.
pub struct AppState {
    /// Tenant directory root.
    root: TenantRoot,
    /// Path to `tenant-backup.sh`.
    backup_script: PathBuf,
    /// Per-tenant backup mutual exclusion.
    pub gate: Arc<BackupGate>,
    /// Metrics registry (dogfood: `metrics-kit` via `telemetry-init`).
    registry: Arc<Registry>,
    /// Durable backup-job history.
    pub jobs: Arc<JobStore>,
    /// Bearer token for `/api/*` (`None` = API closed).
    pub api_token: Option<String>,
    /// Trust `X-Forwarded-User` from the edge proxy for audit identity.
    /// Only enable when the API is unreachable except through the edge.
    pub trust_proxy_headers: bool,
    /// Passkey ceremonies; `None` when passkeys are not configured.
    pub passkeys: Option<Arc<passkeys::PasskeyState>>,
    /// cAdvisor exposition URL for per-tenant metering.
    pub cadvisor_url: Option<String>,
    /// Health checks (estate `healthkit`): readiness probes over real
    /// dependencies (backup script present, job store writable).
    pub health: std::sync::Arc<healthkit::HealthRegistry>,
    /// OIDC validator over the estate issuer (authbox). `None` until
    /// `HOSTING_OIDC_ISSUER` is set — the legacy static token then
    /// remains the only /api credential.
    pub oidc: Option<std::sync::Arc<oauth_toolkit::oidc_validator::OidcValidator>>,
    /// Metering window state and unit prices.
    pub meterer: usage::Meterer,
    /// Durable charge journal (always on; SQLite-backed when
    /// `HOSTING_LEDGER_DB` is set, else in-memory).
    pub ledger: Arc<ledger::UsageLedger>,

    /// Total backup requests accepted.
    metric_backups_total: Counter,
    /// Backup failures (non-zero exit or error).
    metric_backup_failures: Counter,
    /// Current count of tenants considered healthy.
    metric_tenants_up: Gauge,
    /// Backup wall-clock durations (seconds) — feeds the SLA story in the
    /// service catalogue ("backup window" promise to customers).
    metric_backup_duration: metrics_kit::Histogram,
    /// Request-latency percentiles (ms), recorded by the router
    /// middleware and read at scrape time (dogfood: `percentile-kit`,
    /// the same tracker kestrel's budget gate is built on).
    request_latency: percentile_kit::PercentileTracker,
    /// Scrape-time exports of [`Self::request_latency`] percentiles.
    metric_latency_p50_ms: Gauge,
    metric_latency_p99_ms: Gauge,
    /// The p99.9 export ("nines" — p99 vs p999 tripped clippy's
    /// `similar_names`).
    metric_latency_nines_ms: Gauge,
    /// Runtime-plane gauges (estate `rt-kit`) exported on `/metrics`.
    runtime_metrics: Arc<runtime_metrics::RuntimeMetrics>,
}

impl AppState {
    /// Build state from explicit parts (tests inject fixtures here).
    ///
    /// # Errors
    /// Propagates [`tenants::TenantRoot`] validation and metric
    /// registration errors.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_root: PathBuf,
        backup_script: PathBuf,
        registry: Arc<Registry>,
        jobs_dir: PathBuf,
        api_token: Option<String>,
        trust_proxy_headers: bool,
    ) -> Result<Self, error::ApiError> {
        let root = TenantRoot::new(tenant_root)?;
        let metric_backups_total = registry
            .counter(
                "hosting_backups_total",
                "Tenant backup runs triggered via the API.",
                &[],
            )
            .map_err(|e| error::ApiError::Config(e.to_string()))?;
        let metric_backup_failures = registry
            .counter(
                "hosting_backup_failures_total",
                "Tenant backup runs that failed.",
                &[],
            )
            .map_err(|e| error::ApiError::Config(e.to_string()))?;
        let metric_tenants_up = registry
            .gauge(
                "hosting_tenants_up",
                "Tenants whose compose services are all up and healthy.",
                &[],
            )
            .map_err(|e| error::ApiError::Config(e.to_string()))?;
        let metric_backup_duration = registry
            .histogram(
                "hosting_backup_duration_seconds",
                "Tenant backup wall-clock duration.",
                &[],
            )
            .map_err(|e| error::ApiError::Config(e.to_string()))?;
        let (metric_latency_p50_ms, metric_latency_p99_ms, metric_latency_nines_ms) =
            register_latency_gauges(&registry)?;
        let runtime_metrics = Arc::new(runtime_metrics::RuntimeMetrics::new(Arc::clone(&registry)));
        let health = std::sync::Arc::new(health_registry(&backup_script, &jobs_dir));
        let jobs = Arc::new(JobStore::open(jobs_dir)?);
        let passkeys = passkeys::PasskeyState::from_env()?;
        let cadvisor_url = std::env::var("HOSTING_CADVISOR_URL")
            .ok()
            .filter(|u| !u.trim().is_empty());
        let meterer = usage::Meterer::new(cadvisor_url.clone(), usage::MeteringConfig::from_env()?)
            .with_registry(registry.clone());
        // Durable metering journal (round 6 iter 51): SQLite-backed when
        // HOSTING_LEDGER_DB is set, in-memory otherwise. A configured-but-
        // broken path fails the boot — a silently absent billing journal
        // is exactly what the ledger exists to prevent. Outbox replay is
        // spawned by main after state construction (restore is async).
        // OIDC mode (round 7 iter 64): HOSTING_OIDC_ISSUER enables
        // authbox-issued JWTs as /api credentials (Admin realm role
        // required). Fail the boot on a bad issuer URL — a typo'd
        // identity configuration must not degrade to static-token-only
        // silently.
        let oidc = std::env::var("HOSTING_OIDC_ISSUER")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .map(|issuer| {
                let audience = std::env::var("HOSTING_OIDC_AUDIENCE")
                    .unwrap_or_else(|_| "hosting-api".to_string());
                let jwks_uri = std::env::var("HOSTING_OIDC_JWKS_URI")
                    .ok()
                    .filter(|u| !u.trim().is_empty());
                // Validate the URL but keep the operator's spelling:
                // issuer comparison is string equality against the
                // token's iss claim, and Url::parse adds a trailing "/"
                // to root-only issuers — which silently broke iss
                // matching (round 8 iter 69, live probe).
                url::Url::parse(&issuer)
                    .map_err(|e| error::ApiError::Config(format!("HOSTING_OIDC_ISSUER: {e}")))?;
                Ok::<_, error::ApiError>(std::sync::Arc::new(
                    oauth_toolkit::oidc_validator::OidcValidator::new(
                        oauth_toolkit::oidc_validator::OidcValidatorConfig {
                            issuer,
                            audience,
                            jwks_uri,
                        },
                    ),
                ))
            })
            .transpose()?;
        let metering_cfg = meterer.config().clone();
        let ledger_db = std::env::var("HOSTING_LEDGER_DB")
            .ok()
            .filter(|p| !p.trim().is_empty());
        let ledger = match ledger_db.as_deref() {
            Some(path) => Arc::new(ledger::UsageLedger::open(
                Some(std::path::Path::new(path)),
                &metering_cfg,
            )?),
            None => Arc::new(ledger::UsageLedger::open(None, &metering_cfg)?),
        };
        Ok(Self {
            root,
            backup_script,
            gate: Arc::new(BackupGate::default()),
            registry,
            jobs,
            api_token,
            trust_proxy_headers,
            passkeys,
            cadvisor_url,
            oidc,
            meterer,
            ledger,
            health,
            metric_backups_total,
            metric_backup_failures,
            metric_tenants_up,
            metric_backup_duration,
            request_latency: percentile_kit::PercentileTracker::new(),
            metric_latency_p50_ms,
            metric_latency_p99_ms,
            metric_latency_nines_ms,
            runtime_metrics,
        })
    }

    /// Tenant root path (for the nightly sweep's re-clone).
    #[must_use]
    pub fn tenant_root_path(&self) -> std::path::PathBuf {
        self.root.path().to_path_buf()
    }

    /// Backup script path (for the nightly sweep's re-clone).
    #[must_use]
    pub fn backup_script_path(&self) -> PathBuf {
        self.backup_script.clone()
    }

    /// Spawn the periodic runtime-plane sampler behind the `rt-kit`
    /// gauges on `/metrics` (detached task, the sweeper pattern). The
    /// first sample runs synchronously, so the gauges exist from boot.
    #[must_use]
    pub fn spawn_runtime_sampler(&self) -> tokio::task::JoinHandle<()> {
        self.runtime_metrics.spawn_sampler()
    }

    /// Build the application router. `/api/*` requires the bearer
    /// token; `/healthz` and `/metrics` stay open.
    pub fn router(self: Arc<Self>) -> Router {
        // Passkey ceremonies are deliberately NOT behind the bearer
        // middleware: login must be reachable unauthenticated, and
        // registration enforces its own bootstrap rule inside the handler.
        let passkey_routes = Router::new()
            .route("/register/begin", post(pk_register_begin))
            .route("/register/finish", post(pk_register_finish))
            .route("/login/begin", post(pk_login_begin))
            .route("/login/finish", post(pk_login_finish))
            .route("/me", get(pk_me));

        let api = Router::new()
            .route("/tenants", get(list_tenants))
            .route("/tenants/{tenant}", get(get_tenant))
            .route("/tenants/{tenant}/backup", post(trigger_backup))
            .route("/usage", get(get_usage_summary))
            .route("/tenants/{tenant}/usage", get(get_tenant_usage))
            .route("/tenants/{tenant}/ledger", get(get_tenant_ledger))
            .route("/jobs", get(list_jobs))
            .route("/jobs/{id}", get(get_job))
            .route("/tenants/{tenant}/jobs", get(list_tenant_jobs))
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&self),
                auth::require_bearer,
            ))
            // Estate `throttle-kit`: GCRA per client IP. The API is reached
            // through the edge proxy on the same host, so the loopback peer
            // is the one trusted hop and X-Forwarded-For carries the client.
            .layer(
                throttle_kit::RateLimitLayer::new(
                    throttle_kit::Quota::per_second(10),
                    throttle_kit::InMemoryBackend::new(),
                )
                .with_client_ip(throttle_kit::ClientIpConfig {
                    trusted_proxies: vec![loopback_net()],
                    num_trusted_hops: 1,
                    trusted_header: None,
                })
                .with_missing_client_policy(
                    throttle_kit::MissingClientPolicy::FallbackKey(std::borrow::Cow::Borrowed(
                        "unproxied",
                    )),
                ),
            );
        let open: Router<Arc<AppState>> = Router::new()
            .route("/healthz", get(healthz_liveness))
            .route("/readyz", get(readiness))
            .route("/metrics", get(metrics))
            .with_state(std::sync::Arc::clone(&self));
        Router::new()
            .merge(open)
            .nest("/api/auth/passkey", passkey_routes)
            .nest("/api", api)
            // Every served route lands in the percentile tracker
            // (estate standard §5: p50/p99 visibility; see
            // percentile-budgets.toml for the committed budgets).
            .layer(axum::middleware::from_fn_with_state(
                std::sync::Arc::clone(&self),
                record_latency,
            ))
            .with_state(self)
    }
}

/// Query parameters for the backup trigger.
#[derive(Debug, Deserialize, Default)]
pub struct BackupQuery {
    /// Also copy the snapshot to the offsite (B2) repository.
    offsite: Option<bool>,
}

/// `GET /readyz` - readiness over real dependencies (estate `healthkit`).
/// `GET /healthz` - liveness via estate `healthkit` (process-local).
async fn healthz_liveness() -> impl IntoResponse {
    Json(healthkit::LivenessResponse {
        status: healthkit::HealthStatus::Healthy,
    })
}

/// `GET /readyz` - readiness over real dependencies (estate `healthkit`).
async fn readiness(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let report = state.health.check_all().await;
    let ready = report
        .iter()
        .all(|c| c.status == healthkit::HealthStatus::Healthy);
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(&report)).into_response()
}

/// Estate `healthkit` registry: readiness reflects the dependencies the
/// control plane actually needs (backup script present and executable, job
/// store directory writable). Liveness stays process-local.
fn health_registry(
    backup_script: &std::path::Path,
    jobs_dir: &std::path::Path,
) -> healthkit::HealthRegistry {
    let registry = healthkit::HealthRegistry::new();
    let script = backup_script.to_path_buf();
    registry.add_check("backup-script", move || {
        let path = script.clone();
        async move {
            if path.is_file() && is_executable(&path) {
                Ok(healthkit::HealthStatus::Healthy)
            } else {
                Err(healthkit::HealthCheckError::CheckFailed(format!(
                    "backup script missing or not executable: {}",
                    path.display()
                )))
            }
        }
    });
    let dir = jobs_dir.to_path_buf();
    registry.add_check("jobs-store", move || {
        let path = dir.clone();
        async move {
            let probe = path.join(".readiness-probe");
            match std::fs::write(&probe, b"ok") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                    Ok(healthkit::HealthStatus::Healthy)
                }
                Err(e) => Err(healthkit::HealthCheckError::CheckFailed(format!(
                    "job store not writable: {}: {e}",
                    path.display()
                ))),
            }
        }
    });
    registry
}

/// Loopback CIDR: the edge proxy is the only direct peer (loopback-only
/// listener).
/// 127.0.0.0/8 parsed once. The literal is static; if the crate ever
/// rejects it the API runs with an empty allowlist, which the
/// `ClientIpConfig` default treats as "forwarded headers ignored" -
/// secure degradation, not a panic.
fn loopback_net() -> throttle_kit::IpNet {
    static NET: std::sync::OnceLock<throttle_kit::IpNet> = std::sync::OnceLock::new();
    *NET.get_or_init(|| {
        throttle_kit::IpNet::parse("127.0.0.0/8").unwrap_or_else(|_| {
            throttle_kit::IpNet::parse("0.0.0.0/0").unwrap_or_else(|_| {
                // Both literals are valid CIDRs; unreachable by construction.
                throttle_kit::IpNet::parse("1.0.0.0/8").unwrap_or_else(|_| unreachable!())
            })
        })
    })
}

/// Unix executable-bit test without pulling a capability crate.
#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

/// Edge-forwarded identity for the audit trail. Only meaningful when
/// `trust_proxy_headers` is on; an unauthenticated caller able to reach
/// the API directly could forge this header, which is why the default is
/// off and the listener is loopback-only.
fn forwarded_user(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("X-Forwarded-User")
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 128
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-._@".contains(c))
        })
}

/// Register the scrape-time exports for the request-latency tracker.
/// Returns the p50/p99/p99.9 gauges in that order.
fn register_latency_gauges(registry: &Registry) -> Result<(Gauge, Gauge, Gauge), error::ApiError> {
    let reg = |name: &str, help: &str| {
        registry
            .gauge(name, help, &[])
            .map_err(|e| error::ApiError::Config(e.to_string()))
    };
    Ok((
        reg(
            "hosting_request_latency_p50_ms",
            "Median HTTP request latency over the tracker's sliding window (percentile-kit).",
        )?,
        reg(
            "hosting_request_latency_p99_ms",
            "99th-percentile HTTP request latency (percentile-kit).",
        )?,
        reg(
            "hosting_request_latency_p999_ms",
            "99.9th-percentile HTTP request latency (percentile-kit).",
        )?,
    ))
}

/// Records one request's wall-clock latency (ms) into the
/// [`percentile_kit::PercentileTracker`] on shared state. `record` is
/// wait-free, so the hot path pays one atomic add + one store.
async fn record_latency(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let start = std::time::Instant::now();
    let response = next.run(req).await;
    #[allow(clippy::cast_precision_loss)] // ms floats are the tracker's unit
    state.request_latency.record(f64::from(
        u32::try_from(start.elapsed().as_millis()).unwrap_or(u32::MAX),
    ));
    response
}

async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    // Refresh the tenants-up gauge opportunistically; scrape-time cost is
    // one directory scan, acceptable at pilot scale.
    let tenants = state.root.all();
    let mut up = 0u64;
    for tenant in &tenants {
        if let Ok(creds) = state.root.credentials(tenant) {
            if state.root.status(tenant).await.is_ok_and(|s| s.healthy) {
                up += 1;
                tracing::debug!(tenant = %creds.tenant, domain = %creds.domain, "tenant healthy");
            }
        }
    }
    #[allow(clippy::cast_precision_loss)] // gauge values are f64 by design
    state
        .metric_tenants_up
        .set(f64::from(u32::try_from(up).unwrap_or(u32::MAX)));
    // Export the percentile-kit percentiles (p50/p99/p99.9; p99.99 joins
    // when percentile-kit grows a p9999 read). Empty tracker → gauges
    // hold their previous value (0 before first traffic).
    if let Some(p) = state.request_latency.p50() {
        state.metric_latency_p50_ms.set(p);
    }
    if let Some(p) = state.request_latency.p99() {
        state.metric_latency_p99_ms.set(p);
    }
    if let Some(p) = state.request_latency.p999() {
        state.metric_latency_nines_ms.set(p);
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.registry.render(),
    )
        .into_response()
}

async fn list_tenants(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<tenants::Tenant>>, error::ApiError> {
    let mut out = Vec::new();
    for tenant in state.root.all() {
        if let (Ok(creds), Ok(status)) = (
            state.root.credentials(&tenant),
            state.root.status(&tenant).await,
        ) {
            out.push(tenants::Tenant {
                credentials: creds,
                status,
            });
        }
    }
    Ok(Json(out))
}

async fn get_tenant(
    State(state): State<Arc<AppState>>,
    Path(tenant): Path<String>,
) -> Result<Json<tenants::Tenant>, error::ApiError> {
    let creds = state.root.credentials(&tenant)?;
    let status = state.root.status(&tenant).await?;
    Ok(Json(tenants::Tenant {
        credentials: creds,
        status,
    }))
}

async fn trigger_backup(
    State(state): State<Arc<AppState>>,
    Path(tenant): Path<String>,
    Query(query): Query<BackupQuery>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<serde_json::Value>), error::ApiError> {
    // Validate the tenant before submitting so unknown slugs get a clean
    // 404 rather than a job that fails later.
    state.root.tenant_dir(&tenant)?;

    let offsite = query.offsite.unwrap_or(false);
    // Identity resolution order: edge-forwarded user (when trusted — the
    // edge is the authenticated front door), else the passkey session
    // (the dashboard's direct path), else anonymous.
    let requested_by = match forwarded_user(&headers).filter(|_| state.trust_proxy_headers) {
        Some(user) => Some(user.to_string()),
        None => match state.passkeys.as_ref() {
            Some(pk) => pk.identity_from_header(&headers).await,
            None => None,
        },
    };
    tracing::info!(tenant = %tenant, offsite, requested_by = ?requested_by, "backup requested");
    state.metric_backups_total.inc();

    match jobs::spawn_backup_job(
        &state.jobs,
        &state.gate,
        &state.backup_script,
        &tenant,
        offsite,
        requested_by,
        Some(state.metric_backup_duration.clone()),
    )
    .await
    {
        Ok(job_id) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "job_id": job_id })),
        )),
        Err(e) => {
            state.metric_backup_failures.inc();
            tracing::error!(tenant = %tenant, error = %e, "backup submit failed");
            Err(e)
        }
    }
}

/// Passkey ceremonies return 503 when not configured.
fn pk_disabled() -> error::ApiError {
    error::ApiError::NotConfigured
}

async fn pk_register_begin(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    let Some(pk) = state.passkeys.as_ref() else {
        return Err(pk_disabled());
    };
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .filter(|u| {
            !u.is_empty()
                && u.len() <= 64
                && u.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-._@".contains(c))
        })
        .ok_or_else(|| error::ApiError::InvalidInput("invalid username".to_string()))?;
    // Bootstrap rule: the FIRST credential needs no auth (otherwise an
    // unconfigured platform could never be set up); later registrations
    // require the bearer token or an existing passkey session. These
    // routes sit outside require_bearer, so the check happens here.
    let bearer_ok = auth::bearer_matches(&state, &headers).await;
    let session = headers
        .get("X-Passkey-Session")
        .and_then(|v| v.to_str().ok());
    let session_user = match session {
        Some(t) => pk.session_user(t).await,
        None => None,
    };
    if !pk.may_register(bearer_ok, session_user.as_deref()).await {
        return Err(error::ApiError::Unauthorized(
            "registration requires an existing session (bootstrap credential already enrolled)"
                .to_string(),
        ));
    }
    Ok(Json(passkeys::register_begin(pk, username).await?))
}

async fn pk_register_finish(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    let Some(pk) = state.passkeys.as_ref() else {
        return Err(pk_disabled());
    };
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let challenge_id = body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let response: RegistrationResponse = serde_json::from_value(
        body.get("response")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    )
    .map_err(|e| error::ApiError::InvalidInput(format!("bad response: {e}")))?;
    Ok(Json(
        passkeys::register_finish(pk, username, challenge_id, &response).await?,
    ))
}

async fn pk_login_begin(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    let Some(pk) = state.passkeys.as_ref() else {
        return Err(pk_disabled());
    };
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    Ok(Json(passkeys::login_begin(pk, username).await?))
}

async fn pk_login_finish(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    let Some(pk) = state.passkeys.as_ref() else {
        return Err(pk_disabled());
    };
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let challenge_id = body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let response: AuthenticationResponse = serde_json::from_value(
        body.get("response")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    )
    .map_err(|e| error::ApiError::InvalidInput(format!("bad response: {e}")))?;
    Ok(Json(
        passkeys::login_finish(pk, username, challenge_id, &response).await?,
    ))
}

async fn pk_me(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    let Some(pk) = state.passkeys.as_ref() else {
        return Err(pk_disabled());
    };
    let token = headers
        .get("X-Passkey-Session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let user = pk
        .session_user(token)
        .await
        .ok_or_else(|| error::ApiError::TenantNotFound("session expired".to_string()))?;
    Ok(Json(serde_json::json!({ "user": user })))
}

/// `GET /api/usage` - every tenant's metering window and its price.
async fn get_usage_summary(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    let tenants = state.root.all();
    let totals = state
        .meterer
        .refresh(&tenants)
        .await
        .map_err(|e| error::ApiError::Upstream(e.to_string()))?;
    let rows: Vec<serde_json::Value> = tenants
        .iter()
        .map(|t| {
            let usage = totals.get(t);
            let charge = usage
                .and_then(|u| u.charge(state.meterer.config()).ok())
                .map(|c| c.amount.to_string());
            serde_json::json!({
                "tenant": t,
                "usage": usage,
                "charge": charge,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "metering_enabled": state.meterer.enabled(),
        "cadvisor_url": state.cadvisor_url,
        "currency": format!("{:?}", state.meterer.config().currency),
        "tenants": rows,
    })))
}

/// `GET /api/tenants/{tenant}/usage` - one tenant's metering window.
async fn get_tenant_usage(
    State(state): State<Arc<AppState>>,
    Path(tenant): Path<String>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    state.root.tenant_dir(&tenant)?;
    let totals = state
        .meterer
        .refresh(&state.root.all())
        .await
        .map_err(|e| error::ApiError::Upstream(e.to_string()))?;
    let usage = totals.get(&tenant);
    let charge = usage
        .and_then(|u| u.charge(state.meterer.config()).ok())
        .map(|c| c.amount.to_string());
    Ok(Json(serde_json::json!({
        "tenant": tenant,
        "metering_enabled": state.meterer.enabled(),
        "usage": usage,
        "charge": charge,
    })))
}

async fn list_jobs(State(state): State<Arc<AppState>>) -> Json<Vec<jobs::JobRecord>> {
    Json(state.jobs.list(None, 100).await)
}

/// `GET /api/tenants/{tenant}/ledger` — the durable charge statement:
/// derived balance and the most recent postings. The journal, not the
/// in-memory window, is the billing artifact (round 6 iter 51).
async fn get_tenant_ledger(
    State(state): State<Arc<AppState>>,
    Path(tenant): Path<String>,
) -> Result<Json<serde_json::Value>, error::ApiError> {
    state.root.tenant_dir(&tenant)?;
    let statement = state
        .ledger
        .tenant_statement(&tenant, 50, state.meterer.config().currency)
        .await
        .map_err(|e| error::ApiError::Upstream(e.to_string()))?;
    let (balance, postings) = statement;
    Ok(Json(serde_json::json!({
        "tenant": tenant,
        "durable": state.ledger.durable(),
        "currency": balance.balance.currency.code(),
        "balance": balance.balance.amount.to_string(),
        "postings": postings
            .iter()
            .map(|p| serde_json::json!({
                "id": p.id().to_string(),
                "recorded_at": p.recorded_at(),
                "memo": p.memo(),
                "amount": p.amount().amount.to_string(),
            }))
            .collect::<Vec<_>>(),
    })))
}

async fn get_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<jobs::JobRecord>, error::ApiError> {
    state
        .jobs
        .get(&id)
        .await
        .map(Json)
        .ok_or_else(|| error::ApiError::TenantNotFound(format!("job {id}")))
}

async fn list_tenant_jobs(
    State(state): State<Arc<AppState>>,
    Path(tenant): Path<String>,
) -> Result<Json<Vec<jobs::JobRecord>>, error::ApiError> {
    state.root.tenant_dir(&tenant)?;
    Ok(Json(state.jobs.list(Some(&tenant), 100).await))
}

#[cfg(test)]
mod percentile_parity_tests {
    //! Parity between the O(n) single-quantile read and the sorted
    //! nearest-rank reference (percentile-kit 1.2 `select_rank`).
    //!
    //! The metrics read path (`p50`/`p99`/`p999`) goes through the kit's
    //! `PercentileTracker::quantile`, which selects only the rank-th
    //! sample from an unsorted scratch copy. These pins keep the scrape
    //! gauges byte-identical to the previous sorted-snapshot reads.

    use percentile_kit::{nearest_rank, PercentileTracker};

    /// Fixed sample set (deterministic, mixed magnitudes, odd count so
    /// ranks land on real samples).
    fn fixed_samples() -> Vec<f64> {
        (0..301u32)
            .map(|i| match i % 3 {
                0 => f64::from(i) * 0.5,
                1 => f64::from(i) * 12.0,
                _ => f64::from(i) * 900.0,
            })
            .collect()
    }

    #[test]
    fn quantile_matches_sorted_nearest_rank_reference() {
        let samples = fixed_samples();
        let tracker = PercentileTracker::<512>::new();
        for value in &samples {
            tracker.record(*value);
        }
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        // The scrape path's conveniences and the generic read must all
        // agree with nearest_rank at the committed budgets.
        let reads = [
            (0.5, tracker.p50()),
            (0.99, tracker.p99()),
            (0.999, tracker.p999()),
            (0.5, tracker.quantile(0.5)),
            (0.99, tracker.quantile(0.99)),
            (0.999, tracker.quantile(0.999)),
        ];
        for (quantile, read) in reads {
            assert_eq!(
                read,
                nearest_rank(&sorted, quantile),
                "nearest-rank parity at q={quantile}"
            );
        }
    }

    #[test]
    fn empty_tracker_reads_none_like_sorted_reference() {
        let tracker = PercentileTracker::<512>::new();
        assert_eq!(tracker.p50(), None);
        assert_eq!(tracker.quantile(0.99), None);
    }
}
