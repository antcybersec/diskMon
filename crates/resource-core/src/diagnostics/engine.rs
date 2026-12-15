use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::history::HistoryStore;
use crate::model::{GroupCategory, Pid, SystemSnapshot, WorkloadGroup};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticAlert {
    pub severity: DiagnosticSeverity,
    pub title: String,
    pub explanation: String,
    pub target_workload_id: Option<String>,
    pub evidence: Vec<String>,
    /// One concrete thing the user can do about it.
    #[serde(default)]
    pub suggestion: Option<String>,
}

#[derive(Default)]
pub struct DiagnosticEngine {
    ignored_pid: Option<Pid>,
}

impl DiagnosticEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Leaves out the workload that contains `pid`. diskMon passes its own PID: its memory
    /// grows while its history fills, and it shouldn't name itself as a cause of pressure.
    pub fn ignoring_pid(mut self, pid: Pid) -> Self {
        self.ignored_pid = Some(pid);
        self
    }

    /// Run rule-based evaluation against the history, newest snapshot last.
    pub fn analyze(&self, history: &HistoryStore) -> Vec<DiagnosticAlert> {
        let mut alerts = Vec::new();
        let snapshots = since_last_gap(history);
        let Some(latest) = snapshots.last().copied() else {
            return alerts;
        };

        let ignored = self
            .ignored_pid
            .and_then(|pid| latest.workloads.iter().find(|w| w.member_pids.contains(&pid)))
            .map(|w| w.id.as_str());
        let workloads: Vec<&WorkloadGroup> =
            latest.workloads.iter().filter(|w| Some(w.id.as_str()) != ignored).collect();
        let series = footprint_series(&snapshots);
        let opened = Opened { history_start: snapshots[0].timestamp, now: latest.timestamp, series: &series };

        high_memory_share(latest, &workloads, &mut alerts);
        memory_changes(latest, &workloads, &settled_series(&snapshots, &workloads), &mut alerts);
        memory_pressure(latest, &workloads, &series, &mut alerts);
        let settled: Vec<&WorkloadGroup> = workloads.iter().copied().filter(|w| !opened.starting(w)).collect();
        sustained_cpu(&snapshots, &settled, &mut alerts);
        process_storm(&snapshots, &settled, &mut alerts);
        alerts
    }
}

/// A share of RAM at or above this raises a warning; [`CRITICAL_SHARE_PCT`] makes it critical.
const HIGH_SHARE_PCT: f64 = 25.0;
const CRITICAL_SHARE_PCT: f64 = 40.0;

/// How far back a spike is measured (90 samples at a 2 s refresh).
const SPIKE_WINDOW: Duration = Duration::from_secs(180);
/// A rise of at least this share of RAM within [`SPIKE_WINDOW`] is a spike…
const SPIKE_MIN_RISE_PCT: f64 = 10.0;
/// …and a critical one from this share up.
const SPIKE_CRITICAL_RISE_PCT: f64 = 20.0;

/// An app opened while diskMon was watching is left alone this long: loading isn't a
/// problem. Its growth and spikes count from then on, and its first processes aren't a storm.
const STARTUP_GRACE: Duration = Duration::from_secs(120);
/// Growth that isn't a steady climb must reach this much, and this share of RAM, to raise an
/// alert: opening a few tabs or a document easily adds a few hundred MB.
const GROWTH_MIN_BYTES: u64 = 500 * MB;
const GROWTH_MIN_RAM_PCT: f64 = 3.0;
/// A steady climb is reported from this much: the pattern is the warning sign.
const STEADY_MIN_BYTES: u64 = 100 * MB;
const GROWTH_MIN_SECS: f64 = 5.0;
/// Growth counts as steady when a straight line explains at least this much of it (R²)
/// over at least this long. A single jump never reaches 0.8: its best R² is 0.75.
const STEADY_MIN_R2: f64 = 0.8;
const STEADY_MIN_SECS: f64 = 60.0;
const STEADY_MIN_SAMPLES: usize = 10;
/// Still climbing: over this last stretch the pace must be at least
/// [`STILL_CLIMBING_SHARE`] of the overall pace, or the growth has levelled off.
const RECENT_WINDOW: Duration = Duration::from_secs(60);
const STILL_CLIMBING_SHARE: f64 = 0.25;

/// A pause between samples longer than this many typical intervals (and at least
/// [`MIN_GAP_SECS`]) means sampling stopped: the app was paused or the computer slept.
const GAP_FACTOR: f64 = 3.0;
const MIN_GAP_SECS: f64 = 10.0;

/// Memory pressure (macOS) or used share (Windows, Linux) that raises a critical alert.
const PRESSURE_PCT: f32 = 75.0;
/// Linux PSI: share of the last 10 s with a task stalled on memory.
const STALL_WARNING_PCT: f32 = 10.0;
const STALL_CRITICAL_PCT: f32 = 25.0;
/// Growth below this share of RAM (and at least [`CONTRIBUTOR_MIN_GROWTH`]) isn't worth
/// naming as a cause of pressure: the largest apps explain it better.
const CONTRIBUTOR_MIN_GROWTH_PCT: f64 = 2.0;
const CONTRIBUTOR_MIN_GROWTH: u64 = 50 * MB;
const CONTRIBUTORS_LISTED: usize = 3;

/// Consecutive samples a workload must stay above [`SUSTAINED_CPU_PCT`] (≈30 s at a 2 s refresh).
const CPU_WINDOW_SAMPLES: usize = 15;
/// 100% = one CPU core fully busy.
const SUSTAINED_CPU_PCT: f32 = 100.0;
/// How far back to look for newly started processes (≈20 s at a 2 s refresh).
const STORM_LOOKBACK_SAMPLES: usize = 10;
const STORM_MIN_PROCESSES: usize = 30;

const MB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct Point {
    at: SystemTime,
    bytes: u64,
}

