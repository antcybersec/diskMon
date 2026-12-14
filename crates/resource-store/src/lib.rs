//! diskMon's recording: what each sample showed, kept in a small SQLite database so the
//! timeline and `resource-cli history` can look back.
//!
//! Every sample (one every 2 s) adds a row of system memory figures and one row per app
//! that is sizeable or busy. As rows age they are averaged into coarser steps: 2-second
//! rows are kept for an hour, 1-minute averages for a day and 10-minute averages for two
//! weeks. If the file still grows past its cap, the oldest data goes first.
//!
//! Only app ids, names and categories, alert titles and numbers are stored: never command
//! lines, paths or working folders, which can hold secrets such as API keys.

mod query;

pub use query::{AppSummary, Event, Moment, MomentApp, Series, SystemPoint, Timeline};

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use resource_core::{GroupCategory, Sample};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};

/// The database stays under this size: 50 MB.
pub const DEFAULT_CAP_BYTES: u64 = 50 * 1024 * 1024;

/// Apps below both thresholds in a sample are summed into one "Other apps" row.
const MIN_FOOTPRINT: u64 = 10 * 1024 * 1024;
const MIN_CPU_PCT: f32 = 1.0;
const MAX_APPS_PER_SAMPLE: usize = 60;

/// Key of the row that sums the apps not stored one by one.
pub const OTHER_KEY: &str = "(other)";
const OTHER_NAME: &str = "Other apps";

/// The same alert title isn't stored again within 5 minutes.
const EVENT_REPEAT_SECS: i64 = 5 * 60;
/// Compaction runs when a sample is at least this much newer than the last compaction.
const COMPACT_EVERY_SECS: i64 = 60;
/// Alert events are kept as long as the longest tier.
const EVENT_KEEP_SECS: i64 = 14 * 24 * 3600;

/// Stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 1;

/// Run inside the transaction that checked `user_version`.
const SCHEMA: &str = "
CREATE TABLE app (
    id INTEGER PRIMARY KEY,
    key TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    category TEXT NOT NULL
);
-- ts is Unix seconds: the sample time for raw rows, the start of the step for averages.
-- samples is how many raw samples a row stands for, so averages of averages stay exact.
CREATE TABLE system (
    tier INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    samples INTEGER NOT NULL,
    total INTEGER NOT NULL,
    available INTEGER NOT NULL,
    pressure REAL NOT NULL,
    stall REAL,
    swap_used INTEGER NOT NULL,
    PRIMARY KEY (tier, ts)
) WITHOUT ROWID;
-- footprint, cpu and processes are averages over the samples the app was stored in.
CREATE TABLE workload (
    tier INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    app INTEGER NOT NULL,
    samples INTEGER NOT NULL,
    footprint INTEGER NOT NULL,
    peak INTEGER NOT NULL,
    cpu REAL NOT NULL,
    processes REAL NOT NULL,
    PRIMARY KEY (tier, ts, app)
) WITHOUT ROWID;
CREATE TABLE event (
    ts INTEGER NOT NULL,
    severity TEXT NOT NULL,
    title TEXT NOT NULL,
    workload_key TEXT
);
CREATE INDEX event_ts ON event (ts);
CREATE INDEX event_title ON event (title, ts);
-- How far each tier has been averaged: minute_done, ten_minutes_done.
CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;
PRAGMA user_version = 1;
";

const PRUNE_APPS: &str = "DELETE FROM app WHERE id NOT IN (SELECT DISTINCT app FROM workload)";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("this system has no folder for app data")]
    NoDataDir,
    #[error("{path} was written by a newer diskMon (format {1})", path = .0.display())]
    NewerFormat(PathBuf, i64),
    #[error("nothing recorded yet at {}", .0.display())]
    Empty(PathBuf),
    #[error("another diskMon is already recording into {}", .0.display())]
    InUse(PathBuf),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// `<local app data>/diskmon/history.sqlite3`.
pub fn default_path() -> Result<PathBuf> {
    Ok(dirs::data_local_dir().ok_or(StoreError::NoDataDir)?.join("diskmon").join("history.sqlite3"))
}

