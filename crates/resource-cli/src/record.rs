//! `resource-cli record`: runs the desktop app's pipeline without a window and records
//! every sample into the history database, until Ctrl-C.

use std::path::PathBuf;
use std::time::Instant;

use resource_core::pipeline::{HISTORY_CAPACITY, REFRESH_INTERVAL};
use resource_core::{DiagnosticEngine, GroupingEngine, Pipeline};
use resource_platform::{NativeCollector, SystemCollector};
use resource_store::Store;

const USAGE: &str = "\
usage: resource-cli record [--db PATH]

  --db PATH  database to record into (default: the one the desktop app uses)

Samples every 2 seconds, like the desktop app, until you press Ctrl-C.";

#[derive(Debug, PartialEq)]
struct Options {
    db: Option<PathBuf>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self { db: None };
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--db" => options.db = Some(it.next().ok_or("--db needs a path")?.into()),
                "-h" | "--help" => return Err(USAGE.to_string()),
                other => return Err(format!("unknown option '{other}'\n\n{USAGE}")),
            }
        }
        Ok(options)
    }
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
    let path = match options.db {
        Some(path) => path,
        None => resource_store::default_path()?,
    };
    let mut store = match Store::open(&path) {
        Ok(store) => store,
        Err(e @ resource_store::StoreError::InUse(_)) => {
            eprintln!("{e}. Quit it first, or record into another file with --db.");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Couldn't open {}: {e}", path.display());
            std::process::exit(1);
        }
    };

    let collector = NativeCollector::new();
    let (grouping, notice) = GroupingEngine::load();
    if let Some(notice) = notice {
        eprintln!("{notice}");
    }
    let mut pipeline = Pipeline::new(grouping, DiagnosticEngine::new().ignoring_pid(std::process::id()), HISTORY_CAPACITY);

    // Listen for Ctrl-C from the start; the loop stops at its next pause.
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = stop.send(true);
        }
    });

    println!("Recording to {} every {} s. Press Ctrl-C to stop.", path.display(), REFRESH_INTERVAL.as_secs());
    let started = Instant::now();
    let mut recorded = 0u64;
    let mut last_error = None;
    loop {
        let at = Instant::now();
        let collected = async {
            let system_metrics = collector.collect_system_metrics().await?;
            let processes = collector.collect_processes().await?;
            Ok::<_, resource_platform::TelemetryError>((system_metrics, processes))
        }
        .await;
        // Like the app: a failed read or write is reported once and sampling carries on.
        let error = match collected {
            Ok((system_metrics, processes)) => {
                let sample = pipeline.ingest(system_metrics, processes, at);
                match store.record(&sample) {
                    Ok(()) => {
                        recorded += 1;
                        None
                    }
                    Err(e) => Some(format!("Couldn't record a sample: {e}")),
                }
            }
            Err(e) => Some(format!("Couldn't read processes: {e}")),
        };
        if error.is_some() && error != last_error {
            eprintln!("{}", error.as_deref().unwrap_or_default());
        }
        last_error = error;

        tokio::select! {
            _ = stopped.changed() => break,
            _ = tokio::time::sleep(REFRESH_INTERVAL) => {}
        }
    }

    let size = store.size_bytes().map(crate::bench::mb).unwrap_or_else(|e| e.to_string());
    println!(
        "\nStopped. Recorded {recorded} samples in {:.0} s; {} is {size}.",
        started.elapsed().as_secs_f64(),
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options() {
        assert_eq!(Options::parse(&[]).unwrap(), Options { db: None });
        assert_eq!(Options::parse(&args(&["--db", "/tmp/h.sqlite3"])).unwrap(), Options { db: Some("/tmp/h.sqlite3".into()) });
        assert!(Options::parse(&args(&["--db"])).unwrap_err().contains("needs a path"));
        assert!(Options::parse(&args(&["--seconds", "5"])).unwrap_err().contains("unknown option"));
        assert_eq!(Options::parse(&args(&["--help"])).unwrap_err(), USAGE);
    }
}