/// Snapshots since the last gap in sampling, oldest first. Across a gap (a pause, or the
/// computer sleeping) two flat stretches would look like one steady climb.
fn since_last_gap(history: &HistoryStore) -> Vec<&SystemSnapshot> {
    let all: Vec<&SystemSnapshot> = history.snapshots().collect();
    let spacing = |pair: &[&SystemSnapshot]| secs_between(pair[0].timestamp, pair[1].timestamp);
    let mut spacings: Vec<f64> = all.windows(2).map(spacing).collect();
    if spacings.is_empty() {
        return all;
    }
    spacings.sort_by(f64::total_cmp);
    let max_gap = (spacings[spacings.len() / 2] * GAP_FACTOR).max(MIN_GAP_SECS);
    let start = all.windows(2).rposition(|pair| spacing(pair) > max_gap).map_or(0, |i| i + 1);
    all[start..].to_vec()
}

/// Workload id → its footprint in every snapshot it appears in, oldest first.
fn footprint_series<'a>(snapshots: &[&'a SystemSnapshot]) -> HashMap<&'a str, Vec<Point>> {
    let mut series: HashMap<&str, Vec<Point>> = HashMap::new();
    for snapshot in snapshots {
        for w in &snapshot.workloads {
            series.entry(w.id.as_str()).or_default().push(Point {
                at: snapshot.timestamp,
                bytes: w.aggregated_metrics.phys_footprint,
            });
        }
    }
    series
}

/// Each app's memory for the spike and growth rules, counting only processes that have
/// finished starting. A process that started less than [`STARTUP_GRACE`] before the history
/// began, or during it, is given that long to load: it's left out until then, and
/// afterwards its earlier points take the size it settled at, so loading never looks like
/// growth. This covers an app being opened as well as new processes joining a running app.
fn settled_series<'a>(snapshots: &[&SystemSnapshot], workloads: &[&'a WorkloadGroup]) -> HashMap<&'a str, Vec<Point>> {
    let (Some(first), Some(latest)) = (snapshots.first(), snapshots.last()) else {
        return HashMap::new();
    };
    let footprint = |s: &SystemSnapshot, pid: &Pid| s.processes.get(pid).map_or(0, |p| p.metrics.phys_footprint);
    let mut series = HashMap::new();
    for w in workloads {
        // (pid, when it finished starting, its footprint then)
        let mut members: Vec<(Pid, SystemTime, u64)> = Vec::new();
        for pid in &w.member_pids {
            let Some(process) = latest.processes.get(pid) else { continue };
            // Without a start time, a process first seen after the history began started then.
            let started = process.info.start_time.unwrap_or_else(|| {
                snapshots
                    .iter()
                    .find(|s| s.processes.contains_key(pid))
                    .map(|s| s.timestamp)
                    .filter(|&seen| seen > first.timestamp)
                    .unwrap_or(SystemTime::UNIX_EPOCH)
            });
            let ready = (started + STARTUP_GRACE).max(first.timestamp);
            let Some(settled) = snapshots.iter().find(|s| s.timestamp >= ready) else {
                continue; // Still starting.
            };
            members.push((*pid, ready, footprint(settled, pid)));
        }
        let Some(from) = members.iter().map(|&(_, ready, _)| ready).min() else { continue };
        let points = snapshots
            .iter()
            .filter(|s| s.timestamp >= from)
            .map(|s| Point {
                at: s.timestamp,
                bytes: members
                    .iter()
                    .map(|&(pid, ready, settled)| if s.timestamp < ready { settled } else { footprint(s, &pid) })
                    .sum(),
            })
            .collect();
        series.insert(w.id.as_str(), points);
    }
    series
}

/// Rule 1: one workload holds a large share of the machine's RAM.
fn high_memory_share(latest: &SystemSnapshot, workloads: &[&WorkloadGroup], alerts: &mut Vec<DiagnosticAlert>) {
    let total_ram = latest.system_metrics.total_memory;
    if total_ram == 0 {
        return;
    }
    for w in workloads {
        let footprint = w.aggregated_metrics.phys_footprint;
        let pct = share_pct(footprint, total_ram);
        if pct < HIGH_SHARE_PCT {
            continue;
        }
        alerts.push(DiagnosticAlert {
            severity: if pct >= CRITICAL_SHARE_PCT { DiagnosticSeverity::Critical } else { DiagnosticSeverity::Warning },
            title: format!("High Memory Share: {}", w.name),
            explanation: format!(
                "'{}' is using {:.1}% of total RAM ({} across {} processes).",
                w.name,
                pct,
                fmt_bytes(footprint),
                w.member_pids.len()
            ),
            target_workload_id: Some(w.id.clone()),
            evidence: vec![
                format!("Physical Footprint: {}", fmt_bytes(footprint)),
                format!("Member Processes: {}", w.member_pids.len()),
                format!("Share of Machine RAM: {:.1}%", pct),
            ],
            suggestion: Some(memory_hint(w)),
        });
    }
}

/// Which apps were opened while diskMon was watching, and when.
struct Opened<'a> {
    history_start: SystemTime,
    now: SystemTime,
    series: &'a HashMap<&'a str, Vec<Point>>,
}

impl Opened<'_> {
    /// When the app first appeared, if that was after the history began; apps already
    /// running when diskMon started (or woke) have no opening to wait out.
    fn opened_at(&self, w: &WorkloadGroup) -> Option<SystemTime> {
        let first = self.series.get(w.id.as_str())?.first()?.at;
        (first > self.history_start).then_some(first)
    }

    /// Opened less than [`STARTUP_GRACE`] ago: still loading.
    fn starting(&self, w: &WorkloadGroup) -> bool {
        self.opened_at(w).is_some_and(|at| self.now < at + STARTUP_GRACE)
    }
}

/// Rule 2: memory that jumped in the last few minutes (spike), climbed at a steady pace
/// (possible leak), or otherwise grew by at least [`GROWTH_MIN_BYTES`] and
/// [`GROWTH_MIN_RAM_PCT`] of RAM. Measured on [`settled_series`], so loading doesn't count.
fn memory_changes(
    latest: &SystemSnapshot,
    workloads: &[&WorkloadGroup],
    series: &HashMap<&str, Vec<Point>>,
    alerts: &mut Vec<DiagnosticAlert>,
) {
    let total_ram = latest.system_metrics.total_memory;
    for w in workloads {
        let Some(points) = series.get(w.id.as_str()).filter(|p| p.len() >= 2) else {
            continue;
        };
        if let Some(alert) = spike(w, points, total_ram) {
            alerts.push(alert);
            continue; // The spike already explains any growth.
        }
        if let Some(alert) = growth(w, points, &latest.system_metrics) {
            alerts.push(alert);
        }
    }
}

