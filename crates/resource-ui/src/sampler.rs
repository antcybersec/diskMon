use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use resource_core::{DiagnosticAlert, DiagnosticEngine, GroupingEngine, Pid, Pipeline, ResourceDelta, SystemSnapshot};
use resource_platform::{NativeCollector, SystemCollector};
use resource_store::Store;

pub use resource_core::pipeline::{HISTORY_CAPACITY, REFRESH_INTERVAL};
pub use resource_core::Rates;

/// How often to try again to open the recording when it couldn't be opened.
const RETRY_OPEN: Duration = Duration::from_secs(60);

/// Held while recording. Once the window is closed macOS would otherwise put diskMon in App
/// Nap and stretch its 2-second timer, leaving gaps in the recording. Idle sleep still
/// happens as usual.
#[cfg(target_os = "macos")]
struct NoAppNap(
    objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
);

#[cfg(target_os = "macos")]
impl NoAppNap {
    fn begin() -> Self {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
        let reason = NSString::from_str("Recording memory use");
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &reason,
        ))
    }
}

#[cfg(target_os = "macos")]
impl Drop for NoAppNap {
    fn drop(&mut self) {
        // SAFETY: the token is the one beginActivityWithOptions:reason: returned for it.
        unsafe { objc2_foundation::NSProcessInfo::processInfo().endActivity(&self.0) }
    }
}

/// What diskMon itself costs, measured the same way as every other process.
#[derive(Debug, Clone, Copy, Default)]
pub struct OwnUsage {
    /// Over the last refresh interval; 100% = one core.
    pub cpu_pct: f32,
    /// Since the sampler started.
    pub avg_cpu_pct: f32,
    pub footprint: u64,
    pub peak_footprint: u64,
}

/// Latest telemetry shared between the sampler thread and the UI.
#[derive(Default)]
pub struct Telemetry {
    pub snapshot: Option<SystemSnapshot>,
    pub alerts: Vec<DiagnosticAlert>,
    pub delta: Option<ResourceDelta>,
    pub updated_at: Option<Instant>,
    pub sample_time: Duration,
    pub error: Option<String>,
    /// A problem worth showing that doesn't stop sampling, e.g. an invalid groups.toml.
    pub notice: Option<String>,
    pub own: Option<OwnUsage>,
    pub rates: HashMap<Pid, Rates>,
    /// Workload id → rates summed over its member processes.
    pub workload_rates: HashMap<String, Rates>,
    /// Workload id → physical footprint per sample, oldest first.
    pub workload_series: HashMap<String, VecDeque<u64>>,
    /// Summed footprint of all workloads per sample, oldest first.
    pub total_series: VecDeque<u64>,
    /// Size of the history database; `None` when recording couldn't start.
    pub db_size: Option<u64>,
}

