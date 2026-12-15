use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, UNIX_EPOCH};

use resource_core::{
    DiagnosticAlert, DiagnosticEngine, DiagnosticSeverity, GroupCategory, GroupingEngine, Pipeline, ProcessInfo,
    ProcessMetrics, ProcessSnapshot, Rates, Sample, SystemMetrics, SystemSnapshot, WorkloadGroup,
};

use super::*;

const MB: u64 = 1024 * 1024;
const GB: u64 = 1024 * MB;
/// A multiple of 10 minutes, so minute and 10-minute steps line up with the samples.
const T0: i64 = 1_700_000_400;

fn temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("history.sqlite3")).unwrap();
    (dir, store)
}

/// A sample at `ts` with one workload per (name, footprint, CPU %) and alerts by title.
fn sample(ts: i64, apps: &[(&str, u64, f32)], alerts: &[&str]) -> Sample {
    let workloads = apps
        .iter()
        .enumerate()
        .map(|(i, (name, footprint, _))| WorkloadGroup {
            id: format!("app:{name}"),
            name: name.to_string(),
            category: GroupCategory::Browser,
            root_pid: 100 + i as u32,
            member_pids: vec![100 + i as u32, 1000 + i as u32],
            aggregated_metrics: ProcessMetrics { phys_footprint: *footprint, ..Default::default() },
        })
        .collect();
    let workload_rates =
        apps.iter().map(|(name, _, cpu)| (format!("app:{name}"), Rates { cpu_pct: *cpu, ..Default::default() })).collect();
    let alerts = alerts
        .iter()
        .map(|title| DiagnosticAlert {
            severity: DiagnosticSeverity::Warning,
            title: title.to_string(),
            explanation: String::new(),
            target_workload_id: Some("app:chrome".into()),
            evidence: Vec::new(),
            suggestion: None,
        })
        .collect();
    Sample {
        snapshot: SystemSnapshot {
            timestamp: UNIX_EPOCH + Duration::from_secs(ts as u64),
            system_metrics: SystemMetrics {
                total_memory: 16 * GB,
                free_memory: 2 * GB,
                inactive_memory: 3 * GB,
                swap_used: GB,
                memory_pressure_pct: 40.0,
                ..Default::default()
            },
            processes: HashMap::new(),
            workloads,
        },
        rates: HashMap::new(),
        workload_rates,
        alerts,
        delta: None,
    }
}

fn count(store: &Store, sql: &str) -> i64 {
    store.conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn only_one_recorder_writes_at_a_time() {
    let (_dir, first) = temp_store();
    let path = first.path().to_path_buf();
    assert!(matches!(Store::open(&path), Err(StoreError::InUse(_))));
    // Reading still works while it records.
    assert!(Store::open_read_only(&path).is_ok());
    drop(first);
    assert!(Store::open(&path).is_ok());
}

#[test]
fn recorders_starting_together_create_the_database_once() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let (start, done) = (std::sync::Arc::new(std::sync::Barrier::new(4)), std::sync::Arc::new(std::sync::Barrier::new(4)));
        let openers: Vec<_> = (0..4)
            .map(|_| {
                let (path, start, done) = (path.clone(), std::sync::Arc::clone(&start), std::sync::Arc::clone(&done));
                std::thread::spawn(move || {
                    start.wait();
                    let result = Store::open(&path);
                    // Hold the winner's lock until every opener has tried.
                    done.wait();
                    match result {
                        Ok(_) => "recording",
                        Err(StoreError::InUse(_)) => "in use",
                        Err(e) => panic!("{e}"),
                    }
                })
            })
            .collect();
        let mut outcomes: Vec<_> = openers.into_iter().map(|o| o.join().unwrap()).collect();
        outcomes.sort();
        assert_eq!(outcomes, ["in use", "in use", "in use", "recording"]);
    }
}

#[test]
fn a_clock_set_back_keeps_averaging_and_storing_alerts() {
    let (_dir, mut store) = temp_store();
    for i in 0..90 {
        store.record(&sample(T0 + 2 * i, &[("chrome", GB, 5.0)], &["High Memory Pressure"])).unwrap();
    }
    // Two hours back, as when a wrong clock is corrected.
    let back = T0 - 7200;
    for i in 0..90 {
        store.record(&sample(back + 2 * i, &[("chrome", 2 * GB, 5.0)], &["High Memory Pressure"])).unwrap();
    }
    let minutes = count(&store, &format!("SELECT COUNT(*) FROM system WHERE tier = 1 AND ts >= {back} AND ts < {T0}"));
    assert_eq!(minutes, 2, "the completed minutes after the change are averaged");
    let footprint = count(&store, &format!("SELECT footprint FROM workload WHERE tier = 1 AND ts = {back}"));
    assert_eq!(footprint as u64, 2 * GB);
    // The alert recorded "later" before the change doesn't hold this one back.
    assert_eq!(store.events(back, back + 600).unwrap().len(), 1);
}