fn spike(w: &WorkloadGroup, points: &[Point], total_ram: u64) -> Option<DiagnosticAlert> {
    if total_ram == 0 {
        return None;
    }
    let last = *points.last()?;
    let since = last.at.checked_sub(SPIKE_WINDOW).unwrap_or(SystemTime::UNIX_EPOCH);
    // The latest low point: the jump is timed from where the climb started.
    let low = lowest(points.iter().filter(|p| p.at >= since))?;
    let rise = last.bytes.saturating_sub(low.bytes);
    let rise_pct = share_pct(rise, total_ram);
    if rise_pct < SPIKE_MIN_RISE_PCT {
        return None;
    }
    let secs = secs_between(low.at, last.at);
    Some(DiagnosticAlert {
        severity: if rise_pct >= SPIKE_CRITICAL_RISE_PCT { DiagnosticSeverity::Critical } else { DiagnosticSeverity::Warning },
        title: format!("Memory Spike: {}", w.name),
        explanation: format!(
            "'{}' jumped from {} ({:.0}% of RAM) to {} ({:.0}%) in {}.",
            w.name,
            fmt_bytes(low.bytes),
            share_pct(low.bytes, total_ram),
            fmt_bytes(last.bytes),
            share_pct(last.bytes, total_ram),
            fmt_duration(secs)
        ),
        target_workload_id: Some(w.id.clone()),
        evidence: vec![
            format!("Rise: +{} ({:.0}% of RAM)", fmt_bytes(rise), rise_pct),
            format!("Started rising: {}", clock(low.at)),
            format!("Time Window: {}", fmt_duration(secs)),
            format!("Now: {}", fmt_bytes(last.bytes)),
        ],
        suggestion: Some(format!(
            "Check what '{}' just started doing: a new tab, file, model or build. Restart it if it keeps climbing.",
            w.name
        )),
    })
}

fn growth(w: &WorkloadGroup, points: &[Point], system: &crate::model::SystemMetrics) -> Option<DiagnosticAlert> {
    let (first, last) = (*points.first()?, *points.last()?);
    let secs = secs_between(first.at, last.at);
    let grew = last.bytes.saturating_sub(first.bytes);
    if secs < GROWTH_MIN_SECS || grew <= STEADY_MIN_BYTES {
        return None;
    }

    let trend = linear_trend(points).filter(|t| t.slope_bps > 0.0 && t.r2 >= STEADY_MIN_R2);
    let steady = trend.filter(|t| {
        secs >= STEADY_MIN_SECS && points.len() >= STEADY_MIN_SAMPLES && still_climbing(points, t.slope_bps)
    });
    let mut evidence = vec![
        format!("Growth Delta: +{}", fmt_bytes(grew)),
        format!("Time Window: {}", fmt_duration(secs)),
        format!("Initial Footprint: {}", fmt_bytes(first.bytes)),
        format!("Final Footprint: {}", fmt_bytes(last.bytes)),
    ];

    if let Some(t) = steady {
        let per_min = t.slope_bps * 60.0;
        evidence.insert(0, format!("Growth Rate: +{}/min", fmt_bytes(per_min as u64)));
        evidence.push(format!("Fit to a steady climb (R²): {:.2}", t.r2));
        // Memory the OS can still hand out: free pages plus reclaimable cache.
        let available = system.free_memory + system.inactive_memory;
        let projection = (available > 0)
            .then(|| available as f64 / t.slope_bps)
            .map(|secs_left| {
                format!(
                    " At this pace it would use up the {} still available in about {}.",
                    fmt_bytes(available),
                    fmt_duration(secs_left)
                )
            })
            .unwrap_or_default();
        return Some(DiagnosticAlert {
            severity: DiagnosticSeverity::Warning,
            title: format!("Steady Memory Growth: {}", w.name),
            explanation: format!(
                "'{}' has climbed steadily for {}: +{} at about {}/min, without levelling off.",
                w.name,
                fmt_duration(secs),
                fmt_bytes(grew),
                fmt_bytes(per_min as u64)
            ),
            target_workload_id: Some(w.id.clone()),
            evidence,
            suggestion: Some(format!(
                "Restart '{}' if it doesn't level off: memory that climbs without stopping is often a leak.{}",
                w.name, projection
            )),
        });
    }

    // Not a steady climb: only worth an alert when it's a lot.
    let ram_share = (system.total_memory as f64 * GROWTH_MIN_RAM_PCT / 100.0) as u64;
    if grew < GROWTH_MIN_BYTES.max(ram_share) {
        return None;
    }
    // Point at the biggest single jump so the user knows when it happened.
    let jump = points
        .windows(2)
        .map(|pair| (pair[1].bytes.saturating_sub(pair[0].bytes), pair[1].at))
        .max_by_key(|(bytes, _)| *bytes)
        .filter(|(bytes, _)| *bytes > 0);
    if let Some((bytes, at)) = jump {
        evidence.push(format!("Biggest Jump: +{} at {}", fmt_bytes(bytes), clock(at)));
    }
    let when = jump.map(|(_, at)| format!(" around {}", clock(at))).unwrap_or_default();
    Some(DiagnosticAlert {
        severity: DiagnosticSeverity::Warning,
        title: format!("Memory Growth: {}", w.name),
        explanation: format!("'{}' grew by +{} over the last {}.", w.name, fmt_bytes(grew), fmt_duration(secs)),
        target_workload_id: Some(w.id.clone()),
        evidence,
        suggestion: Some(format!("Check what you opened or started in '{}'{}.", w.name, when)),
    })
}