/// The three resolutions rows are kept at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// One row per sample, kept 1 hour.
    Raw,
    /// 1-minute averages, kept 24 hours.
    Minute,
    /// 10-minute averages, kept 14 days.
    TenMinutes,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Raw, Tier::Minute, Tier::TenMinutes];

    fn id(self) -> i64 {
        match self {
            Tier::Raw => 0,
            Tier::Minute => 1,
            Tier::TenMinutes => 2,
        }
    }

    /// Time between rows: the app's refresh for raw rows.
    pub fn step_secs(self) -> i64 {
        match self {
            Tier::Raw => resource_core::pipeline::REFRESH_INTERVAL.as_secs() as i64,
            Tier::Minute => 60,
            Tier::TenMinutes => 600,
        }
    }

    pub fn keep_secs(self) -> i64 {
        match self {
            Tier::Raw => 3600,
            Tier::Minute => 24 * 3600,
            Tier::TenMinutes => 14 * 24 * 3600,
        }
    }
}

/// A span to look back over, read from the tier that covers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Range {
    #[default]
    Hour,
    Day,
    Week,
}

impl Range {
    pub const ALL: [Range; 3] = [Range::Hour, Range::Day, Range::Week];

    pub fn secs(self) -> i64 {
        match self {
            Range::Hour => 3600,
            Range::Day => 24 * 3600,
            Range::Week => 7 * 24 * 3600,
        }
    }

    pub fn tier(self) -> Tier {
        match self {
            Range::Hour => Tier::Raw,
            Range::Day => Tier::Minute,
            Range::Week => Tier::TenMinutes,
        }
    }

    /// As typed on the command line and shown in the app: `1h`, `24h`, `7d`.
    pub fn label(self) -> &'static str {
        match self {
            Range::Hour => "1h",
            Range::Day => "24h",
            Range::Week => "7d",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.label() == s)
    }
}

/// Unix seconds.
pub fn unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
    cap_bytes: u64,
    /// App key → its row id and the name and category stored with it.
    apps: HashMap<String, (i64, String, String)>,
    /// Time of the sample that last triggered compaction.
    last_compaction: Option<i64>,
    /// Held while recording, so only one diskMon (app or `resource-cli record`) writes.
    _writer: Option<std::fs::File>,
}

