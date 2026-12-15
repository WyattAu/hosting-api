//! Runtime-plane gauges on `/metrics`, sourced from the estate `rt-kit`
//! plane (ADR-0027/0028).
//!
//! A periodic sampler reads the process's procfs/cgroupfs files through
//! `rt-proc` and `rt-perf` and exports them as gauges. Every source is
//! optional: an unreadable file contributes no series (the gauge is
//! registered on the first successful read), never a panic (L-1).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use metrics_kit::{Gauge, Registry};
use rt_perf::{CgroupThrottle, Psi};
use rt_proc::{PageFaults, Pss, Rss};

/// How often the sampler refreshes the gauges. Procfs reads are cheap
/// (`smaps_rollup` is the only non-trivial one), so a scrape-friendly
/// cadence costs nothing measurable.
const SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// Raw text of every source behind one sample; `None` means the source
/// could not be read.
#[derive(Debug, Default, Clone, Copy)]
struct RuntimeSources<'a> {
    /// `/proc/self/status` (memory and faults live in `stat`).
    status: Option<&'a str>,
    /// `/proc/self/smaps_rollup`.
    smaps_rollup: Option<&'a str>,
    /// `/proc/self/stat`.
    stat: Option<&'a str>,
    /// `/proc/pressure/cpu`.
    psi_cpu: Option<&'a str>,
    /// `/proc/pressure/memory`.
    psi_memory: Option<&'a str>,
    /// `/proc/pressure/io`.
    psi_io: Option<&'a str>,
    /// The current cgroup's `cpu.stat`.
    cgroup_cpu_stat: Option<&'a str>,
}

/// One parsed runtime sample. Every field is `Option`: `None` means the
/// source was absent or unparseable, and the export omits that gauge.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RuntimeSample {
    rss_kb: Option<u64>,
    pss_kb: Option<u64>,
    uss_kb: Option<u64>,
    minor_faults: Option<u64>,
    major_faults: Option<u64>,
    psi_cpu_some_avg10: Option<u32>,
    psi_memory_some_avg10: Option<u32>,
    psi_memory_full_avg10: Option<u32>,
    psi_io_some_avg10: Option<u32>,
    psi_io_full_avg10: Option<u32>,
    cgroup_cpu_periods: Option<u64>,
    cgroup_cpu_throttled: Option<u64>,
    cgroup_cpu_throttled_usec: Option<u64>,
}

impl RuntimeSample {
    /// Parse one sample from source texts. Pure: no IO, so the fixture
    /// tests exercise exactly the daemon's parsing path.
    #[must_use]
    fn parse(sources: RuntimeSources<'_>) -> Self {
        let rss = sources.status.and_then(|text| Rss::parse_status(text).ok());
        let pss = sources
            .smaps_rollup
            .and_then(|text| Pss::parse_smaps_rollup(text).ok());
        let faults = sources
            .stat
            .and_then(|text| PageFaults::parse_stat(text).ok());
        let psi = |text: Option<&str>| text.and_then(|t| Psi::parse(t).ok());
        let psi_cpu = psi(sources.psi_cpu);
        let psi_memory = psi(sources.psi_memory);
        let psi_io = psi(sources.psi_io);
        let throttle = sources
            .cgroup_cpu_stat
            .and_then(|text| CgroupThrottle::parse_cpu_stat(text).ok());
        Self {
            rss_kb: rss.map(Rss::vm_rss_kb),
            pss_kb: pss.map(Pss::pss_kb),
            uss_kb: pss.map(Pss::uss_kb),
            minor_faults: faults.map(PageFaults::minor),
            major_faults: faults.map(PageFaults::major),
            psi_cpu_some_avg10: psi_cpu.map(|p| p.some().avg10()),
            psi_memory_some_avg10: psi_memory.map(|p| p.some().avg10()),
            psi_memory_full_avg10: psi_memory.and_then(Psi::full).map(rt_perf::PsiStall::avg10),
            psi_io_some_avg10: psi_io.map(|p| p.some().avg10()),
            psi_io_full_avg10: psi_io.and_then(Psi::full).map(rt_perf::PsiStall::avg10),
            cgroup_cpu_periods: throttle.map(CgroupThrottle::nr_periods),
            cgroup_cpu_throttled: throttle.map(CgroupThrottle::nr_throttled),
            cgroup_cpu_throttled_usec: throttle.map(CgroupThrottle::throttled_usec),
        }
    }

