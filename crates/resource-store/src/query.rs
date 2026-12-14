//! Reading the recording back, for the app's timeline and `resource-cli history`.

use std::cmp::Reverse;

use resource_core::{DiagnosticSeverity, GroupCategory};
use rusqlite::{params, Row};

use crate::{from_text, Range, Result, Store, OTHER_KEY};

/// One app over a range.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSummary {
    pub key: String,
    pub name: String,
    pub category: GroupCategory,
    /// Average over the samples the app was stored in.
    pub avg_footprint: u64,
    pub peak_footprint: u64,
    pub avg_cpu_pct: f32,
    /// How many samples the app was stored in.
    pub samples: u64,
    id: i64,
}

impl AppSummary {
    /// Memory × time, for ranking: an app that was big for an hour outranks one that was
    /// as big for a minute.
    fn weight(&self) -> u64 {
        self.avg_footprint.saturating_mul(self.samples)
    }
}

/// System memory at one row's time.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemPoint {
    pub ts: i64,
    /// How many samples the row stands for.
    pub samples: u64,
    pub total: u64,
    pub available: u64,
    pub pressure_pct: f32,
    pub stall_pct: Option<f32>,
    pub swap_used: u64,
}

/// An alert as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub ts: i64,
    pub severity: DiagnosticSeverity,
    pub title: String,
    pub workload_key: Option<String>,
}

/// An app's memory over a range: (time, average footprint) per row.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub app: AppSummary,
    pub points: Vec<(i64, u64)>,
}

/// What the timeline draws for one range.
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub range: Range,
    pub from: i64,
    pub to: i64,
    pub system: Vec<SystemPoint>,
    /// The biggest apps, biggest first, plus the selected app if it isn't among them.
    pub apps: Vec<Series>,
    pub events: Vec<Event>,
}

/// One app at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct MomentApp {
    pub key: String,
    pub name: String,
    pub category: GroupCategory,
    pub footprint: u64,
    pub peak_footprint: u64,
    pub cpu_pct: f32,
    pub processes: f32,
}

/// Everything stored for one row's time, and the alerts around it.
#[derive(Debug, Clone, PartialEq)]
pub struct Moment {
    pub ts: i64,
    pub system: Option<SystemPoint>,
    /// Biggest first; "Other apps" included.
    pub apps: Vec<MomentApp>,
    pub events: Vec<Event>,
}

const SYSTEM_COLUMNS: &str = "ts, samples, total, available, pressure, stall, swap_used";

fn system_point(r: &Row<'_>) -> rusqlite::Result<SystemPoint> {
    Ok(SystemPoint {
        ts: r.get(0)?,
        samples: r.get::<_, i64>(1)? as u64,
        total: r.get::<_, i64>(2)? as u64,
        available: r.get::<_, i64>(3)? as u64,
        pressure_pct: r.get::<_, f64>(4)? as f32,
        stall_pct: r.get::<_, Option<f64>>(5)?.map(|v| v as f32),
        swap_used: r.get::<_, i64>(6)? as u64,
    })
}

fn category(text: String) -> GroupCategory {
    from_text(&text).unwrap_or(GroupCategory::Unclassified)
}

