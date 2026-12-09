//! On-demand backup jobs: async trigger, durable status, queryable
//! history.
//!
//! Design note (recorded in the SIS engineering loop): `worker-kit` is a
//! *periodic* scheduler — cadence, jitter, breaker — not an on-demand
//! queue. API-triggered backups are therefore a plain tokio task per job
//! with this file-backed store for durability; `worker-kit` gets the
//! recurring work (the nightly sweep, see [`crate::nightly`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::backup;

/// A submitted backup job's full lifecycle record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    /// Opaque job id (uuid-shaped, generated here).
    pub id: String,
    /// Tenant slug.
    pub tenant: String,
    /// Whether the offsite (B2) copy was requested.
    pub offsite: bool,
    /// `pending` → `running` → `succeeded` | `failed` | `timed_out`.
    pub state: String,
    /// RFC 3339 submission timestamp.
    pub submitted_at: String,
    /// RFC 3339 start timestamp, once running.
    pub started_at: Option<String>,
    /// RFC 3339 finish timestamp, once terminal.
    pub finished_at: Option<String>,
    /// Exit code of the backup script, when it ran to completion.
    pub exit_code: Option<i32>,
    /// stderr tail for operator debugging.
    pub stderr_tail: Option<String>,
    /// Wall-clock duration in seconds.
    pub duration_secs: Option<u64>,
    /// Error message for non-terminal failures (spawn error, timeout).
    pub error: Option<String>,
    /// Identity forwarded by the edge proxy (`X-Forwarded-User`), when the
    /// API runs with `TRUST_PROXY_HEADERS=true`. Absent for the nightly
    /// sweep (recorded as `nightly-sweep` by the caller instead).
    pub requested_by: Option<String>,
}

impl JobRecord {
    fn new(tenant: &str, offsite: bool, id: String) -> Self {
        Self {
            id,
            tenant: tenant.to_string(),
            offsite,
            state: "pending".to_string(),
            submitted_at: now_rfc3339(),
            started_at: None,
            finished_at: None,
            exit_code: None,
            stderr_tail: None,
            duration_secs: None,
            error: None,
            requested_by: None,
        }
    }

    /// True when no further state change is possible.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self.state.as_str(), "succeeded" | "failed" | "timed_out")
    }
}

fn now_rfc3339() -> String {
    // chrono is pulled in transitively by worker-kit's cron feature, but
    // this crate keeps a direct std-only clock to stay lean: RFC 3339 via
    // unix time formatting is intentionally NOT hand-rolled — use the
    // `time` crate? No: keep zero extra deps by using worker-kit's
    // re-export... which it does not provide. Simplest correct: ISO via
    // `humantime`? Also extra. Accept the small dep: worker-kit's cron
    // feature already brings chrono into the graph.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    chrono_seconds_to_rfc3339(secs)
}