    /// Read one sample from the live process. Every unreadable source
    /// is `None`; nothing here can panic.
    #[must_use]
    fn read() -> Self {
        let status = std::fs::read_to_string(rt_proc::path::STATUS).ok();
        let smaps_rollup = std::fs::read_to_string(rt_proc::path::SMAPS_ROLLUP).ok();
        let stat = std::fs::read_to_string(rt_proc::path::STAT).ok();
        let psi_cpu = std::fs::read_to_string(rt_perf::path::PRESSURE_CPU).ok();
        let psi_memory = std::fs::read_to_string(rt_perf::path::PRESSURE_MEMORY).ok();
        let psi_io = std::fs::read_to_string(rt_perf::path::PRESSURE_IO).ok();
        let cgroup_cpu_stat = std::fs::read_to_string(rt_perf::path::CGROUP_CPU_STAT).ok();
        Self::parse(RuntimeSources {
            status: status.as_deref(),
            smaps_rollup: smaps_rollup.as_deref(),
            stat: stat.as_deref(),
            psi_cpu: psi_cpu.as_deref(),
            psi_memory: psi_memory.as_deref(),
            psi_io: psi_io.as_deref(),
            cgroup_cpu_stat: cgroup_cpu_stat.as_deref(),
        })
    }

    /// The gauge values this sample contributes, as
    /// `(name, help, value)`. `None` values register (and export)
    /// nothing.
    #[allow(clippy::cast_precision_loss)] // gauge values are f64 by design; KiB and fault counts are far below 2^53
    fn gauges(self) -> [(&'static str, &'static str, Option<f64>); 13] {
        let kib = |value: Option<u64>| value.map(|v| v as f64);
        let count = |value: Option<u64>| value.map(|v| v as f64);
        let percent = |value: Option<u32>| value.map(|v| f64::from(v) / 100.0);
        [
            (
                "hosting_process_rss_kb",
                "Resident set size of the API process, KiB (rt-proc VmRSS).",
                kib(self.rss_kb),
            ),
            (
                "hosting_process_pss_kb",
                "Proportional set size of the API process, KiB (rt-proc smaps_rollup Pss).",
                kib(self.pss_kb),
            ),
            (
                "hosting_process_uss_kb",
                "Unique set size of the API process, KiB (rt-proc Private_Clean + Private_Dirty).",
                kib(self.uss_kb),
            ),
            (
                "hosting_process_page_faults_minor",
                "Minor page faults taken by the API process (rt-proc min_flt).",
                count(self.minor_faults),
            ),
            (
                "hosting_process_page_faults_major",
                "Major page faults taken by the API process (rt-proc maj_flt).",
                count(self.major_faults),
            ),
            (
                "hosting_psi_cpu_some_avg10_percent",
                "CPU pressure, 10s average of the some line, percent (rt-perf).",
                percent(self.psi_cpu_some_avg10),
            ),
            (
                "hosting_psi_memory_some_avg10_percent",
                "Memory pressure, 10s average of the some line, percent (rt-perf).",
                percent(self.psi_memory_some_avg10),
            ),
            (
                "hosting_psi_memory_full_avg10_percent",
                "Memory pressure, 10s average of the full line, percent (rt-perf).",
                percent(self.psi_memory_full_avg10),
            ),
            (
                "hosting_psi_io_some_avg10_percent",
                "IO pressure, 10s average of the some line, percent (rt-perf).",
                percent(self.psi_io_some_avg10),
            ),
            (
                "hosting_psi_io_full_avg10_percent",
                "IO pressure, 10s average of the full line, percent (rt-perf).",
                percent(self.psi_io_full_avg10),
            ),
            (
                "hosting_cgroup_cpu_periods",
                "Cgroup CPU enforcement periods observed (rt-perf cpu.stat nr_periods).",
                count(self.cgroup_cpu_periods),
            ),
            (
                "hosting_cgroup_cpu_throttled",
                "Cgroup CPU periods throttled (cpu.stat nr_throttled).",
                count(self.cgroup_cpu_throttled),
            ),
            (
                "hosting_cgroup_cpu_throttled_usec",
                "Cgroup CPU time throttled, microseconds (cpu.stat throttled_usec).",
                count(self.cgroup_cpu_throttled_usec),
            ),
        ]
    }
}

/// The runtime-plane gauge set: registers each series lazily on the
/// first sample that has a value for it, so an absent source is an
/// absent series rather than a misleading zero.
pub(crate) struct RuntimeMetrics {
    registry: Arc<Registry>,
    gauges: Mutex<BTreeMap<&'static str, Gauge>>,
}

impl RuntimeMetrics {
    /// Create the exporter over `registry`.
    pub(crate) fn new(registry: Arc<Registry>) -> Self {
        Self {
            registry,
            gauges: Mutex::new(BTreeMap::new()),
        }
    }

    /// Export one sample: every present value becomes (or updates) its
    /// gauge; absent values register nothing. A registration failure is
    /// logged and skipped, never fatal.
    fn export(&self, sample: RuntimeSample) {
        let mut gauges = self.gauges.lock().unwrap_or_else(PoisonError::into_inner);
        for (name, help, value) in sample.gauges() {
            let Some(value) = value else {
                continue;
            };
            let gauge = match gauges.get(name) {
                Some(gauge) => gauge.clone(),
                None => match self.registry.gauge(name, help, &[]) {
                    Ok(gauge) => {
                        gauges.insert(name, gauge.clone());
                        gauge
                    }
                    Err(error) => {
                        tracing::warn!(metric = name, %error, "runtime gauge registration failed");
                        continue;
                    }
                },
            };
            gauge.set(value);
        }
    }