#[test]
fn a_rise_in_severity_is_stored_within_five_minutes() {
    let (_dir, mut store) = temp_store();
    store.record(&sample(T0, &[], &["Memory Spike: Chrome"])).unwrap();
    let mut critical = sample(T0 + 10, &[], &["Memory Spike: Chrome"]);
    critical.alerts[0].severity = DiagnosticSeverity::Critical;
    store.record(&critical).unwrap();
    let severities: Vec<_> = store.events(T0, T0 + 600).unwrap().into_iter().map(|e| e.severity).collect();
    assert_eq!(severities, [DiagnosticSeverity::Warning, DiagnosticSeverity::Critical]);
}

#[test]
fn creates_the_database_with_wal_incremental_vacuum_and_a_version() {
    let (_dir, store) = temp_store();
    let journal: String = store.conn.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
    let vacuum: i64 = store.conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0)).unwrap();
    let sync: i64 = store.conn.pragma_query_value(None, "synchronous", |r| r.get(0)).unwrap();
    let version: i64 = store.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!((journal.as_str(), vacuum, sync, version), ("wal", 2, 1, SCHEMA_VERSION));

    // Reopening keeps the data and the format.
    let path = store.path().to_path_buf();
    drop(store);
    assert!(Store::open(&path).is_ok());
}

#[test]
fn records_a_sample_and_reads_it_back() {
    let (_dir, mut store) = temp_store();
    let apps = [("chrome", 900 * MB, 12.5), ("tiny", 5 * MB, 0.2), ("busy", 4 * MB, 3.0), ("slack", 300 * MB, 0.0)];
    store.record(&sample(T0, &apps, &["High Memory Share: Chrome"])).unwrap();

    let top = store.top_apps(Range::Hour, T0).unwrap();
    let names: Vec<&str> = top.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["chrome", "slack", "busy"], "tiny is under 10 MB and 1% CPU");
    assert_eq!((top[0].avg_footprint, top[0].peak_footprint, top[0].samples), (900 * MB, 900 * MB, 1));
    assert_eq!(top[0].avg_cpu_pct, 12.5);
    assert_eq!(top[0].category, GroupCategory::Browser);

    let system = store.system_series(Range::Hour, T0).unwrap();
    assert_eq!(system.len(), 1);
    assert_eq!((system[0].total, system[0].available, system[0].swap_used), (16 * GB, 5 * GB, GB));
    assert_eq!((system[0].pressure_pct, system[0].stall_pct), (40.0, None));

    let moment = store.moment(Range::Hour, T0).unwrap();
    let rows: Vec<(&str, u64, f32)> = moment.apps.iter().map(|a| (a.name.as_str(), a.footprint, a.processes)).collect();
    assert_eq!(rows, [("chrome", 900 * MB, 2.0), ("slack", 300 * MB, 2.0), ("Other apps", 5 * MB, 2.0), ("busy", 4 * MB, 2.0)]);
    assert_eq!(moment.events.len(), 1);
    assert_eq!(moment.events[0].workload_key.as_deref(), Some("app:chrome"));
    assert_eq!(moment.events[0].severity, DiagnosticSeverity::Warning);

    // A reader sees the same data while the writer is open.
    let reader = Store::open_read_only(store.path()).unwrap();
    assert_eq!(reader.top_apps(Range::Hour, T0).unwrap(), top);
    let timeline = reader.timeline(Range::Hour, T0, 1, Some("app:busy")).unwrap();
    let lines: Vec<(&str, &[(i64, u64)])> = timeline.apps.iter().map(|s| (s.app.name.as_str(), s.points.as_slice())).collect();
    assert_eq!(lines, [("chrome", &[(T0, 900 * MB)][..]), ("busy", &[(T0, 4 * MB)][..])]);
    assert_eq!(timeline.events.len(), 1);
}

#[test]
fn stores_at_most_60_apps_and_sums_the_rest() {
    let (_dir, mut store) = temp_store();
    let names: Vec<String> = (0..70).map(|i| format!("app{i:02}")).collect();
    let apps: Vec<(&str, u64, f32)> = names.iter().enumerate().map(|(i, n)| (n.as_str(), (100 + i as u64) * MB, 0.0)).collect();
    store.record(&sample(T0, &apps, &[])).unwrap();

    let moment = store.moment(Range::Hour, T0).unwrap();
    assert_eq!(moment.apps.len(), 61);
    let names: Vec<&str> = moment.apps.iter().map(|a| a.name.as_str()).collect();
    assert!(names.contains(&"app69") && names.contains(&"app10") && !names.contains(&"app09"), "the 60 biggest are kept");
    let other = moment.apps.iter().find(|a| a.key == OTHER_KEY).unwrap();
    // The ten smallest: 100..=109 MB.
    assert_eq!(other.footprint, (100..110).sum::<u64>() * MB);
    assert_eq!(other.processes, 20.0);
    assert_eq!(store.top_apps(Range::Hour, T0).unwrap().len(), 60, "Other apps isn't ranked");
}