impl Store {
    /// Every app stored in the `range` that ends at `now`, biggest first by memory × time.
    /// The "Other apps" row is left out.
    pub fn top_apps(&self, range: Range, now: i64) -> Result<Vec<AppSummary>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.id, a.key, a.name, a.category, SUM(w.samples),
                    SUM(w.footprint * w.samples) / SUM(w.samples), MAX(w.peak),
                    SUM(w.cpu * w.samples) / SUM(w.samples)
             FROM workload w JOIN app a ON a.id = w.app
             WHERE w.tier = ?1 AND w.ts >= ?2 AND w.ts <= ?3 AND a.key != ?4
             GROUP BY a.id",
        )?;
        let mut apps = stmt
            .query_map(params![range.tier().id(), now - range.secs(), now, OTHER_KEY], |r| {
                Ok(AppSummary {
                    id: r.get(0)?,
                    key: r.get(1)?,
                    name: r.get(2)?,
                    category: category(r.get(3)?),
                    samples: r.get::<_, i64>(4)? as u64,
                    avg_footprint: r.get::<_, i64>(5)? as u64,
                    peak_footprint: r.get::<_, i64>(6)? as u64,
                    avg_cpu_pct: r.get::<_, f64>(7)? as f32,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        apps.sort_by_key(|a| Reverse(a.weight()));
        Ok(apps)
    }

    /// System memory rows in the `range` that ends at `now`, oldest first.
    pub fn system_series(&self, range: Range, now: i64) -> Result<Vec<SystemPoint>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SYSTEM_COLUMNS} FROM system WHERE tier = ?1 AND ts >= ?2 AND ts <= ?3 ORDER BY ts"
        ))?;
        let points = stmt
            .query_map(params![range.tier().id(), now - range.secs(), now], system_point)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(points)
    }

    /// Alert events from `from` to `to` (Unix seconds), oldest first.
    pub fn events(&self, from: i64, to: i64) -> Result<Vec<Event>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT ts, severity, title, workload_key FROM event WHERE ts >= ?1 AND ts <= ?2 ORDER BY ts")?;
        let events = stmt
            .query_map(params![from, to], |r| {
                Ok(Event {
                    ts: r.get(0)?,
                    severity: from_text(&r.get::<_, String>(1)?).unwrap_or(DiagnosticSeverity::Info),
                    title: r.get(2)?,
                    workload_key: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(events)
    }

    /// The `top` biggest apps' memory over the `range` ending at `now`, plus `selected`
    /// (an app key) if it isn't among them, with system memory and alert events.
    pub fn timeline(&self, range: Range, now: i64, top: usize, selected: Option<&str>) -> Result<Timeline> {
        let all = self.top_apps(range, now)?;
        let mut picked: Vec<AppSummary> = all.iter().take(top).cloned().collect();
        if let Some(app) = selected.and_then(|key| all.iter().skip(top).find(|a| a.key == key)) {
            picked.push(app.clone());
        }

        let ids = serde_json::to_string(&picked.iter().map(|a| a.id).collect::<Vec<_>>()).unwrap_or_default();
        let mut stmt = self.conn.prepare_cached(
            "SELECT app, ts, footprint FROM workload
             WHERE tier = ?1 AND ts >= ?2 AND ts <= ?3 AND app IN (SELECT value FROM json_each(?4))
             ORDER BY ts",
        )?;
        let mut apps: Vec<Series> = picked.into_iter().map(|app| Series { app, points: Vec::new() }).collect();
        let mut rows = stmt.query(params![range.tier().id(), now - range.secs(), now, ids])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            if let Some(series) = apps.iter_mut().find(|s| s.app.id == id) {
                series.points.push((r.get(1)?, r.get::<_, i64>(2)? as u64));
            }
        }

        Ok(Timeline {
            range,
            from: now - range.secs(),
            to: now,
            system: self.system_series(range, now)?,
            apps,
            events: self.events(now - range.secs(), now)?,
        })
    }

    /// Everything stored at `ts` in the `range`'s tier, and the alerts around it: within
    /// a 48th of the range, and at least 2 minutes.
    pub fn moment(&self, range: Range, ts: i64) -> Result<Moment> {
        let tier = range.tier().id();
        let system = self
            .conn
            .prepare_cached(&format!("SELECT {SYSTEM_COLUMNS} FROM system WHERE tier = ?1 AND ts = ?2"))?
            .query_map(params![tier, ts], system_point)?
            .next()
            .transpose()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.key, a.name, a.category, w.footprint, w.peak, w.cpu, w.processes
             FROM workload w JOIN app a ON a.id = w.app
             WHERE w.tier = ?1 AND w.ts = ?2
             ORDER BY w.footprint DESC",
        )?;
        let apps = stmt
            .query_map(params![tier, ts], |r| {
                Ok(MomentApp {
                    key: r.get(0)?,
                    name: r.get(1)?,
                    category: category(r.get(2)?),
                    footprint: r.get::<_, i64>(3)? as u64,
                    peak_footprint: r.get::<_, i64>(4)? as u64,
                    cpu_pct: r.get::<_, f64>(5)? as f32,
                    processes: r.get::<_, f64>(6)? as f32,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let near = (range.secs() / 48).max(120);
        Ok(Moment { ts, system, apps, events: self.events(ts - near, ts + near)? })
    }
}