/// Rule 3: the whole system is short of memory. Names the apps that grew the most, by how
/// much and since when, and the largest apps, so the alert says who caused it.
fn memory_pressure(
    latest: &SystemSnapshot,
    workloads: &[&WorkloadGroup],
    series: &HashMap<&str, Vec<Point>>,
    alerts: &mut Vec<DiagnosticAlert>,
) {
    let m = &latest.system_metrics;
    let high_pressure = m.memory_pressure_pct >= PRESSURE_PCT;
    let stall = m.memory_stall_pct.unwrap_or(0.0);
    if !high_pressure && stall < STALL_WARNING_PCT {
        return;
    }
    let severity = if high_pressure || stall >= STALL_CRITICAL_PCT {
        DiagnosticSeverity::Critical
    } else {
        DiagnosticSeverity::Warning
    };

    // Growth from each app's latest low point in the window up to now.
    let min_growth = CONTRIBUTOR_MIN_GROWTH.max((m.total_memory as f64 * CONTRIBUTOR_MIN_GROWTH_PCT / 100.0) as u64);
    let mut growers: Vec<(&WorkloadGroup, u64, SystemTime)> = workloads
        .iter()
        .filter_map(|w| {
            let points = series.get(w.id.as_str())?;
            let low = lowest(points.iter())?;
            let grew = points.last()?.bytes.saturating_sub(low.bytes);
            (grew >= min_growth).then_some((*w, grew, low.at))
        })
        .collect();
    growers.sort_by_key(|(_, grew, _)| std::cmp::Reverse(*grew));
    growers.truncate(CONTRIBUTORS_LISTED);
    let mut largest: Vec<&WorkloadGroup> = workloads.to_vec();
    largest.sort_by_key(|w| std::cmp::Reverse(w.aggregated_metrics.phys_footprint));
    largest.truncate(CONTRIBUTORS_LISTED);

    let mut explanation = Vec::new();
    if high_pressure {
        explanation.push(format!(
            "Memory pressure is at {:.0}%: the system is short of free memory and may start swapping to disk.",
            m.memory_pressure_pct
        ));
    }
    if stall >= STALL_WARNING_PCT {
        explanation.push(format!("Processes spent {stall:.0}% of the last 10 seconds waiting for memory."));
    }
    let (target, suggestion) = if let Some((w, grew, since)) = growers.first() {
        explanation.push(format!(
            "'{}' grew the most: +{} since {} (now {}).",
            w.name,
            fmt_bytes(*grew),
            clock(*since),
            fmt_bytes(w.aggregated_metrics.phys_footprint)
        ));
        let suggestion = format!(
            "Restart '{}' to undo its recent +{}, or quit it to free about {}.",
            w.name,
            fmt_bytes(*grew),
            fmt_bytes(w.aggregated_metrics.phys_footprint)
        );
        (Some(w.id.clone()), suggestion)
    } else if let Some(w) = largest.first() {
        let names: Vec<String> = largest
            .iter()
            .map(|w| format!("'{}' ({})", w.name, fmt_bytes(w.aggregated_metrics.phys_footprint)))
            .collect();
        explanation.push(format!("No app grew much recently; the largest are {}.", names.join(", ")));
        let suggestion = format!(
            "Quit an app you aren't using. '{}' alone holds {}.",
            w.name,
            fmt_bytes(w.aggregated_metrics.phys_footprint)
        );
        (Some(w.id.clone()), suggestion)
    } else {
        (None, "Quit apps you aren't using.".to_string())
    };

    let mut evidence = vec![format!("Memory Pressure: {:.1}%", m.memory_pressure_pct)];
    if let Some(stall) = m.memory_stall_pct {
        evidence.push(format!("Stalled on Memory (last 10 s): {stall:.1}%"));
    }
    if m.swap_total > 0 || m.swap_used > 0 {
        evidence.push(format!("Swap Used: {}", fmt_bytes(m.swap_used)));
    }
    for (w, grew, since) in &growers {
        evidence.push(format!(
            "Grew: {} +{} since {} (now {})",
            w.name,
            fmt_bytes(*grew),
            clock(*since),
            fmt_bytes(w.aggregated_metrics.phys_footprint)
        ));
    }
    for w in &largest {
        let footprint = w.aggregated_metrics.phys_footprint;
        evidence.push(format!(
            "Largest: {} {} ({:.0}% of RAM)",
            w.name,
            fmt_bytes(footprint),
            share_pct(footprint, m.total_memory)
        ));
    }

    alerts.push(DiagnosticAlert {
        severity,
        title: "High Memory Pressure".to_string(),
        explanation: explanation.join(" "),
        target_workload_id: target,
        evidence,
        suggestion: Some(suggestion),
    });
}

/// Rule 4: every recent sample at or above one full core's worth of CPU.
fn sustained_cpu(snapshots: &[&SystemSnapshot], workloads: &[&WorkloadGroup], alerts: &mut Vec<DiagnosticAlert>) {
    let recent: Vec<&SystemSnapshot> = snapshots.iter().rev().take(CPU_WINDOW_SAMPLES).copied().collect();
    if recent.len() < CPU_WINDOW_SAMPLES {
        return;
    }
    let window_secs = secs_between(recent[recent.len() - 1].timestamp, recent[0].timestamp);
    for w in workloads {
        let samples: Vec<f32> = recent
            .iter()
            .filter_map(|s| s.workloads.iter().find(|sw| sw.id == w.id))
            .map(|sw| sw.aggregated_metrics.cpu_usage_pct)
            .collect();
        if samples.len() < CPU_WINDOW_SAMPLES || samples.iter().any(|&c| c < SUSTAINED_CPU_PCT) {
            continue;
        }
        let avg = samples.iter().sum::<f32>() / samples.len() as f32;
        alerts.push(DiagnosticAlert {
            severity: DiagnosticSeverity::Warning,
            title: format!("Sustained High CPU: {}", w.name),
            explanation: format!(
                "'{}' has used at least {:.0}% CPU for the last {:.0} seconds (average {:.0}%).",
                w.name, SUSTAINED_CPU_PCT, window_secs, avg
            ),
            target_workload_id: Some(w.id.clone()),
            evidence: vec![
                format!("Average CPU: {:.0}%", avg),
                format!("Time Window: {:.0} seconds", window_secs),
                format!("Member Processes: {}", w.member_pids.len()),
            ],
            suggestion: Some(cpu_hint(w)),
        });
    }
}