#[test]
fn compaction_averages_completed_steps_and_expires_each_tier() {
    let (_dir, mut store) = temp_store();
    // 90 minutes of samples every 2 s. Chrome uses 100 MB in the first half of each
    // minute and 200 MB in the second; pressure alternates 30% and 50%.
    let end = T0 + 90 * 60;
    for ts in (T0..end).step_by(2) {
        let second_half = ts % 60 >= 30;
        let mut s = sample(ts, &[("chrome", if second_half { 200 * MB } else { 100 * MB }, 4.0)], &[]);
        s.snapshot.system_metrics.memory_pressure_pct = if second_half { 50.0 } else { 30.0 };
        store.record(&s).unwrap();
    }
    let last = end - 2;

    // Compaction last ran at the sample 89 minutes in: raw rows are kept an hour from then.
    assert_eq!(count(&store, "SELECT MIN(ts) FROM system WHERE tier = 0"), T0 + 89 * 60 - 3600);

    // Every minute before that one is averaged.
    let minutes = store.system_series(Range::Day, last).unwrap();
    assert_eq!(minutes.first().unwrap().ts, T0);
    assert_eq!(minutes.len(), 89);
    for m in &minutes {
        assert_eq!((m.samples, m.pressure_pct, m.available), (30, 40.0, 5 * GB));
    }
    let chrome = store.top_apps(Range::Day, last).unwrap().remove(0);
    assert_eq!((chrome.avg_footprint, chrome.peak_footprint, chrome.avg_cpu_pct), (150 * MB, 200 * MB, 4.0));

    // Eight full 10-minute steps; the ninth is still running.
    let tens = store.system_series(Range::Week, last).unwrap();
    assert_eq!(tens.iter().map(|t| t.ts).collect::<Vec<_>>(), (0..8).map(|i| T0 + i * 600).collect::<Vec<_>>());
    assert!(tens.iter().all(|t| t.samples == 300 && t.pressure_pct == 40.0));
    let chrome = store.top_apps(Range::Week, last).unwrap().remove(0);
    assert_eq!((chrome.avg_footprint, chrome.peak_footprint, chrome.samples), (150 * MB, 200 * MB, 2400));

    // A day later only 10-minute rows are left; two weeks later nothing, apps included.
    store.compact(last + 25 * 3600).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM system WHERE tier < 2"), 0);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM workload WHERE tier < 2"), 0);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM workload WHERE tier = 2"), 9);
    store.compact(last + 15 * 24 * 3600).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM system") + count(&store, "SELECT COUNT(*) FROM workload"), 0);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM app"), 0);

    // Recording carries on after apps were pruned.
    store.record(&sample(last + 15 * 24 * 3600, &[("chrome", 300 * MB, 0.0)], &[])).unwrap();
    assert_eq!(store.top_apps(Range::Hour, last + 15 * 24 * 3600).unwrap()[0].avg_footprint, 300 * MB);
}

#[test]
fn stall_is_averaged_only_where_it_was_measured() {
    let (_dir, mut store) = temp_store();
    for (i, stall) in [Some(10.0), None, Some(20.0)].into_iter().enumerate() {
        let mut s = sample(T0 + 2 * i as i64, &[], &[]);
        s.snapshot.system_metrics.memory_stall_pct = stall;
        store.record(&s).unwrap();
    }
    store.compact(T0 + 60).unwrap();
    let minute = store.system_series(Range::Day, T0 + 60).unwrap();
    assert_eq!((minute[0].samples, minute[0].stall_pct), (3, Some(15.0)));
}

#[test]
fn the_size_cap_deletes_the_oldest_data_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.sqlite3");
    let cap = 256 * 1024;
    let mut store = Store::open(&path).unwrap().with_cap(cap);
    let names: Vec<String> = (0..60).map(|i| format!("app{i:02}")).collect();
    let apps: Vec<(&str, u64, f32)> = names.iter().map(|n| (n.as_str(), 50 * MB, 0.0)).collect();
    // 30 minutes of 60 apps: far more than 256 KB.
    let end = T0 + 30 * 60;
    for ts in (T0..end).step_by(2) {
        store.record(&sample(ts, &apps, &["Memory Spike: app00"])).unwrap();
    }
    store.compact(end).unwrap();
    assert!(store.size_bytes().unwrap() <= cap, "{} > {cap}", store.size_bytes().unwrap());
    // Closing merges the write-ahead log into the file.
    drop(store);
    let on_disk = std::fs::metadata(&path).unwrap().len();
    assert!(on_disk <= cap, "the file takes {on_disk} > {cap}");
    assert!(!wal(&path).exists());

    // The newest sample survives; the first minutes are gone from every tier.
    let store = Store::open_read_only(&path).unwrap();
    assert_eq!(store.moment(Range::Hour, end - 2).unwrap().apps.len(), 60);
    let oldest: i64 = count(&store, "SELECT MIN(ts) FROM system");
    assert!(oldest > T0 + 60, "oldest row at +{} s", oldest - T0);
    assert!(count(&store, "SELECT MIN(ts) FROM event") >= oldest - 300);
}