impl Store {
    /// Opens the database for recording, creating it and its folder if needed.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let writer = writer_lock(path)?;
        let mut conn = Connection::open(path)?;
        // Only takes effect before the first table is created, so set it first.
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // The app and `resource-cli record` may both open a new database at once: taking the
        // write lock before reading the version means only one of them creates the tables.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => tx.execute_batch(SCHEMA)?,
            SCHEMA_VERSION => {}
            newer => return Err(StoreError::NewerFormat(path.to_path_buf(), newer)),
        }
        tx.commit()?;
        Ok(Self { _writer: Some(writer), ..Self::new(conn, path) })
    }

    /// Opens an existing database for reading only, e.g. while the app records into it.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(StoreError::Empty(path.to_path_buf()));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
        let conn = Connection::open_with_flags(path, flags)?;
        match conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => Err(StoreError::Empty(path.to_path_buf())),
            SCHEMA_VERSION => Ok(Self::new(conn, path)),
            newer => Err(StoreError::NewerFormat(path.to_path_buf(), newer)),
        }
    }

    fn new(conn: Connection, path: &Path) -> Self {
        Self {
            conn,
            path: path.to_path_buf(),
            cap_bytes: DEFAULT_CAP_BYTES,
            apps: HashMap::new(),
            last_compaction: None,
            _writer: None,
        }
    }

    /// Replaces the 50 MB cap.
    pub fn with_cap(mut self, bytes: u64) -> Self {
        self.cap_bytes = bytes;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The database's size: what the file comes to once its write-ahead log is merged in.
    pub fn size_bytes(&self) -> Result<u64> {
        let pages: i64 = self.conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
        let page_size: i64 = self.conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
        Ok((pages * page_size) as u64)
    }

    /// Stores one sample in a single transaction, then compacts if a minute has passed.
    pub fn record(&mut self, sample: &Sample) -> Result<()> {
        let ts = unix(sample.snapshot.timestamp);
        if let Err(e) = self.write(sample, ts) {
            // A rolled-back transaction may have taken app ids with it.
            self.apps.clear();
            return Err(e);
        }
        // Times come from the samples, so a clock set back still compacts.
        if self.last_compaction.is_none_or(|last| ts >= last + COMPACT_EVERY_SECS || ts < last) {
            self.last_compaction = Some(ts);
            self.compact(ts)?;
        }
        Ok(())
    }

    fn write(&mut self, sample: &Sample, ts: i64) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let m = &sample.snapshot.system_metrics;
            tx.prepare_cached(
                "INSERT OR REPLACE INTO system (tier, ts, samples, total, available, pressure, stall, swap_used)
                 VALUES (0, ?1, 1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                ts,
                m.total_memory as i64,
                // Cached (inactive) pages are handed back on demand, as in the app's meter.
                (m.free_memory + m.inactive_memory) as i64,
                m.memory_pressure_pct as f64,
                m.memory_stall_pct.map(f64::from),
                m.swap_used as i64,
            ])?;

            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO workload (tier, ts, app, samples, footprint, peak, cpu, processes)
                 VALUES (0, ?1, ?2, 1, ?3, ?3, ?4, ?5)",
            )?;
            for row in rows(sample) {
                let id = app_id(&tx, &mut self.apps, row.key, row.name, &row.category)?;
                insert.execute(params![ts, id, row.footprint as i64, row.cpu_pct as f64, row.processes as f64])?;
            }

            let mut seen = tx.prepare_cached("SELECT EXISTS (SELECT 1 FROM event WHERE title = ?1 AND severity = ?2 AND ts > ?3 AND ts <= ?4)")?;
            let mut add =
                tx.prepare_cached("INSERT INTO event (ts, severity, title, workload_key) VALUES (?1, ?2, ?3, ?4)")?;
            for alert in &sample.alerts {
                // A rise to a higher severity is stored at once; rows newer than this sample, left
                // by a clock that was ahead, don't hold an alert back.
                let severity = to_text(&alert.severity);
                if !seen.query_row(params![alert.title, severity, ts - EVENT_REPEAT_SECS, ts], |r| r.get::<_, bool>(0))? {
                    add.execute(params![ts, severity, alert.title, alert.target_workload_id])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Averages completed minutes and 10-minute steps, deletes rows past their tier's
    /// retention, then enforces the size cap. `now` is the newest sample's time.
    pub fn compact(&mut self, now: i64) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        average(&tx, Tier::Raw, Tier::Minute, now, "minute_done")?;
        average(&tx, Tier::Minute, Tier::TenMinutes, now, "ten_minutes_done")?;
        // Apps only disappear for good when their last 10-minute rows expire.
        let mut apps_expired = false;
        for tier in Tier::ALL {
            let cutoff = now - tier.keep_secs();
            tx.execute("DELETE FROM system WHERE tier = ?1 AND ts < ?2", params![tier.id(), cutoff])?;
            let deleted = tx.execute("DELETE FROM workload WHERE tier = ?1 AND ts < ?2", params![tier.id(), cutoff])?;
            apps_expired |= tier == Tier::TenMinutes && deleted > 0;
        }
        tx.execute("DELETE FROM event WHERE ts < ?1", [now - EVENT_KEEP_SECS])?;
        if apps_expired {
            tx.execute(PRUNE_APPS, [])?;
        }
        tx.commit()?;
        if apps_expired {
            self.apps.clear();
        }
        self.enforce_cap()
    }

    /// Frees unused pages, then deletes the oldest data until the database fits its cap.
    fn enforce_cap(&mut self) -> Result<()> {
        if self.size_bytes()? <= self.cap_bytes {
            return Ok(());
        }
        loop {
            {
                // Each step of this pragma frees one page, so run it to the end.
                let mut vacuum = self.conn.prepare("PRAGMA incremental_vacuum")?;
                let mut steps = vacuum.query([])?;
                while steps.next()?.is_some() {}
            }
            if self.size_bytes()? <= self.cap_bytes || !self.delete_oldest()? {
                break;
            }
        }
        // Shrink the files on disk now rather than at the next automatic checkpoint.
        self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    /// Deletes the oldest tenth of the time span recorded (at least a minute), across all
    /// tiers. Returns false when there was nothing left to delete.
    fn delete_oldest(&mut self) -> Result<bool> {
        let (oldest, newest): (Option<i64>, Option<i64>) = self.conn.query_row(
            "SELECT MIN(ts), MAX(ts) FROM (SELECT ts FROM system UNION ALL SELECT ts FROM event)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (Some(oldest), Some(newest)) = (oldest, newest) else { return Ok(false) };
        let cut = oldest + ((newest - oldest) / 10).max(60);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut deleted = 0;
        for table in ["system", "workload", "event"] {
            deleted += tx.execute(&format!("DELETE FROM {table} WHERE ts < ?1"), [cut])?;
        }
        tx.execute(PRUNE_APPS, [])?;
        tx.commit()?;
        self.apps.clear();
        Ok(deleted > 0)
    }
}

/// Takes `<database>.lock`, which the system releases when diskMon exits, however it exits.
fn writer_lock(path: &Path) -> Result<std::fs::File> {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(PathBuf::from(name))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::InUse(path.to_path_buf())),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Averages the `from` rows of every completed `to` step not averaged yet into `to` rows.
fn average(tx: &Connection, from: Tier, to: Tier, now: i64, done_key: &str) -> Result<()> {
    let step = to.step_secs();
    let until = now - now.rem_euclid(step);
    let mut start: i64 = tx
        .query_row("SELECT value FROM meta WHERE key = ?1", [done_key], |r| r.get(0))
        .optional()?
        .unwrap_or(i64::MIN);
    // The clock was set back: average again what `from` still holds, rather than nothing
    // until the clock passes the old mark, which would leave a hole in the coarser tier.
    if start > until {
        start = until - from.keep_secs();
    }
    if until <= start {
        return Ok(());
    }
    tx.execute(
        "INSERT OR REPLACE INTO system (tier, ts, samples, total, available, pressure, stall, swap_used)
         SELECT ?1, ts / ?2 * ?2 AS step, SUM(samples), MAX(total),
                SUM(available * samples) / SUM(samples),
                SUM(pressure * samples) / SUM(samples),
                SUM(stall * samples) / SUM(CASE WHEN stall IS NULL THEN 0 ELSE samples END),
                SUM(swap_used * samples) / SUM(samples)
         FROM system WHERE tier = ?3 AND ts >= ?4 AND ts < ?5
         GROUP BY step",
        params![to.id(), step, from.id(), start, until],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO workload (tier, ts, app, samples, footprint, peak, cpu, processes)
         SELECT ?1, ts / ?2 * ?2 AS step, app, SUM(samples),
                SUM(footprint * samples) / SUM(samples), MAX(peak),
                SUM(cpu * samples) / SUM(samples),
                SUM(processes * samples) / SUM(samples)
         FROM workload WHERE tier = ?3 AND ts >= ?4 AND ts < ?5
         GROUP BY step, app",
        params![to.id(), step, from.id(), start, until],
    )?;
    tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", params![done_key, until])?;
    Ok(())
}

/// One app's row in a sample.
struct Row<'a> {
    key: &'a str,
    name: &'a str,
    category: String,
    footprint: u64,
    cpu_pct: f32,
    processes: usize,
}

/// Apps of at least 10 MB or 1% CPU, biggest first and at most 60, then the rest summed.
fn rows(sample: &Sample) -> Vec<Row<'_>> {
    let mut workloads: Vec<_> = sample.snapshot.workloads.iter().collect();
    workloads.sort_by_key(|w| Reverse(w.aggregated_metrics.phys_footprint));
    let mut rows = Vec::new();
    let mut other = Row {
        key: OTHER_KEY,
        name: OTHER_NAME,
        category: to_text(&GroupCategory::Unclassified),
        footprint: 0,
        cpu_pct: 0.0,
        processes: 0,
    };
    for w in workloads {
        let footprint = w.aggregated_metrics.phys_footprint;
        let cpu_pct = sample.workload_rates.get(&w.id).map_or(0.0, |r| r.cpu_pct);
        if (footprint >= MIN_FOOTPRINT || cpu_pct >= MIN_CPU_PCT) && rows.len() < MAX_APPS_PER_SAMPLE {
            rows.push(Row {
                key: &w.id,
                name: &w.name,
                category: to_text(&w.category),
                footprint,
                cpu_pct,
                processes: w.member_pids.len(),
            });
        } else {
            other.footprint += footprint;
            other.cpu_pct += cpu_pct;
            other.processes += w.member_pids.len();
        }
    }
    if other.processes > 0 {
        rows.push(other);
    }
    rows
}

/// The app's row id, adding the app or updating its name and category when they change.
fn app_id(
    conn: &Connection,
    apps: &mut HashMap<String, (i64, String, String)>,
    key: &str,
    name: &str,
    category: &str,
) -> Result<i64> {
    if let Some((id, n, c)) = apps.get(key) {
        if n == name && c == category {
            return Ok(*id);
        }
    }
    let id = conn
        .prepare_cached(
            "INSERT INTO app (key, name, category) VALUES (?1, ?2, ?3)
             ON CONFLICT (key) DO UPDATE SET name = excluded.name, category = excluded.category
             RETURNING id",
        )?
        .query_row(params![key, name, category], |r| r.get(0))?;
    apps.insert(key.to_owned(), (id, name.to_owned(), category.to_owned()));
    Ok(id)
}

/// An enum variant's name as serde writes it, e.g. `"DevServer"`.
fn to_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

fn from_text<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).ok()
}

#[cfg(test)]
mod tests;
