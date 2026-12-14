//! `resource-cli bench`: measures what diskMon's sampling costs by running the desktop
//! app's pipeline (collect → group → history → alerts) on its schedule, without drawing.
//! With `--record` it also records every sample, as the app does, into a temporary database.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use resource_core::pipeline::{HISTORY_CAPACITY, REFRESH_INTERVAL};
use resource_core::{DiagnosticEngine, GroupingEngine, Pipeline};
use resource_platform::{NativeCollector, SystemCollector};
use resource_store::Store;

const USAGE: &str = "\
usage: resource-cli bench [--seconds N] [--interval-ms N] [--spawn N] [--record]

  --seconds N      how long to run (default 360: long enough to fill the 5-minute history)
  --interval-ms N  time between samples (default 2000, the desktop app's refresh)
  --spawn N        start N idle extra processes first, to measure a busier machine
  --record         also record every sample, as the app does, into a temporary database";

#[derive(Debug)]
struct Options {
    duration: Duration,
    interval: Duration,
    spawn: usize,
    record: bool,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self { duration: Duration::from_secs(360), interval: REFRESH_INTERVAL, spawn: 0, record: false };
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let mut value = || -> Result<u64, String> {
                let raw = it.next().ok_or_else(|| format!("{flag} needs a number"))?;
                raw.parse().map_err(|_| format!("{flag}: '{raw}' is not a whole number"))
            };
            match flag.as_str() {
                "--seconds" => options.duration = Duration::from_secs(value()?),
                "--interval-ms" => options.interval = Duration::from_millis(value()?),
                "--spawn" => options.spawn = value()? as usize,
                "--record" => options.record = true,
                "-h" | "--help" => return Err(USAGE.to_string()),
                other => return Err(format!("unknown option '{other}'\n\n{USAGE}")),
            }
        }
        Ok(options)
    }
}

/// Run by `--spawn`: an idle process that exits when the benchmark closes its stdin,
/// so none are left behind even if the benchmark is killed.
pub fn idle() {
    let _ = std::io::stdin().read(&mut [0u8; 1]);
}

pub async fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(message) if message == USAGE => {
            println!("{USAGE}");
            return Ok(());
        }
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let extra = spawn_idle(options.spawn)?;

    let collector = NativeCollector::new();
    let own_pid = std::process::id();
    let (grouping, notice) = GroupingEngine::load();
    if let Some(notice) = notice {
        eprintln!("{notice}");
    }
    let mut pipeline = Pipeline::new(grouping, DiagnosticEngine::new().ignoring_pid(own_pid), HISTORY_CAPACITY);
    // The folder and the database in it are deleted when the benchmark ends.
    let temp = if options.record { Some(tempfile::tempdir()?) } else { None };
    let mut store = temp.as_ref().map(|dir| Store::open(&dir.path().join("history.sqlite3"))).transpose()?;

    println!(
        "Running the desktop app's sampling pipeline every {} ms for {} s{}{}…",
        options.interval.as_millis(),
        options.duration.as_secs(),
        if extra.is_empty() { String::new() } else { format!(" with {} extra idle processes", extra.len()) },
        if store.is_some() { ", recording every sample" } else { "" }
    );

    let started = Instant::now();
    let mut times: Vec<Duration> = Vec::new();
    let mut record_times: Vec<Duration> = Vec::new();
    let mut processes_seen = 0;
    let mut total_ram = 0;
    let mut first_own: Option<(u64, Instant, u64)> = None; // (CPU ns, at, footprint)
    let mut last_own: Option<(u64, Instant, u64)> = None;
    let mut peak_footprint = 0;

    // At least one sample, even with --seconds 0.
    while times.is_empty() || started.elapsed() < options.duration {
        let at = Instant::now();
        let system_metrics = collector.collect_system_metrics().await?;
        let processes = collector.collect_processes().await?;
        let sample = pipeline.ingest(system_metrics, processes, at);
        if let Some(store) = store.as_mut() {
            let recording = Instant::now();
            store.record(&sample)?;
            record_times.push(recording.elapsed());
        }
        times.push(at.elapsed());

        processes_seen = sample.snapshot.processes.len();
        total_ram = sample.snapshot.system_metrics.total_memory;
        if let Some(me) = sample.snapshot.processes.get(&own_pid) {
            let reading = (me.metrics.user_time_ns + me.metrics.system_time_ns, at, me.metrics.phys_footprint);
            first_own.get_or_insert(reading);
            last_own = Some(reading);
            peak_footprint = peak_footprint.max(me.metrics.phys_footprint);
        }
        tokio::time::sleep(options.interval).await;
    }
    stop(extra);

    times.sort();
    record_times.sort();
    let pick = |times: &[Duration], q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    println!();
    println!("Machine        {} {}, {} logical CPUs, {} RAM", std::env::consts::OS, std::env::consts::ARCH, cpus(), mb(total_ram));
    println!("Processes      {processes_seen}");
    println!("Samples        {} over {:.0} s (history keeps the last {})", times.len(), started.elapsed().as_secs_f64(), HISTORY_CAPACITY);
    println!("Sample time    median {} · p95 {} · max {}", ms(pick(&times, 0.5)), ms(pick(&times, 0.95)), ms(pick(&times, 1.0)));
    if let Some(store) = &store {
        println!(
            "Recording      median {} · p95 {} · max {} of that, database {} at the end",
            ms(pick(&record_times, 0.5)),
            ms(pick(&record_times, 0.95)),
            ms(pick(&record_times, 1.0)),
            mb(store.size_bytes()?)
        );
    }
    if let (Some((cpu0, at0, mem0)), Some((cpu1, at1, mem1))) = (first_own, last_own) {
        let secs = at1.duration_since(at0).as_secs_f64();
        if secs > 0.0 {
            let pct = cpu1.saturating_sub(cpu0) as f64 / 1e9 / secs * 100.0;
            println!("CPU            {pct:.2}% of one core on average");
        }
        println!("Memory         {} after the first sample → {} at the end (peak {})", mb(mem0), mb(mem1), mb(peak_footprint));
    }
    Ok(())
}

fn spawn_idle(count: usize) -> std::io::Result<Vec<Child>> {
    let exe = std::env::current_exe()?;
    (0..count)
        .map(|_| {
            Command::new(&exe)
                .arg("__idle")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        })
        .collect()
}

fn stop(children: Vec<Child>) {
    for mut child in children {
        drop(child.stdin.take()); // The child exits when its stdin closes.
        let _ = child.wait();
    }
}

fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

pub fn mb(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options() {
        let o = Options::parse(&args(&["--seconds", "60", "--spawn", "500"])).unwrap();
        assert_eq!((o.duration, o.interval, o.spawn, o.record), (Duration::from_secs(60), REFRESH_INTERVAL, 500, false));
        assert!(Options::parse(&args(&["--record", "--seconds", "5"])).unwrap().record);
        assert!(Options::parse(&args(&["--seconds"])).unwrap_err().contains("needs a number"));
        assert!(Options::parse(&args(&["--spawn", "lots"])).unwrap_err().contains("not a whole number"));
        assert!(Options::parse(&args(&["--fast"])).unwrap_err().contains("unknown option"));
    }
}