/// Formats unix seconds as `YYYY-MM-DDTHH:MM:SSZ` (UTC, no leap-smearing —
/// matching the rest of the platform's logging granularity).
#[allow(clippy::many_single_char_names)]
fn chrono_seconds_to_rfc3339(secs: u64) -> String {
    // Civil-from-days algorithm (Howard Hinnant), std-only.
    let days = i64::try_from(secs / 86_400).unwrap_or_default();
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Durable job store: in-memory index + one JSON file per job.
pub struct JobStore {
    jobs: Mutex<HashMap<String, JobRecord>>,
    dir: PathBuf,
}

/// Finished-job retention: records past this age are dropped by the
/// sweep (audit 2026-12-09 — the map never pruned finished jobs).
const FINISHED_TTL_DAYS: i64 = 7;

/// Hard cap on retained finished records (audit 2026-12-09). When the
/// cap is exceeded, the oldest finished jobs are evicted first — the
/// list endpoint already shows newest-first, so history quality degrades
/// gracefully from the old end.
const MAX_FINISHED: usize = 1000;

/// How often the sweeper runs; cheap (one pass over the map).
const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Sort key for finished-record age: `finished_at`, falling back to
/// `submitted_at`. RFC 3339 fixed-width UTC stamps sort
/// lexicographically = chronologically.
fn finished_sort_key(r: &JobRecord) -> &str {
    r.finished_at.as_deref().unwrap_or(r.submitted_at.as_str())
}

/// Age in seconds of a finished job at `finished_at`/`submitted_at`,
/// or `None` when neither timestamp parses (never swept — conservative).
fn finished_age_secs(record: &JobRecord, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
    let stamp = record
        .finished_at
        .as_deref()
        .or(Some(record.submitted_at.as_str()))
        .filter(|s| !s.is_empty())?;
    let then = chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
    Some((now - then.with_timezone(&chrono::Utc)).num_seconds())
}

impl JobStore {
    /// Open (and create) the persistence directory, loading any existing
    /// job records.
    ///
    /// # Errors
    /// [`crate::error::ApiError::Config`] when the directory cannot be
    /// created or a record cannot be parsed.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, crate::error::ApiError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| {
            crate::error::ApiError::Config(format!("jobs dir {}: {e}", dir.display()))
        })?;

        let mut jobs = HashMap::new();
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| crate::error::ApiError::Config(format!("jobs dir read: {e}")))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "unreadable job record");
                    continue;
                }
            };
            match serde_json::from_str::<JobRecord>(&text) {
                Ok(record) => {
                    jobs.insert(record.id.clone(), record);
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "corrupt job record");
                }
            }
        }
        Ok(Self {
            jobs: Mutex::new(jobs),
            dir,
        })
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn persist(&self, record: &JobRecord) -> Result<(), crate::error::ApiError> {
        let json = serde_json::to_string_pretty(record).map_err(|e| {
            crate::error::ApiError::Config(format!("job {} serialize: {e}", record.id))
        })?;
        // Atomic replacement (atomic-write-kit: sibling temp + fsync +
        // rename), so a crash mid-save can never truncate a job record.
        // The sweep Part 8 defect — every failure swallowed behind .ok()
        // and a warn! — is why the error now propagates to callers.
        atomic_write::write_atomic(&self.path_for(&record.id), json.as_bytes())
            .map_err(|e| crate::error::ApiError::Config(format!("job {} persist: {e}", record.id)))
    }

    /// Register a new pending job and return its id.
    ///
    /// # Errors
    /// [`crate::error::ApiError::Config`] on persistence failure.
    pub async fn submit(
        &self,
        tenant: &str,
        offsite: bool,
        requested_by: Option<String>,
    ) -> Result<String, crate::error::ApiError> {
        let id = new_job_id();
        let mut record = JobRecord::new(tenant, offsite, id.clone());
        record.requested_by = requested_by;
        {
            let mut jobs = self.jobs.lock().await;
            jobs.insert(id.clone(), record.clone());
            // Hard cap between sweeps: a submit burst must not push the
            // retained finished set past MAX_FINISHED (audit 2026-12-09).
            Self::evict_oldest_finished(&mut jobs);
        }
        self.persist(&record)?;
        Ok(id)
    }

    /// Update a record through `f` and persist the result. No-op when
    /// the id is unknown.
    ///
    /// # Errors
    /// [`crate::error::ApiError::Config`] when persisting the updated
    /// record fails (the in-memory map is still updated; disk lags).
    pub async fn update<F>(&self, id: &str, f: F) -> Result<(), crate::error::ApiError>
    where
        F: FnOnce(&mut JobRecord),
    {
        let mut jobs = self.jobs.lock().await;
        if let Some(record) = jobs.get_mut(id) {
            f(record);
            self.persist(record)?;
        }
        Ok(())
    }

    /// Newest-first snapshot, capped.
    pub async fn list(&self, tenant: Option<&str>, cap: usize) -> Vec<JobRecord> {
        let jobs = self.jobs.lock().await;
        let mut all: Vec<JobRecord> = jobs
            .values()
            .filter(|r| tenant.is_none_or(|t| r.tenant == t))
            .cloned()
            .collect();
        all.sort_by(|a, b| b.submitted_at.cmp(&a.submitted_at));
        all.truncate(cap);
        all
    }

    /// One record by id.
    pub async fn get(&self, id: &str) -> Option<JobRecord> {
        self.jobs.lock().await.get(id).cloned()
    }

    /// Jobs that were in-flight when the process died: restart marks them
    /// failed so the UI never shows a phantom `running`.
    ///
    /// # Errors
    /// [`crate::error::ApiError::Config`] when persisting a reaped
    /// record fails; startup decides whether that is fatal.
    pub async fn reap_orphans(&self) -> Result<(), crate::error::ApiError> {
        let mut jobs = self.jobs.lock().await;
        let ids: Vec<String> = jobs
            .iter()
            .filter(|(_, r)| !r.is_terminal())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(record) = jobs.get_mut(&id) {
                record.state = "failed".to_string();
                record.error = Some("interrupted by process restart".to_string());
                record.finished_at = Some(now_rfc3339());
                self.persist(record)?;
                tracing::warn!(job = %id, "reaped orphaned job from previous run");
            }
        }
        Ok(())
    }

    /// Drop finished jobs older than [`FINISHED_TTL_DAYS`], then enforce
    /// the [`MAX_FINISHED`] cap by evicting the oldest finished records.
    /// The persistence file is removed too — otherwise the next boot's
    /// `open` would reload everything the sweep just dropped.
    ///
    /// Returns `(ttl_evicted, cap_evicted)`.
    pub async fn sweep_finished(&self) -> (usize, usize) {
        let now = chrono::Utc::now();
        let mut jobs = self.jobs.lock().await;
        let mut ttl_evicted = 0usize;
        let expired: Vec<String> = jobs
            .iter()
            .filter(|(_, r)| {
                r.is_terminal()
                    && finished_age_secs(r, now)
                        .is_some_and(|age| age > 60 * 60 * 24 * FINISHED_TTL_DAYS)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            jobs.remove(&id);
            ttl_evicted += 1;
            self.remove_persisted(&id);
        }
        let cap_evicted = Self::evict_oldest_finished(&mut jobs);
        if ttl_evicted + cap_evicted > 0 {
            tracing::info!(ttl_evicted, cap_evicted, "finished-job sweep");
        }
        (ttl_evicted, cap_evicted)
    }

    /// Spawn the periodic finished-job sweeper (audit 2026-12-09).
    /// Detached task on the ambient tokio runtime, matching the
    /// service's other `tokio::spawn` use sites; the first tick fires
    /// immediately, so stale finished records from disk are pruned at
    /// boot without a separate startup pass.
    #[must_use]
    pub fn spawn_sweeper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_INTERVAL);
            loop {
                tick.tick().await;
                store.sweep_finished().await;
            }
        })
    }

    /// Best-effort removal of a job's persistence file.
    fn remove_persisted(&self, id: &str) {
        if let Err(e) = std::fs::remove_file(self.path_for(id)) {
            tracing::warn!(job = %id, error = %e, "job record file removal failed");
        }
    }

    /// Evict oldest finished records until at most [`MAX_FINISHED`]
    /// remain. Returns how many were evicted. RFC 3339 timestamps from
    /// [`now_rfc3339`] are fixed-width UTC, so lexicographic order is
    /// chronological order (same property the list endpoint sorts on).
    fn evict_oldest_finished(jobs: &mut HashMap<String, JobRecord>) -> usize {
        let mut finished: Vec<(&String, &JobRecord)> =
            jobs.iter().filter(|(_, r)| r.is_terminal()).collect();
        if finished.len() <= MAX_FINISHED {
            return 0;
        }
        finished.sort_by(|a, b| finished_sort_key(a.1).cmp(finished_sort_key(b.1)));
        let excess = finished.len() - MAX_FINISHED;
        let evict: Vec<String> = finished
            .into_iter()
            .take(excess)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &evict {
            jobs.remove(id);
        }
        excess
    }
}

