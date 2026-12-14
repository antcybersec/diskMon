//! `resource-cli history`: the biggest apps and the alerts from the recording.

use std::path::PathBuf;
use std::time::SystemTime;

use chrono::{Local, TimeZone};
use resource_core::pipeline::REFRESH_INTERVAL;
use resource_store::{Range, Store, StoreError};

use crate::bench::mb;

const USAGE: &str = "\
usage: resource-cli history [--last 1h|24h|7d] [--app NAME] [--db PATH]

  --last RANGE  how far back to look (default 24h). 1h reads the 2-second samples,
                24h the 1-minute averages and 7d the 10-minute averages
  --app NAME    only apps whose name contains NAME, and their alerts
  --db PATH     database to read (default: the one the desktop app records into)";

/// Apps listed without `--app`.
const TOP: usize = 15;

#[derive(Debug, PartialEq)]
struct Options {
    range: Range,
    app: Option<String>,
    db: Option<PathBuf>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self { range: Range::Day, app: None, db: None };
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--last" => {
                    let raw = value()?;
                    options.range = Range::parse(raw).ok_or_else(|| format!("--last: '{raw}' isn't 1h, 24h or 7d"))?;
                }
                "--app" => options.app = Some(value()?.clone()),
                "--db" => options.db = Some(value()?.into()),
                "-h" | "--help" => return Err(USAGE.to_string()),
                other => return Err(format!("unknown option '{other}'\n\n{USAGE}")),
            }
        }
        Ok(options)
    }
}

pub fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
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
    let path = match options.db {
        Some(path) => path,
        None => resource_store::default_path()?,
    };
    let store = match Store::open_read_only(&path) {
        Ok(store) => store,
        Err(StoreError::Empty(_)) => {
            eprintln!("Nothing recorded yet at {}. diskMon records while it runs, or run `resource-cli record`.", path.display());
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Couldn't open {}: {e}", path.display());
            std::process::exit(1);
        }
    };
    let range = options.range;
    let now = resource_store::unix(SystemTime::now());

    let system = store.system_series(range, now)?;
    let mut apps = store.top_apps(range, now)?;
    let mut events = store.events(now - range.secs(), now)?;
    let samples: u64 = system.iter().map(|p| p.samples).sum();

    let step = match range.tier().step_secs() {
        s if s < 60 => format!("{s}-second samples"),
        s => format!("{}-minute averages", s / 60),
    };
    println!("diskMon history · last {} · {step} · {}", range.label(), path.display());
    if samples == 0 {
        println!("\nNothing recorded in the last {}.", range.label());
        if range != Range::Hour {
            println!("Averages are written once a full minute has been recorded.");
        }
        return Ok(());
    }
    let recorded = samples * REFRESH_INTERVAL.as_secs();
    println!("Recorded {} of the last {}.", duration(recorded), range.label());

    if let (Some(lowest), Some(peak)) = (
        system.iter().map(|p| p.available).min(),
        system.iter().map(|p| p.pressure_pct).max_by(f32::total_cmp),
    ) {
        let total = system.iter().map(|p| p.total).max().unwrap_or(0);
        println!("Memory: {} RAM, lowest available {}, highest pressure {peak:.0}%.", mb(total), mb(lowest));
    }

    if let Some(name) = &options.app {
        let needle = name.to_lowercase();
        apps.retain(|a| a.name.to_lowercase().contains(&needle));
        events.retain(|e| {
            e.workload_key.as_ref().is_some_and(|k| apps.iter().any(|a| &a.key == k)) || e.title.to_lowercase().contains(&needle)
        });
        if apps.is_empty() {
            println!("\nNo app named like '{name}' in the last {}.", range.label());
        }
    } else {
        apps.truncate(TOP);
    }

    if !apps.is_empty() {
        println!("\n{:<34} {:<16} {:>10} {:>10} {:>7} {:>6}", "APP", "CATEGORY", "AVERAGE", "PEAK", "CPU", "SEEN");
        for a in &apps {
            println!(
                "{:<34} {:<16} {:>10} {:>10} {:>6.1}% {:>5.0}%",
                truncate(&a.name, 34),
                format!("{:?}", a.category),
                mb(a.avg_footprint),
                mb(a.peak_footprint),
                a.avg_cpu_pct,
                (a.samples as f64 / samples as f64 * 100.0).min(100.0)
            );
        }
        println!("Sorted by memory × time. AVERAGE covers the samples the app was recorded in (at least 10 MB or 1% CPU); SEEN is the share of samples it was in.");
    }

    println!("\nALERTS ({})", events.len());
    for e in &events {
        let at = Local.timestamp_opt(e.ts, 0).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        println!("{at}  {:<8}  {}", format!("{:?}", e.severity), e.title);
    }
    if events.is_empty() {
        println!("None.");
    }
    Ok(())
}

/// `1h 05m`, `12m`, `40s`.
fn duration(secs: u64) -> String {
    match secs {
        s if s >= 3600 => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options() {
        assert_eq!(Options::parse(&[]).unwrap(), Options { range: Range::Day, app: None, db: None });
        let o = Options::parse(&args(&["--last", "7d", "--app", "Chrome", "--db", "h.sqlite3"])).unwrap();
        assert_eq!(o, Options { range: Range::Week, app: Some("Chrome".into()), db: Some("h.sqlite3".into()) });
        assert_eq!(Options::parse(&args(&["--last", "1h"])).unwrap().range, Range::Hour);
        assert!(Options::parse(&args(&["--last", "2d"])).unwrap_err().contains("isn't 1h, 24h or 7d"));
        assert!(Options::parse(&args(&["--app"])).unwrap_err().contains("needs a value"));
        assert!(Options::parse(&args(&["--top", "5"])).unwrap_err().contains("unknown option"));
        assert_eq!(Options::parse(&args(&["-h"])).unwrap_err(), USAGE);
    }

    #[test]
    fn durations_and_names() {
        assert_eq!([duration(40), duration(720), duration(3900)], ["40s", "12m", "1h 05m"]);
        assert_eq!(truncate("Google Chrome", 8), "Google …");
        assert_eq!(truncate("Chrome", 8), "Chrome");
    }
}