fn wal(path: &std::path::Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

#[test]
fn the_same_alert_is_stored_once_per_five_minutes() {
    let (_dir, mut store) = temp_store();
    for (offset, titles) in [
        (0, vec!["Memory Spike: Chrome"]),
        (2, vec!["Memory Spike: Chrome", "High Memory Pressure"]),
        (120, vec!["Memory Spike: Chrome"]),
        (298, vec!["Memory Spike: Chrome", "High Memory Pressure"]),
        (300, vec!["Memory Spike: Chrome"]),
    ] {
        store.record(&sample(T0 + offset, &[], &titles)).unwrap();
    }
    let events: Vec<(i64, String)> =
        store.events(T0, T0 + 600).unwrap().into_iter().map(|e| (e.ts - T0, e.title)).collect();
    assert_eq!(
        events,
        [(0, "Memory Spike: Chrome".into()), (2, "High Memory Pressure".into()), (300, "Memory Spike: Chrome".into())]
    );
}

#[test]
fn never_stores_command_lines_paths_or_working_folders() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.sqlite3");
    let mut store = Store::open(&path).unwrap();

    let secrets = ["sk-live-TOPSECRET", "/Users/alice", "acme-private", "/usr/local/private-tools", "server.js"];
    let process = |pid: u32, cpu_ns: u64| {
        let info = ProcessInfo {
            pid,
            ppid: 1,
            name: "node".into(),
            executable_path: Some("/usr/local/private-tools/bin/node".into()),
            command_line: vec!["node".into(), "server.js".into(), "--api-key=sk-live-TOPSECRET".into()],
            working_directory: Some("/Users/alice/acme-private/shop".into()),
            user_id: 501,
            start_time: None,
        };
        let metrics = ProcessMetrics { phys_footprint: 700 * MB, user_time_ns: cpu_ns, ..Default::default() };
        (pid, ProcessSnapshot { info, metrics })
    };
    // 700 MB of 1 GB raises a "High Memory Share" alert, so an event is stored too.
    let system = SystemMetrics { total_memory: GB, free_memory: 100 * MB, ..Default::default() };
    let mut pipeline = Pipeline::new(GroupingEngine::new(), DiagnosticEngine::new(), 10);
    let t = Instant::now();
    pipeline.ingest(system.clone(), HashMap::from([process(42, 0)]), t);
    let sample = pipeline.ingest(system, HashMap::from([process(42, 1_000_000_000)]), t + Duration::from_secs(2));
    assert!(!sample.alerts.is_empty(), "the test needs an alert");
    assert!(sample.snapshot.processes[&42].info.command_line.len() == 3, "the sample does carry the secrets");
    store.record(&sample).unwrap();
    drop(store);

    // Closing checkpoints the log into the file; check every byte written, log included.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend(std::fs::read(wal(&path)).unwrap_or_default());
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("shop"), "the project's name is stored");
    for secret in secrets {
        assert!(!text.contains(secret), "{secret} was written to the database");
    }
}

#[test]
fn reading_needs_an_existing_recording() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("none.sqlite3");
    assert!(matches!(Store::open_read_only(&missing), Err(StoreError::Empty(_))));
    // A writer opened it but stored nothing yet: still readable, just empty.
    let store = Store::open(&missing).unwrap();
    let reader = Store::open_read_only(store.path()).unwrap();
    assert!(reader.top_apps(Range::Week, T0).unwrap().is_empty());
    assert!(reader.timeline(Range::Week, T0, 8, None).unwrap().apps.is_empty());
}

#[test]
fn ranges_parse_and_map_to_tiers() {
    assert_eq!(Range::ALL.map(|r| Range::parse(r.label())), [Some(Range::Hour), Some(Range::Day), Some(Range::Week)]);
    assert_eq!(Range::parse("2h"), None);
    assert_eq!(Range::ALL.map(Range::tier), Tier::ALL);
    // Each range fits in its tier's retention.
    assert!(Range::ALL.iter().all(|r| r.secs() <= r.tier().keep_secs()));
}