/// Rule 5: many new processes in a short window.
fn process_storm(snapshots: &[&SystemSnapshot], workloads: &[&WorkloadGroup], alerts: &mut Vec<DiagnosticAlert>) {
    let (Some(latest), Some(earlier)) = (snapshots.last(), snapshots.iter().rev().nth(STORM_LOOKBACK_SAMPLES)) else {
        return;
    };
    let mut spawned: Vec<(&WorkloadGroup, usize)> = workloads
        .iter()
        .map(|w| (*w, w.member_pids.iter().filter(|pid| !earlier.processes.contains_key(pid)).count()))
        .filter(|(_, fresh)| *fresh > 0)
        .collect();
    let total: usize = spawned.iter().map(|(_, n)| n).sum();
    if total < STORM_MIN_PROCESSES {
        return;
    }
    spawned.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let window_secs = secs_between(earlier.timestamp, latest.timestamp);
    let (top, top_count) = spawned[0];
    let suggestion = if top.category == GroupCategory::BuildSystem {
        "A build is starting compilers; this is normal while it runs.".to_string()
    } else {
        format!(
            "Something in '{}' keeps starting processes. Look for a crash-and-restart loop or a runaway script.",
            top.name
        )
    };
    alerts.push(DiagnosticAlert {
        severity: DiagnosticSeverity::Warning,
        // No count in the title: it stays the same while one storm lasts, so the recording
        // stores the storm once rather than once per sample.
        title: format!("Process Storm: {}", top.name),
        explanation: format!(
            "{} processes started in the last {:.0} seconds; the most came from '{}' ({}).",
            total, window_secs, top.name, top_count
        ),
        target_workload_id: Some(top.id.clone()),
        evidence: spawned.iter().take(3).map(|(w, n)| format!("{}: +{} processes", w.name, n)).collect(),
        suggestion: Some(suggestion),
    });
}

fn memory_hint(w: &WorkloadGroup) -> String {
    let n = &w.name;
    match w.category {
        GroupCategory::Browser => format!("Close tabs or windows you don't need in '{n}'; a few heavy tabs usually hold most of it."),
        GroupCategory::Ide => format!("Close projects or windows you aren't using in '{n}', or restart it."),
        GroupCategory::LanguageServer => format!("Restart '{n}' from your editor; language servers often keep memory after indexing."),
        GroupCategory::ContainerRuntime => format!("Stop containers you don't need, or lower the memory limit in '{n}'."),
        GroupCategory::LocalLlm => format!("Unload models you aren't using in '{n}', or switch to a smaller one."),
        GroupCategory::Database => format!("Look for large queries or caches in '{n}', or lower its cache size."),
        GroupCategory::AiTool => format!("Close '{n}' sessions you aren't using; each keeps its own context and tools running."),
        GroupCategory::DevServer => format!("Stop '{n}' if you aren't working on it, and restart it if it keeps growing."),
        GroupCategory::BuildSystem => {
            "A build is running and frees this when it finishes. Use fewer parallel jobs if your machine slows down.".to_string()
        }
        GroupCategory::SystemDaemon => {
            "This is part of the operating system. If it stays this high, restarting the computer usually clears it.".to_string()
        }
        GroupCategory::UserApplication | GroupCategory::Unclassified => format!("Quit '{n}' if you don't need it right now."),
    }
}

fn cpu_hint(w: &WorkloadGroup) -> String {
    let n = &w.name;
    match w.category {
        GroupCategory::BuildSystem => "A build is running; it will finish on its own. Use fewer parallel jobs if your machine slows down.".to_string(),
        GroupCategory::LanguageServer => format!("'{n}' may be stuck indexing; restart it from your editor."),
        GroupCategory::Browser => format!("Look for a busy tab or extension in '{n}' (its task manager shows which)."),
        _ => format!("If you didn't start heavy work in '{n}', look for a stuck task, tab or extension, or restart it."),
    }
}

/// Whether the last [`RECENT_WINDOW`] keeps up a fair share of the overall pace.
fn still_climbing(points: &[Point], overall_bps: f64) -> bool {
    let Some(last) = points.last() else {
        return false;
    };
    let since = last.at.checked_sub(RECENT_WINDOW).unwrap_or(SystemTime::UNIX_EPOCH);
    let start = points.iter().position(|p| p.at >= since).unwrap_or(0);
    linear_trend(&points[start..]).is_some_and(|recent| recent.slope_bps >= overall_bps * STILL_CLIMBING_SHARE)
}

struct Trend {
    /// Bytes per second.
    slope_bps: f64,
    /// Share of the variation a straight line explains (0 to 1).
    r2: f64,
}

/// Least-squares line through the footprint over time.
fn linear_trend(points: &[Point]) -> Option<Trend> {
    let t0 = points.first()?.at;
    let xs: Vec<f64> = points.iter().map(|p| secs_between(t0, p.at)).collect();
    let ys: Vec<f64> = points.iter().map(|p| p.bytes as f64).collect();
    let n = xs.len() as f64;
    let (mean_x, mean_y) = (xs.iter().sum::<f64>() / n, ys.iter().sum::<f64>() / n);
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for (x, y) in xs.iter().zip(&ys) {
        let (dx, dy) = (x - mean_x, y - mean_y);
        sxx += dx * dx;
        syy += dy * dy;
        sxy += dx * dy;
    }
    if sxx <= 0.0 || syy <= 0.0 {
        return None;
    }
    Some(Trend { slope_bps: sxy / sxx, r2: sxy * sxy / (sxx * syy) })
}

/// The most recent point holding the minimum footprint.
fn lowest<'a>(points: impl Iterator<Item = &'a Point>) -> Option<Point> {
    points.fold(None, |low: Option<Point>, p| match low {
        Some(l) if l.bytes < p.bytes => Some(l),
        _ => Some(*p),
    })
}

fn share_pct(bytes: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { bytes as f64 / total as f64 * 100.0 }
}

fn secs_between(earlier: SystemTime, later: SystemTime) -> f64 {
    later.duration_since(earlier).unwrap_or_default().as_secs_f64()
}

fn fmt_bytes(b: u64) -> String {
    let gb = b as f64 / (1024.0 * MB as f64);
    if gb >= 1.0 { format!("{gb:.2} GB") } else { format!("{:.0} MB", b as f64 / MB as f64) }
}

fn fmt_duration(secs: f64) -> String {
    let secs = secs.max(0.0).round() as u64;
    match secs {
        0..=89 => format!("{secs} s"),
        90..=5399 => format!("{} min", (secs + 30) / 60),
        _ => format!("{:.1} h", secs as f64 / 3600.0),
    }
}

