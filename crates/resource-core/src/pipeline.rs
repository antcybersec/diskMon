//! Turns what a collector read into what diskMon shows: per-process rates, workloads,
//! history and alerts. The desktop app and `resource-cli bench` both run this, so the
//! benchmark measures the same work the app does on every refresh.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use crate::diagnostics::{DiagnosticAlert, DiagnosticEngine};
use crate::grouping::GroupingEngine;
use crate::history::{HistoryStore, ResourceDelta};
use crate::model::{Pid, ProcessInfo, ProcessMetrics, ProcessSnapshot, SystemMetrics, SystemSnapshot};

/// How often the app takes a new snapshot.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Snapshots kept for growth detection and sparklines: 150 × 2 s = a 5-minute window.
pub const HISTORY_CAPACITY: usize = 150;

/// Per-process rates derived from the change between two samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rates {
    /// 100% = one CPU core fully busy.
    pub cpu_pct: f32,
    pub read_bps: f64,
    pub write_bps: f64,
}

/// Everything one refresh produces.
pub struct Sample {
    pub snapshot: SystemSnapshot,
    pub rates: HashMap<Pid, Rates>,
    /// Workload id → rates summed over its member processes.
    pub workload_rates: HashMap<String, Rates>,
    pub alerts: Vec<DiagnosticAlert>,
    pub delta: Option<ResourceDelta>,
}

pub struct Pipeline {
    grouping: GroupingEngine,
    diagnostics: DiagnosticEngine,
    history: HistoryStore,
    /// Counters from the previous sample, for CPU and disk rates.
    previous: Option<(Instant, HashMap<Pid, ProcessMetrics>)>,
}

impl Pipeline {
    pub fn new(grouping: GroupingEngine, diagnostics: DiagnosticEngine, history_capacity: usize) -> Self {
        Self { grouping, diagnostics, history: HistoryStore::new(history_capacity), previous: None }
    }

    pub fn history(&self) -> &HistoryStore {
        &self.history
    }

    /// Processes one collection taken at `sampled_at`.
    pub fn ingest(
        &mut self,
        system_metrics: SystemMetrics,
        mut processes: HashMap<Pid, ProcessSnapshot>,
        sampled_at: Instant,
    ) -> Sample {
        let rates = self
            .previous
            .as_ref()
            .map(|(at, prev)| compute_rates(prev, &processes, sampled_at.duration_since(*at)))
            .unwrap_or_default();
        for (pid, r) in &rates {
            if let Some(p) = processes.get_mut(pid) {
                p.metrics.cpu_usage_pct = r.cpu_pct;
            }
        }

        let workloads = self.grouping.classify(&processes);
        let workload_rates = workloads
            .iter()
            .map(|w| {
                let sum = w.member_pids.iter().filter_map(|p| rates.get(p)).fold(Rates::default(), |acc, r| Rates {
                    cpu_pct: acc.cpu_pct + r.cpu_pct,
                    read_bps: acc.read_bps + r.read_bps,
                    write_bps: acc.write_bps + r.write_bps,
                });
                (w.id.clone(), sum)
            })
            .collect();

        self.previous = Some((sampled_at, processes.iter().map(|(pid, p)| (*pid, p.metrics.clone())).collect()));
        let snapshot = SystemSnapshot { timestamp: SystemTime::now(), system_metrics, processes, workloads };
        self.history.push(for_history(&snapshot));

        Sample {
            alerts: self.diagnostics.analyze(&self.history),
            delta: self.history.calculate_delta(),
            snapshot,
            rates,
            workload_rates,
        }
    }
}

/// The copy kept in history. Paths, command lines and working folders are dropped: the
/// rules only need names and numbers, they would multiply memory use by the history
/// length, and command lines can hold secrets such as API keys.
fn for_history(snapshot: &SystemSnapshot) -> SystemSnapshot {
    let processes = snapshot
        .processes
        .iter()
        .map(|(pid, p)| {
            let info = ProcessInfo {
                pid: p.info.pid,
                ppid: p.info.ppid,
                name: p.info.name.clone(),
                executable_path: None,
                command_line: Vec::new(),
                working_directory: None,
                user_id: p.info.user_id,
                start_time: p.info.start_time,
            };
            (*pid, ProcessSnapshot { info, metrics: p.metrics.clone() })
        })
        .collect();
    SystemSnapshot {
        timestamp: snapshot.timestamp,
        system_metrics: snapshot.system_metrics.clone(),
        processes,
        workloads: snapshot.workloads.clone(),
    }
}

/// CPU % and disk throughput from cumulative counters, for processes seen in both samples.
pub fn compute_rates(
    prev: &HashMap<Pid, ProcessMetrics>,
    curr: &HashMap<Pid, ProcessSnapshot>,
    elapsed: Duration,
) -> HashMap<Pid, Rates> {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return HashMap::new();
    }
    curr.iter()
        .filter_map(|(pid, now)| {
            let (a, b) = (prev.get(pid)?, &now.metrics);
            let cpu_ns = (b.user_time_ns + b.system_time_ns).saturating_sub(a.user_time_ns + a.system_time_ns);
            Some((
                *pid,
                Rates {
                    cpu_pct: (cpu_ns as f64 / 1e9 / secs * 100.0) as f32,
                    read_bps: b.disk_read_bytes.saturating_sub(a.disk_read_bytes) as f64 / secs,
                    write_bps: b.disk_write_bytes.saturating_sub(a.disk_write_bytes) as f64 / secs,
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn process(pid: Pid, cpu_ns: u64) -> (Pid, ProcessSnapshot) {
        let info = ProcessInfo {
            pid,
            ppid: 1,
            name: "node".into(),
            executable_path: Some(PathBuf::from("/usr/local/bin/node")),
            command_line: vec!["node".into(), "server.js".into(), "--token=secret".into()],
            working_directory: Some(PathBuf::from("/work/shop")),
            user_id: 501,
            start_time: None,
        };
        let metrics = ProcessMetrics { phys_footprint: 100 * 1024 * 1024, user_time_ns: cpu_ns, ..Default::default() };
        (pid, ProcessSnapshot { info, metrics })
    }

    #[test]
    fn rates_come_from_the_previous_sample_and_history_drops_command_lines() {
        let mut pipeline = Pipeline::new(GroupingEngine::new(), DiagnosticEngine::new(), 10);
        let t0 = Instant::now();
        let first = pipeline.ingest(SystemMetrics::default(), HashMap::from([process(10, 0)]), t0);
        assert!(first.rates.is_empty(), "no rates without a previous sample");

        // Half a core busy over 2 s = 1e9 ns of CPU time.
        let second = pipeline.ingest(SystemMetrics::default(), HashMap::from([process(10, 1_000_000_000)]), t0 + Duration::from_secs(2));
        assert!((second.rates[&10].cpu_pct - 50.0).abs() < 0.01);
        assert_eq!(second.snapshot.processes[&10].metrics.cpu_usage_pct, second.rates[&10].cpu_pct);
        assert_eq!(second.snapshot.processes[&10].info.command_line.len(), 3, "the live snapshot keeps details");

        let kept = &pipeline.history().latest().unwrap().processes[&10].info;
        assert!(kept.command_line.is_empty() && kept.working_directory.is_none() && kept.executable_path.is_none());
        assert_eq!(pipeline.history().len(), 2);
    }
}