/// Spawns a background thread that samples the system and records each sample until the
/// app exits. While `paused` is set the view keeps its snapshot: sampling carries on only
/// to record, and stops if `recording_paused` is set too.
pub fn spawn(
    shared: Arc<Mutex<Telemetry>>,
    paused: Arc<AtomicBool>,
    recording_paused: Arc<AtomicBool>,
    repaint: impl Fn() + Send + 'static,
) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("failed to start sampler runtime");

        runtime.block_on(async move {
            let collector = NativeCollector::new();
            let own_pid = std::process::id();
            let (grouping, groups_notice) = GroupingEngine::load();
            // Database writes happen here, after each sample, never on the UI thread.
            // Retried every minute while it fails, e.g. while `resource-cli record` is recording.
            let open_store = || resource_store::default_path().and_then(|path| Store::open(&path));
            let (mut store, mut record_error) = match open_store() {
                Ok(store) => (Some(store), None),
                Err(e) => (None, Some(format!("Recording is off: {e}"))),
            };
            let mut opened_at = Instant::now();
            #[cfg(target_os = "macos")]
            let mut no_app_nap: Option<NoAppNap> = None;
            shared.lock().unwrap().notice = notice(&groups_notice, &record_error);
            // diskMon's own memory grows while its 5-minute history fills; don't flag itself.
            let mut pipeline = Pipeline::new(grouping, DiagnosticEngine::new().ignoring_pid(own_pid), HISTORY_CAPACITY);
            let mut own_tracker = OwnTracker::default();

            loop {
                if store.is_none() && opened_at.elapsed() >= RETRY_OPEN {
                    opened_at = Instant::now();
                    match open_store() {
                        Ok(opened) => (store, record_error) = (Some(opened), None),
                        Err(e) => record_error = Some(format!("Recording is off: {e}")),
                    }
                }
                let view_paused = paused.load(Ordering::Relaxed);
                let recording = store.is_some() && !recording_paused.load(Ordering::Relaxed);
                #[cfg(target_os = "macos")]
                if recording != no_app_nap.is_some() {
                    no_app_nap = recording.then(NoAppNap::begin);
                }
                if view_paused && !recording {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }

                let started = Instant::now();
                let result = async {
                    let system_metrics = collector.collect_system_metrics().await?;
                    let processes = collector.collect_processes().await?;
                    Ok::<_, resource_platform::TelemetryError>((system_metrics, processes))
                }
                .await;

                match result {
                    Ok((system_metrics, processes)) => {
                        let sample = pipeline.ingest(system_metrics, processes, started);
                        if let Some(store) = store.as_mut().filter(|_| recording) {
                            // A failed write is shown and sampling carries on.
                            record_error = store.record(&sample).err().map(|e| format!("Couldn't record history: {e}"));
                        }
                        // Measured after grouping, alerts and recording, so it counts all the work.
                        let sample_time = started.elapsed();
                        let own = own_tracker.update(&sample, own_pid, started);

                        // Read before taking the lock the window draws with.
                        let db_size = store.as_ref().and_then(|s| s.size_bytes().ok());

                        let mut t = shared.lock().unwrap();
                        t.notice = notice(&groups_notice, &record_error);
                        t.db_size = db_size;
                        // A paused view keeps showing the snapshot it froze on.
                        if !view_paused {
                            record_series(&mut t, &sample.snapshot);
                            t.alerts = sample.alerts;
                            t.delta = sample.delta;
                            t.snapshot = Some(sample.snapshot);
                            t.rates = sample.rates;
                            t.workload_rates = sample.workload_rates;
                            t.own = own;
                            t.updated_at = Some(Instant::now());
                            t.sample_time = sample_time;
                            t.error = None;
                        }
                    }
                    Err(e) => shared.lock().unwrap().error = Some(e.to_string()),
                }
                repaint();
                tokio::time::sleep(REFRESH_INTERVAL).await;
            }
        });
    });
}

/// The groups.toml problem and the recording problem, whichever there are.
fn notice(groups: &Option<String>, recording: &Option<String>) -> Option<String> {
    let parts: Vec<&str> = [groups, recording].into_iter().flatten().map(String::as_str).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Turns diskMon's own process counters into [`OwnUsage`].
#[derive(Default)]
struct OwnTracker {
    /// CPU time and when it was read, at the first sample.
    first: Option<(u64, Instant)>,
    peak_footprint: u64,
}

impl OwnTracker {
    fn update(&mut self, sample: &resource_core::Sample, own_pid: Pid, at: Instant) -> Option<OwnUsage> {
        let me = sample.snapshot.processes.get(&own_pid)?;
        let cpu_ns = me.metrics.user_time_ns + me.metrics.system_time_ns;
        let (first_ns, first_at) = *self.first.get_or_insert((cpu_ns, at));
        let elapsed = at.duration_since(first_at).as_secs_f64();
        let avg_cpu_pct = if elapsed > 0.0 {
            (cpu_ns.saturating_sub(first_ns) as f64 / 1e9 / elapsed * 100.0) as f32
        } else {
            0.0
        };
        self.peak_footprint = self.peak_footprint.max(me.metrics.phys_footprint);
        Some(OwnUsage {
            cpu_pct: sample.rates.get(&own_pid).map_or(0.0, |r| r.cpu_pct),
            avg_cpu_pct,
            footprint: me.metrics.phys_footprint,
            peak_footprint: self.peak_footprint,
        })
    }
}

fn record_series(t: &mut Telemetry, snapshot: &SystemSnapshot) {
    let push = |series: &mut VecDeque<u64>, value: u64| {
        if series.len() >= HISTORY_CAPACITY {
            series.pop_front();
        }
        series.push_back(value);
    };

    let total = snapshot.workloads.iter().map(|w| w.aggregated_metrics.phys_footprint).sum();
    push(&mut t.total_series, total);

    for w in &snapshot.workloads {
        push(t.workload_series.entry(w.id.clone()).or_default(), w.aggregated_metrics.phys_footprint);
    }
    // Forget workloads that have exited.
    t.workload_series.retain(|id, _| snapshot.workloads.iter().any(|w| &w.id == id));
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::NoAppNap;

    #[test]
    fn the_app_nap_activity_begins_and_ends() {
        let first = NoAppNap::begin();
        let second = NoAppNap::begin();
        drop(first);
        drop(second);
    }
}