/// Local wall-clock time, e.g. `14:02:10`.
fn clock(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(at).format("%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProcessInfo, ProcessMetrics, ProcessSnapshot, SystemMetrics};

    const GB: u64 = 1024 * MB;
    const RAM: u64 = 16 * GB;

    fn workload(id: &str, category: GroupCategory, pids: &[Pid], footprint: u64) -> WorkloadGroup {
        WorkloadGroup {
            id: id.to_string(),
            name: id.to_string(),
            category,
            root_pid: pids[0],
            member_pids: pids.to_vec(),
            aggregated_metrics: ProcessMetrics { phys_footprint: footprint, ..Default::default() },
        }
    }

    /// One snapshot every 2 s; `frame(i)` gives the workloads and memory pressure of sample `i`.
    fn history(samples: usize, frame: impl Fn(usize) -> (Vec<WorkloadGroup>, f32)) -> HistoryStore {
        history_at(samples, |i| 2 * i as u64, frame)
    }

    /// Like [`history`], with sample `i` taken `secs(i)` seconds after the first.
    fn history_at(samples: usize, secs: impl Fn(usize) -> u64, frame: impl Fn(usize) -> (Vec<WorkloadGroup>, f32)) -> HistoryStore {
        history_full(samples, secs, |_| None, frame)
    }

    /// The first sample's time.
    const T0: u64 = 1_700_000_000;

    /// Like [`history_at`], with each process's start time as the system reports it.
    fn history_full(
        samples: usize,
        secs: impl Fn(usize) -> u64,
        started: impl Fn(Pid) -> Option<SystemTime>,
        frame: impl Fn(usize) -> (Vec<WorkloadGroup>, f32),
    ) -> HistoryStore {
        let mut store = HistoryStore::new(150);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(T0);
        for i in 0..samples {
            let (workloads, pressure) = frame(i);
            // Every member process is listed, as the collector would.
            // Each workload's memory is held by its first member.
            let processes = workloads
                .iter()
                .flat_map(|w| {
                    let held = w.aggregated_metrics.phys_footprint;
                    w.member_pids.iter().enumerate().map(move |(i, &pid)| (pid, if i == 0 { held } else { 0 }))
                })
                .map(|(pid, footprint)| {
                    let info = ProcessInfo {
                        pid,
                        ppid: 1,
                        name: String::new(),
                        executable_path: None,
                        command_line: Vec::new(),
                        working_directory: None,
                        user_id: 501,
                        start_time: started(pid),
                    };
                    (pid, ProcessSnapshot { info, metrics: ProcessMetrics { phys_footprint: footprint, ..Default::default() } })
                })
                .collect();
            store.push(SystemSnapshot {
                timestamp: t0 + Duration::from_secs(secs(i)),
                system_metrics: SystemMetrics {
                    total_memory: RAM,
                    free_memory: 2 * GB,
                    memory_pressure_pct: pressure,
                    ..Default::default()
                },
                processes,
                workloads,
            });
        }
        store
    }

    fn titles(alerts: &[DiagnosticAlert]) -> Vec<&str> {
        alerts.iter().map(|a| a.title.as_str()).collect()
    }

    #[test]
    fn sudden_jump_is_a_spike_not_growth() {
        // 15% of RAM for a minute, then 40% within the last 3 minutes.
        let store = history(60, |i| {
            let share = if i < 30 { 0.15 } else { 0.40 };
            (vec![workload("chrome", GroupCategory::Browser, &[1], (RAM as f64 * share) as u64)], 10.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        let spike = alerts.iter().find(|a| a.title == "Memory Spike: chrome").expect("spike alert");
        assert_eq!(spike.severity, DiagnosticSeverity::Critical, "a 25-point rise is critical");
        assert!(spike.explanation.contains("(15% of RAM)") && spike.explanation.contains("(40%)"), "{}", spike.explanation);
        assert!(!titles(&alerts).iter().any(|t| t.contains("Growth")), "{:?}", titles(&alerts));
        assert!(spike.suggestion.is_some());
    }

    #[test]
    fn a_process_storm_keeps_its_title_as_the_count_changes() {
        // cargo runs with one process, then starts `new` more in the last sample.
        let storm = |new: Pid| {
            let store = history(12, |i| {
                let pids: Vec<Pid> = if i < 11 { vec![1] } else { (1..=new + 1).collect() };
                (vec![workload("cargo", GroupCategory::BuildSystem, &pids, 100 * MB)], 10.0)
            });
            let alerts = DiagnosticEngine::new().analyze(&store);
            alerts.into_iter().find(|a| a.title.starts_with("Process Storm")).expect("storm alert")
        };
        let (first, later) = (storm(40), storm(55));
        assert_eq!(first.title, "Process Storm: cargo");
        assert_eq!(first.title, later.title);
        assert!(first.explanation.starts_with("40 processes") && later.explanation.starts_with("55 processes"));
    }

    #[test]
    fn rise_older_than_the_spike_window_is_not_a_spike() {
        // The jump happens at sample 10 (≈4.7 min before the end), then stays flat.
        let store = history(150, |i| {
            let share = if i < 10 { 0.10 } else { 0.30 };
            (vec![workload("app", GroupCategory::UserApplication, &[1], (RAM as f64 * share) as u64)], 10.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        assert!(!titles(&alerts).iter().any(|t| t.starts_with("Memory Spike")), "{:?}", titles(&alerts));
        assert!(titles(&alerts).contains(&"Memory Growth: app"), "{:?}", titles(&alerts));
    }

    #[test]
    fn steady_climb_is_flagged_with_a_rate_and_projection() {
        // +10 MB every 2 s for 2 minutes: 300 MB/min, too slow to be a spike.
        let store = history(60, |i| {
            (vec![workload("leaky", GroupCategory::DevServer, &[1], GB + 10 * MB * i as u64)], 10.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        let alert = alerts.iter().find(|a| a.title == "Steady Memory Growth: leaky").expect("steady growth alert");
        assert!(alert.explanation.contains("300 MB/min"), "{}", alert.explanation);
        let suggestion = alert.suggestion.as_deref().unwrap();
        assert!(suggestion.contains("still available"), "{suggestion}");
    }

    /// "slack" opens at sample `opens` with 40 processes, loads from 50 MB by `step` a sample
    /// for 20 s and then stays there, plus `later` bytes from sample `later_from` on. "chrome"
    /// runs throughout at 1 GB.
    fn opening_by(samples: usize, opens: usize, step: u64, later_from: usize, later: u64) -> Vec<DiagnosticAlert> {
        let pids: Vec<Pid> = (100..140).collect();
        let store = history(samples, |i| {
            let mut workloads = vec![workload("chrome", GroupCategory::Browser, &[1], GB)];
            if i >= opens {
                let loaded = (i - opens).min(10) as u64;
                let extra = if i >= later_from { later } else { 0 };
                workloads.push(workload("slack", GroupCategory::UserApplication, &pids, 50 * MB + step * loaded + extra));
            }
            (workloads, 30.0)
        });
        DiagnosticEngine::new().analyze(&store)
    }

    /// An app that loads 400 MB.
    fn opening(samples: usize, opens: usize, later_from: usize, later: u64) -> Vec<DiagnosticAlert> {
        opening_by(samples, opens, 40 * MB, later_from, later)
    }

    #[test]
    fn opening_a_big_app_is_not_a_spike_or_growth() {
        // Loads 2 GB in 20 s: 12% of RAM, enough for a spike or growth if it had been running.
        for samples in [130, 190] {
            let alerts = opening_by(samples, 100, 200 * MB, usize::MAX, 0);
            assert!(alerts.is_empty(), "{:?}", titles(&alerts));
        }
    }

    /// "xcode" runs a 30 MB helper (pid 1) throughout; at sample 100 its main process (pid 2)
    /// starts and loads 600 MB over 20 s, plus `later` from sample `later_from` on.
    fn joining(samples: usize, later_from: usize, later: u64) -> Vec<DiagnosticAlert> {
        let store = history(samples, |i| {
            let w = if i < 100 {
                workload("xcode", GroupCategory::Ide, &[1], 30 * MB)
            } else {
                let loaded = (i - 100).min(10) as u64;
                let extra = if i >= later_from { later } else { 0 };
                // The first member holds the memory: the new main process.
                workload("xcode", GroupCategory::Ide, &[2, 1], 30 * MB + 60 * MB * loaded + extra)
            };
            (vec![w], 30.0)
        });
        DiagnosticEngine::new().analyze(&store)
    }

    #[test]
    fn opening_an_app_whose_helper_was_running_is_not_an_alert() {
        for samples in [110, 130, 190] {
            let alerts = joining(samples, usize::MAX, 0);
            assert!(alerts.is_empty(), "{samples}: {:?}", titles(&alerts));
        }
        let alerts = joining(200, 175, 800 * MB);
        assert!(titles(&alerts).contains(&"Memory Growth: xcode"), "{:?}", titles(&alerts));
    }

    #[test]
    fn an_app_opened_just_before_diskmon_started_still_gets_its_grace() {
        // "slack" (pid 5) loads from 100 MB to 1.1 GB over the first 20 s of the history.
        let alerts = |started_secs_before: u64| {
            let started = SystemTime::UNIX_EPOCH + Duration::from_secs(T0 - started_secs_before);
            let store = history_full(
                90,
                |i| 2 * i as u64,
                |pid| (pid == 5).then_some(started),
                |i| (vec![workload("slack", GroupCategory::UserApplication, &[5], 100 * MB + 100 * MB * i.min(10) as u64)], 30.0),
            );
            DiagnosticEngine::new().analyze(&store)
        };
        // Started 10 s before diskMon: still loading.
        assert!(alerts(10).is_empty(), "{:?}", titles(&alerts(10)));
        // Running for an hour already: the growth is real.
        assert!(titles(&alerts(3600)).contains(&"Memory Growth: slack"), "{:?}", titles(&alerts(3600)));
    }

    #[test]
    fn a_leak_that_starts_after_loading_is_flagged_as_steady() {
        // pid 2 joins "xcode" at sample 5 and loads 600 MB; from sample 65, when its grace
        // ends, it climbs 5 MB every 2 s: 420 MB in all, too little for plain growth, so
        // only the steady climb can raise this.
        let store = history(150, |i| {
            let w = if i < 5 {
                workload("xcode", GroupCategory::Ide, &[1], 30 * MB)
            } else {
                let loaded = 60 * MB * (i - 5).min(10) as u64;
                let leak = 5 * MB * i.saturating_sub(65) as u64;
                workload("xcode", GroupCategory::Ide, &[2, 1], 30 * MB + loaded + leak)
            };
            (vec![w], 30.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        assert_eq!(titles(&alerts), ["Steady Memory Growth: xcode"]);
    }

    #[test]
    fn opening_an_app_is_not_an_alert() {
        // Opening: 10 s in, with its 40 processes just started.
        let alerts = opening(105, 100, usize::MAX, 0);
        assert!(alerts.is_empty(), "{:?}", titles(&alerts));
        // Just opened: 60 s ago.
        let alerts = opening(130, 100, usize::MAX, 0);
        assert!(alerts.is_empty(), "{:?}", titles(&alerts));
        // Open for 3 minutes, and settled.
        let alerts = opening(190, 100, usize::MAX, 0);
        assert!(alerts.is_empty(), "{:?}", titles(&alerts));
    }

    #[test]
    fn an_opened_app_that_keeps_growing_is_still_flagged() {
        // Opened at sample 100, then another 800 MB once it had settled.
        let alerts = opening(200, 100, 175, 800 * MB);
        assert!(titles(&alerts).contains(&"Memory Growth: slack"), "{:?}", titles(&alerts));
    }

    #[test]
    fn a_running_app_growing_a_little_is_not_an_alert() {
        // A few new tabs: +300 MB on a 16 GB machine.
        let store = history(60, |i| {
            let bytes = if i < 40 { GB } else { GB + 300 * MB };
            (vec![workload("app", GroupCategory::UserApplication, &[1], bytes)], 10.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        assert!(alerts.is_empty(), "{:?}", titles(&alerts));
    }

    #[test]
    fn a_single_jump_is_growth_but_not_steady() {
        let store = history(60, |i| {
            let bytes = if i < 40 { GB } else { GB + 600 * MB };
            (vec![workload("app", GroupCategory::UserApplication, &[1], bytes)], 10.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        let alert = alerts.iter().find(|a| a.title == "Memory Growth: app").expect("growth alert");
        assert!(alert.evidence.iter().any(|e| e.starts_with("Biggest Jump: +600 MB")), "{:?}", alert.evidence);
    }

    #[test]
    fn pressure_alert_names_who_grew_and_the_largest_apps() {
        let store = history(30, |i| {
            let workloads = vec![
                workload("docker", GroupCategory::ContainerRuntime, &[1], 5 * GB),
                workload("slack", GroupCategory::UserApplication, &[2], 600 * MB + 20 * MB * i as u64),
            ];
            (workloads, if i == 29 { 82.0 } else { 40.0 })
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        let alert = alerts.iter().find(|a| a.title == "High Memory Pressure").expect("pressure alert");
        assert_eq!(alert.severity, DiagnosticSeverity::Critical);
        assert_eq!(alert.target_workload_id.as_deref(), Some("slack"), "the grower is the cause, not the largest app");
        assert!(alert.explanation.contains("'slack' grew the most: +580 MB"), "{}", alert.explanation);
        assert!(alert.evidence.iter().any(|e| e.starts_with("Largest: docker 5.00 GB")), "{:?}", alert.evidence);
        assert!(alert.suggestion.as_deref().unwrap().starts_with("Restart 'slack'"));
    }

    #[test]
    fn pressure_alert_falls_back_to_the_largest_apps() {
        let store = history(5, |_| (vec![workload("docker", GroupCategory::ContainerRuntime, &[1], 5 * GB)], 90.0));
        let alerts = DiagnosticEngine::new().analyze(&store);
        let alert = alerts.iter().find(|a| a.title == "High Memory Pressure").expect("pressure alert");
        assert_eq!(alert.target_workload_id.as_deref(), Some("docker"));
        assert!(alert.explanation.contains("the largest are 'docker' (5.00 GB)"), "{}", alert.explanation);
    }

    #[test]
    fn linux_memory_stalls_raise_pressure_below_the_usage_threshold() {
        let mut store = history(3, |_| (vec![workload("app", GroupCategory::UserApplication, &[1], GB)], 50.0));
        let mut latest = store.latest().unwrap().clone();
        latest.system_metrics.memory_stall_pct = Some(12.0);
        store.push(latest);
        let alerts = DiagnosticEngine::new().analyze(&store);
        let alert = alerts.iter().find(|a| a.title == "High Memory Pressure").expect("stall alert");
        assert_eq!(alert.severity, DiagnosticSeverity::Warning);
        assert!(alert.explanation.contains("12% of the last 10 seconds"), "{}", alert.explanation);
    }

    #[test]
    fn ignored_pid_is_never_flagged_or_named() {
        let store = history(30, |i| {
            let workloads = vec![
                workload("diskmon", GroupCategory::UserApplication, &[42], 6 * GB + 50 * MB * i as u64),
                workload("other", GroupCategory::UserApplication, &[7], GB),
            ];
            (workloads, 85.0)
        });
        let alerts = DiagnosticEngine::new().ignoring_pid(42).analyze(&store);
        assert!(alerts.iter().all(|a| a.target_workload_id.as_deref() != Some("diskmon")), "{:?}", titles(&alerts));
        assert!(alerts.iter().all(|a| !a.explanation.contains("diskmon")), "{:?}", alerts);
        let pressure = alerts.iter().find(|a| a.title == "High Memory Pressure").expect("pressure alert");
        assert_eq!(pressure.target_workload_id.as_deref(), Some("other"));
    }

    #[test]
    fn every_alert_has_a_suggestion() {
        let store = history(30, |i| {
            let mut w = workload("busy", GroupCategory::Browser, &[1], 7 * GB + 40 * MB * i as u64);
            w.aggregated_metrics.cpu_usage_pct = 180.0;
            (vec![w], 80.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        assert!(alerts.len() >= 3, "{:?}", titles(&alerts));
        assert!(alerts.iter().all(|a| a.suggestion.is_some()), "{:?}", titles(&alerts));
    }

    #[test]
    fn a_pause_in_sampling_is_not_steady_growth() {
        // 30 flat samples, a 10-minute pause, then 30 flat samples 400 MB higher.
        let store = history_at(
            60,
            |i| if i < 30 { 2 * i as u64 } else { 600 + 2 * i as u64 },
            |i| {
                let bytes = if i < 30 { GB } else { GB + 400 * MB };
                (vec![workload("chrome", GroupCategory::Browser, &[1], bytes)], 10.0)
            },
        );
        let alerts = DiagnosticEngine::new().analyze(&store);
        assert!(!titles(&alerts).iter().any(|t| t.contains("Growth")), "{:?}", titles(&alerts));
    }

    #[test]
    fn growth_that_levelled_off_is_not_called_steady() {
        // Climbs 10 MB per sample for 4 minutes, then flat for the last minute.
        let store = history(150, |i| {
            (vec![workload("app", GroupCategory::UserApplication, &[1], GB + 10 * MB * i.min(120) as u64)], 10.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        assert!(titles(&alerts).contains(&"Memory Growth: app"), "{:?}", titles(&alerts));
        assert!(!titles(&alerts).iter().any(|t| t.starts_with("Steady")), "{:?}", titles(&alerts));
    }

    #[test]
    fn pressure_does_not_blame_a_small_grower() {
        let store = history(30, |i| {
            let workloads = vec![
                workload("docker", GroupCategory::ContainerRuntime, &[1], 10 * GB),
                workload("slack", GroupCategory::UserApplication, &[2], 500 * MB + 2 * MB * i as u64),
            ];
            (workloads, 85.0)
        });
        let alerts = DiagnosticEngine::new().analyze(&store);
        let alert = alerts.iter().find(|a| a.title == "High Memory Pressure").expect("pressure alert");
        assert_eq!(alert.target_workload_id.as_deref(), Some("docker"), "+58 MB on 16 GB isn't the cause");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(fmt_duration(42.0), "42 s");
        assert_eq!(fmt_duration(160.0), "3 min");
        assert_eq!(fmt_duration(7200.0), "2.0 h");
    }
}