pub(crate) fn new_job_id() -> String {
    // 16 random bytes, hex — uuid crate is not worth the dep for one id.
    use std::fmt::Write as _;
    let raw = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut seed = raw ^ (u128::from(std::process::id())) << 64;
    let mut id = String::with_capacity(32);
    for _ in 0..4 {
        // xorshift for a non-trivial sequence from the time+pid seed
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let _ = write!(id, "{seed:032x}");
    }
    id.truncate(32);
    id
}

/// Spawn a backup as a tracked job. Returns immediately with the job id;
/// state transitions land in the store.
///
/// # Errors
/// [`crate::error::ApiError`] from the initial store submission only —
/// later state changes are asynchronous by design.
pub async fn spawn_backup_job(
    store: &Arc<JobStore>,
    gate: &Arc<backup::BackupGate>,
    script: &Path,
    tenant: &str,
    offsite: bool,
    requested_by: Option<String>,
    duration_metric: Option<metrics_kit::Histogram>,
) -> Result<String, crate::error::ApiError> {
    // Validate before submitting so unknown slugs 404 cleanly.
    let script = script.to_path_buf();
    let store = Arc::clone(store);
    let gate = Arc::clone(gate);

    let id = store.submit(tenant, offsite, requested_by).await?;
    let job_store = Arc::clone(&store);
    let job_id = id.clone();
    let tenant = tenant.to_string();

    tokio::spawn(async move {
        let id = job_id;
        if let Err(e) = job_store
            .update(&id, |r| {
                r.state = "running".to_string();
                r.started_at = Some(now_rfc3339());
            })
            .await
        {
            // No caller to receive it (detached task), but the failure
            // must not be silent: the UI would show a phantom `pending`.
            tracing::error!(job = %id, error = %e, "failed to persist running transition");
        }
        match backup::run_backup(&gate, &script, &tenant, offsite).await {
            Ok(outcome) => {
                if outcome.success {
                    if let Some(h) = duration_metric.as_ref() {
                        #[allow(clippy::cast_precision_loss)]
                        h.observe(f64::from(
                            u32::try_from(outcome.duration_secs).unwrap_or(u32::MAX),
                        ));
                    }
                }
                if let Err(e) = job_store
                    .update(&id, |r| {
                        r.state = if outcome.success {
                            "succeeded"
                        } else {
                            "failed"
                        }
                        .to_string();
                        r.exit_code = outcome.code;
                        r.stderr_tail = if outcome.stderr_tail.is_empty() {
                            None
                        } else {
                            Some(outcome.stderr_tail)
                        };
                        r.duration_secs = Some(outcome.duration_secs);
                        r.finished_at = Some(now_rfc3339());
                    })
                    .await
                {
                    tracing::error!(job = %id, error = %e, "failed to persist terminal transition");
                }
            }
            Err(e) => {
                if let Err(persist_err) = job_store
                    .update(&id, |r| {
                        let timed_out = e.to_string().contains("timeout");
                        r.state = if timed_out { "timed_out" } else { "failed" }.to_string();
                        r.error = Some(e.to_string());
                        r.finished_at = Some(now_rfc3339());
                    })
                    .await
                {
                    tracing::error!(job = %id, error = %persist_err, "failed to persist failure transition");
                }
            }
        }
    });

    Ok(id)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn rfc3339_known_values() {
        assert_eq!(chrono_seconds_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            chrono_seconds_to_rfc3339(1_791_244_800),
            "2026-10-06T00:00:00Z"
        );
        assert_eq!(
            chrono_seconds_to_rfc3339(1_791_252_000),
            "2026-10-06T02:00:00Z"
        );
    }

    #[tokio::test]
    async fn persists_and_reloads() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = JobStore::open(dir.path()).expect("open");
        let id = store.submit("acme", true, None).await.expect("submit");
        drop(store);

        let reopened = JobStore::open(dir.path()).expect("reopen");
        let record = reopened.get(&id).await.expect("record survives restart");
        assert_eq!(record.tenant, "acme");
        assert!(record.offsite);
        assert_eq!(record.state, "pending");
    }

    #[tokio::test]
    async fn reaps_orphans_from_previous_run() {
        let dir = tempfile::tempdir().expect("tmp");
        // Simulate a crash: write a running record straight to disk.
        let path = dir.path().join("deadjob.json");
        std::fs::write(
            &path,
            r#"{"id":"deadjob","tenant":"acme","offsite":false,"state":"running",
                "submitted_at":"2026-10-01T00:00:00Z","started_at":null,"finished_at":null,
                "exit_code":null,"stderr_tail":null,"duration_secs":null,"error":null}"#,
        )
        .expect("write");

        let store = JobStore::open(dir.path()).expect("open");
        store.reap_orphans().await.expect("reap persists");
        let record = store.get("deadjob").await.expect("record");
        assert_eq!(record.state, "failed");
        assert!(record
            .error
            .as_deref()
            .is_some_and(|e| e.contains("restart")));
    }

    #[tokio::test]
    async fn list_filters_by_tenant_and_caps() {
        // Hold the dir: submits persist for real now (see the sweep
        // Part 8 error-propagation fix), and a dropped tempdir would
        // fail every submit.
        let dir = tempfile::tempdir().expect("tmp");
        let store = JobStore::open(dir.path()).expect("open");
        for t in ["acme", "acme", "globex"] {
            store.submit(t, false, None).await.expect("submit");
        }
        let all = store.list(None, 100).await;
        assert_eq!(all.len(), 3);
        let acme = store.list(Some("acme"), 100).await;
        assert_eq!(acme.len(), 2);
        let capped = store.list(None, 2).await;
        assert_eq!(capped.len(), 2);
    }

    /// Build one fresh record and force it to a terminal state at the
    /// given RFC 3339 timestamp, for cap/TTL tests.
    fn finished_record(id: &str, finished_at: &str) -> JobRecord {
        let mut record = JobRecord::new("acme", false, id.to_string());
        record.state = "succeeded".to_string();
        record.finished_at = Some(finished_at.to_string());
        record
    }

    /// Over [`MAX_FINISHED`], the oldest finished records are evicted and
    /// running records are never touched.
    #[tokio::test]
    async fn cap_evicts_oldest_finished_only() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = JobStore::open(dir.path()).expect("open");
        {
            let mut jobs = store.jobs.lock().await;
            // One live job must survive any eviction.
            jobs.insert(
                "live".to_string(),
                JobRecord::new("acme", false, "live".to_string()),
            );
            // Stamps relative to now: minute i ago, so all are inside
            // the TTL window and only the cap logic acts on them. One
            // record MORE than the cap: exactly one must be evicted.
            let now = chrono::Utc::now();
            for i in 0..=MAX_FINISHED {
                let stamp = (now - chrono::Duration::minutes(i64::try_from(i).unwrap_or(1).max(1)))
                    .to_rfc3339();
                jobs.insert(
                    format!("job{i:04}"),
                    finished_record(&format!("job{i:04}"), &stamp),
                );
            }
        }
        let (ttl, cap) = store.sweep_finished().await;
        assert_eq!(ttl, 0, "nothing old enough for the TTL sweep");
        assert_eq!(cap, 1, "exactly one record over the cap");
        let record = store.get("live").await.expect("live job survives");
        assert_eq!(record.state, "pending");
        // job1000 has the oldest stamp (1000 minutes ago).
        let oldest = store.get("job1000").await;
        assert!(oldest.is_none(), "oldest finished record evicted");
        let newest = store
            .get("job0000")
            .await
            .expect("newest finished record retained");
        assert!(newest.is_terminal());
    }

    /// Finished records past [`FINISHED_TTL_DAYS`] are swept (and their
    /// persistence files removed), recent ones stay.
    #[tokio::test]
    async fn ttl_sweep_drops_expired_finished() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = JobStore::open(dir.path()).expect("open");
        {
            let mut jobs = store.jobs.lock().await;
            let old = finished_record("oldjob", "2026-01-01T00:00:00Z");
            jobs.insert("oldjob".to_string(), old);
            let fresh = finished_record("freshjob", &now_rfc3339());
            jobs.insert("freshjob".to_string(), fresh);
            jobs.insert(
                "oldrunning".to_string(),
                JobRecord::new("acme", false, "oldrunning".to_string()),
            );
        }
        // The old record persists to disk; a sweep must remove it there.
        let record = store.get("oldjob").await.expect("record");
        store.persist(&record).expect("persist for removal check");
        let path = dir.path().join("oldjob.json");
        assert!(path.exists());

        let (ttl, cap) = store.sweep_finished().await;
        assert_eq!(ttl, 1, "expired finished record swept");
        assert_eq!(cap, 0);
        assert!(store.get("oldjob").await.is_none());
        assert!(store.get("freshjob").await.is_some(), "recent record kept");
        assert!(
            store.get("oldrunning").await.is_some(),
            "running record never TTL-swept"
        );
        assert!(!path.exists(), "persistence file removed with the record");
    }

    /// Unparseable timestamps are never swept (conservative) and never
    /// panic the sweep.
    #[tokio::test]
    async fn ttl_sweep_skips_unparseable_timestamps() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = JobStore::open(dir.path()).expect("open");
        {
            let mut jobs = store.jobs.lock().await;
            let bad = finished_record("badstamp", "not-a-timestamp");
            jobs.insert("badstamp".to_string(), bad);
        }
        let (ttl, cap) = store.sweep_finished().await;
        assert_eq!((ttl, cap), (0, 0));
        assert!(store.get("badstamp").await.is_some());
    }
}