    /// One sampler pass: read the process and export.
    fn sample_once(&self) {
        self.export(RuntimeSample::read());
    }

    /// Spawn the periodic sampler (the sweeper pattern: detached task on
    /// the ambient runtime). The first pass runs synchronously so the
    /// gauges exist from boot.
    #[must_use]
    pub(crate) fn spawn_sampler(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        self.sample_once();
        let metrics = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
            // The first tick is immediate; the synchronous pass above
            // already covered it.
            tick.tick().await;
            loop {
                tick.tick().await;
                metrics.sample_once();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    const STATUS: &str = "Name:\thosting-api\nVmHWM:\t  20480 kB\nVmRSS:\t  18432 kB\n";
    const SMAPS: &str = "Rss:               18432 kB\n\
                         Pss:               12345 kB\n\
                         Private_Clean:      1024 kB\n\
                         Private_Dirty:      4096 kB\n";
    // The comm field deliberately contains spaces and parentheses.
    const STAT: &str = "4242 (hosting api (test)) S 0 0 0 0 0 0 321 0 7 0 11 13 0 0 0";
    const PSI_CPU: &str = "some avg10=1.25 avg60=0.50 avg300=0.10 total=1234\n";
    const PSI_MEMORY: &str = "some avg10=2.50 avg60=1.00 avg300=0.25 total=99\n\
                             full avg10=1.50 avg60=0.75 avg300=0.10 total=42\n";
    const PSI_IO: &str = "some avg10=3.75 avg60=2.00 avg300=0.50 total=77\n\
                         full avg10=3.25 avg60=1.50 avg300=0.25 total=33\n";
    const CPU_STAT: &str = "usage_usec 100\nuser_usec 50\nsystem_usec 50\n\
                            nr_periods 10\nnr_throttled 2\nthrottled_usec 500\n";

    fn full_sources() -> RuntimeSources<'static> {
        RuntimeSources {
            status: Some(STATUS),
            smaps_rollup: Some(SMAPS),
            stat: Some(STAT),
            psi_cpu: Some(PSI_CPU),
            psi_memory: Some(PSI_MEMORY),
            psi_io: Some(PSI_IO),
            cgroup_cpu_stat: Some(CPU_STAT),
        }
    }

    #[test]
    fn parse_reads_every_source() {
        let sample = RuntimeSample::parse(full_sources());
        assert_eq!(sample.rss_kb, Some(18432));
        assert_eq!(sample.pss_kb, Some(12345));
        assert_eq!(sample.uss_kb, Some(5120));
        assert_eq!(sample.minor_faults, Some(321));
        assert_eq!(sample.major_faults, Some(7));
        assert_eq!(sample.psi_cpu_some_avg10, Some(125));
        assert_eq!(sample.psi_memory_some_avg10, Some(250));
        assert_eq!(sample.psi_memory_full_avg10, Some(150));
        assert_eq!(sample.psi_io_some_avg10, Some(375));
        assert_eq!(sample.psi_io_full_avg10, Some(325));
        assert_eq!(sample.cgroup_cpu_periods, Some(10));
        assert_eq!(sample.cgroup_cpu_throttled, Some(2));
        assert_eq!(sample.cgroup_cpu_throttled_usec, Some(500));
    }

    #[test]
    fn absent_and_malformed_sources_stay_none() {
        let sample = RuntimeSample::parse(RuntimeSources {
            status: Some("not a status file"),
            stat: Some("garbage"),
            psi_memory: Some("some avg10=oops avg60=0 avg300=0 total=0\n"),
            ..RuntimeSources::default()
        });
        assert_eq!(sample, RuntimeSample::default());
        for (name, _, value) in sample.gauges() {
            assert!(
                value.is_none(),
                "{name} must not export from an absent source"
            );
        }
    }

    #[test]
    fn export_omits_absent_sources_and_registers_present_ones() {
        let registry = Arc::new(Registry::new());
        let metrics = RuntimeMetrics::new(Arc::clone(&registry));

        metrics.export(RuntimeSample::default());
        assert_eq!(registry.series_count(), 0);
        assert_eq!(registry.render(), "");

        metrics.export(RuntimeSample::parse(full_sources()));
        let body = registry.render();
        assert!(body.contains("hosting_process_rss_kb 18432"), "{body}");
        assert!(
            body.contains("hosting_process_page_faults_major 7"),
            "{body}"
        );
        assert!(
            body.contains("hosting_psi_cpu_some_avg10_percent 1.25"),
            "{body}"
        );
        assert!(
            body.contains("hosting_cgroup_cpu_throttled_usec 500"),
            "{body}"
        );

        // A second export reuses the handles: no duplicate-series error,
        // no new series.
        let count = registry.series_count();
        metrics.export(RuntimeSample::parse(full_sources()));
        assert_eq!(registry.series_count(), count);
    }
}
