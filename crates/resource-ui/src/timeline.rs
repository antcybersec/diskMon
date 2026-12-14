//! The Timeline view: the biggest apps' memory over the last hour, day or week, from the
//! recording. Queries run on a worker thread, when the range or selected app changes and
//! every 10 seconds, never per frame.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chrono::{Local, TimeZone};
use eframe::egui::{self, Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, RichText, Sense, Shape, Stroke, Vec2};
use resource_core::DiagnosticSeverity;
use resource_store::{Event, Moment, Range, Series, Store};

use crate::app::{section, stat_grid, title};
use crate::theme::{self, ACCENT, BG, BORDER, CORAL, MUTED, TEXT};

/// Apps drawn as lines.
const TOP_APPS: usize = 8;
const REFRESH: Duration = Duration::from_secs(10);

enum Request {
    Load(Range, Option<String>),
    Moment(Range, i64),
}

#[derive(Default)]
struct Loaded {
    timeline: Option<resource_store::Timeline>,
    moment: Option<Moment>,
    error: Option<String>,
}

pub struct Timeline {
    range: Range,
    /// Key of the app whose own line is shown.
    selected_app: Option<String>,
    /// Time of the row clicked for the inspector.
    moment: Option<i64>,
    loaded: Arc<Mutex<Loaded>>,
    requests: mpsc::Sender<Request>,
    /// What was last asked for and when.
    asked: Option<(Range, Option<String>, Instant)>,
}

impl Timeline {
    pub fn new(ctx: egui::Context) -> Self {
        let (requests, rx) = mpsc::channel();
        let loaded = Arc::new(Mutex::new(Loaded::default()));
        let shared = Arc::clone(&loaded);
        std::thread::Builder::new()
            .name("timeline".into())
            .spawn(move || worker(rx, shared, ctx))
            .expect("failed to start the timeline thread");
        Self { range: Range::Hour, selected_app: None, moment: None, loaded, requests, asked: None }
    }

    /// Clears the inspected moment, else the selected app. False when there was neither.
    pub fn clear(&mut self) -> bool {
        if self.moment.take().is_some() {
            self.loaded.lock().unwrap().moment = None;
            true
        } else {
            self.selected_app.take().is_some()
        }
    }

    /// Asks the worker for fresh data when the range or selected app changed, or every 10 s.
    fn refresh(&mut self) {
        let due = match &self.asked {
            Some((range, app, at)) => *range != self.range || *app != self.selected_app || at.elapsed() >= REFRESH,
            None => true,
        };
        if due {
            let _ = self.requests.send(Request::Load(self.range, self.selected_app.clone()));
            self.asked = Some((self.range, self.selected_app.clone(), Instant::now()));
        }
    }

    fn set_range(&mut self, range: Range) {
        if range != self.range {
            self.range = range;
            self.clear();
            self.loaded.lock().unwrap().timeline = None;
        }
    }

    /// The chart, its range picker and legend. `recording` says why there may be no new rows.
    pub fn show(&mut self, ui: &mut egui::Ui, recording: Option<&str>) {
        self.refresh();
        // Keep refreshing while shown; the worker does the work.
        ui.ctx().request_repaint_after(REFRESH);

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            egui::Frame::new().fill(theme::PANEL).corner_radius(6).inner_margin(3).show(ui, |ui| {
                ui.horizontal(|ui| {
                    for range in Range::ALL {
                        if ui.selectable_label(self.range == range, range_label(range)).clicked() {
                            self.set_range(range);
                        }
                    }
                });
            });
            ui.label(RichText::new(resolution(range_step(self.range))).color(MUTED).small());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(state) = recording {
                    ui.label(RichText::new(state).color(theme::AMBER).small());
                }
            });
        });
        ui.add_space(6.0);

        let loaded = Arc::clone(&self.loaded);
        let loaded = loaded.lock().unwrap();
        // A load already under way when the range changed may arrive after the change.
        let current = loaded.timeline.as_ref().filter(|t| t.range == self.range);
        let message = match (current, &loaded.error) {
            (_, Some(error)) => Some(format!("Couldn't read the recording: {error}")),
            (None, None) => Some("Reading the recording…".to_string()),
            (Some(t), None) if t.system.is_empty() => Some(match self.range {
                Range::Hour => "Nothing recorded in the last hour yet.".to_string(),
                r => format!(
                    "Nothing recorded in the last {} yet. These are {}, written once each has passed.",
                    range_label(r),
                    resolution(range_step(r))
                ),
            }),
            _ => None,
        };
        if let Some(message) = message {
            ui.centered_and_justified(|ui| ui.label(RichText::new(message).color(MUTED)));
            return;
        }
        let Some(timeline) = current else { return };

        let colors = line_colors(&timeline.apps);
        let legend_height = 52.0;
        let size = Vec2::new(ui.available_width(), (ui.available_height() - legend_height).max(120.0));
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let chart = Chart::new(rect, timeline, self.selected_app.as_deref());
        chart.draw(ui.painter(), &colors, self.moment);

        if let Some(pointer) = response.hover_pos() {
            if let Some(ts) = chart.nearest(pointer.x) {
                ui.painter().vline(chart.x(ts), chart.plot.y_range(), Stroke::new(1.0, MUTED.gamma_multiply(0.6)));
                let near = chart.events_near(pointer.x);
                response.clone().on_hover_ui_at_pointer(|ui| hover(ui, timeline, &colors, ts, &near));
            }
        }
        if response.clicked() {
            if let Some(ts) = response.interact_pointer_pos().and_then(|p| chart.nearest(p.x)) {
                self.moment = Some(ts);
                let _ = self.requests.send(Request::Moment(self.range, ts));
            }
        }

        // Legend: click an app to show its own line.
        let mut clicked = None;
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            for (series, color) in timeline.apps.iter().zip(&colors) {
                let selected = self.selected_app.as_deref() == Some(series.app.key.as_str());
                let text = format!("{}  {}", series.app.name, theme::bytes(series.app.avg_footprint));
                let label = RichText::new(text).small().color(if selected { TEXT } else { MUTED });
                let resp = ui
                    .horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter().rect_filled(dot, CornerRadius::same(2), *color);
                        ui.add(egui::Label::new(label).sense(Sense::click()))
                    })
                    .inner;
                let hint = format!("Average {}, peak {}. Click to show only this app.", theme::bytes(series.app.avg_footprint), theme::bytes(series.app.peak_footprint));
                if resp.on_hover_text(hint).clicked() {
                    clicked = Some(series.app.key.clone());
                }
                ui.add_space(8.0);
            }
        });
        drop(loaded);
        if let Some(key) = clicked {
            self.select_app(key);
        }
    }

    fn select_app(&mut self, key: String) {
        self.selected_app = if self.selected_app.as_ref() == Some(&key) { None } else { Some(key) };
    }

    /// The inspector: the clicked moment's apps and the alerts around it, and the selected app.
    pub fn side_panel(&mut self, ui: &mut egui::Ui) {
        let loaded = Arc::clone(&self.loaded);
        let loaded = loaded.lock().unwrap();
        let mut clicked = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 14.0);
            if let Some(series) = self
                .selected_app
                .as_ref()
                .and_then(|key| loaded.timeline.as_ref().filter(|t| t.range == self.range)?.apps.iter().find(|s| &s.app.key == key))
            {
                section(ui, "APP");
                title(ui, &series.app.name, theme::category_color(&series.app.category));
                ui.label(RichText::new(theme::category_name(&series.app.category)).color(MUTED).small());
                ui.add_space(6.0);
                stat_grid(ui, "timeline_app", &[
                    ("AVERAGE", theme::bytes(series.app.avg_footprint)),
                    ("PEAK", theme::bytes(series.app.peak_footprint)),
                    ("CPU", format!("{:.1}%", series.app.avg_cpu_pct)),
                    ("RUNNING", format!("{} samples", series.app.samples)),
                ]);
                ui.label(RichText::new(format!("Over the last {}. Click its name again or press Esc to show all.", range_label(self.range))).color(MUTED).small());
                ui.add_space(14.0);
            }

            section(ui, "MOMENT");
            let Some(moment) = loaded.moment.as_ref().filter(|m| Some(m.ts) == self.moment) else {
                let text = if self.moment.is_some() { "Reading…" } else { "Click the chart to see that moment's apps and the alerts around it." };
                ui.label(RichText::new(text).color(MUTED));
                return;
            };
            title(ui, &time_label(moment.ts, "%a %e %b, %H:%M:%S"), ACCENT);
            if let Some(s) = &moment.system {
                ui.add_space(4.0);
                stat_grid(ui, "timeline_moment", &[
                    ("AVAILABLE", theme::bytes(s.available)),
                    ("PRESSURE", format!("{:.0}%", s.pressure_pct)),
                    ("SWAP USED", theme::bytes(s.swap_used)),
                    ("STALLED", s.stall_pct.map_or("—".to_string(), |v| format!("{v:.1}%"))),
                ]);
            }
            ui.add_space(10.0);
            section(ui, "TOP APPS");
            for app in moment.apps.iter().take(12) {
                let color = theme::category_color(&app.category);
                let resp = egui::Frame::new()
                    .inner_margin(egui::Margin { left: 10, right: 4, top: 3, bottom: 3 })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&app.name).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new(theme::bytes(app.footprint)).monospace());
                            });
                        });
                        ui.label(RichText::new(format!("{:.1}% CPU · {:.0} processes", app.cpu_pct, app.processes)).color(MUTED).small());
                    })
                    .response;
                ui.painter().line_segment(
                    [resp.rect.left_top() + Vec2::new(0.0, 3.0), resp.rect.left_bottom() - Vec2::new(0.0, 3.0)],
                    Stroke::new(2.0, color),
                );
                if app.key != resource_store::OTHER_KEY && resp.interact(Sense::click()).on_hover_text("Show this app's line").clicked() {
                    clicked = Some(app.key.clone());
                }
            }

            ui.add_space(10.0);
            section(ui, "ALERTS AROUND THEN");
            if moment.events.is_empty() {
                ui.label(RichText::new("None.").color(MUTED));
            }
            for e in &moment.events {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(time_label(e.ts, "%H:%M")).color(MUTED).small().monospace());
                    ui.label(RichText::new(&e.title).color(severity_color(&e.severity)));
                });
            }
        });
        drop(loaded);
        if let Some(key) = clicked {
            self.selected_app = Some(key);
        }
    }
}

/// Answers requests, newest of each kind first, on its own read-only connection.
fn worker(rx: mpsc::Receiver<Request>, loaded: Arc<Mutex<Loaded>>, ctx: egui::Context) {
    let mut store: Option<Store> = None;
    while let Ok(first) = rx.recv() {
        let (mut load, mut moment) = (None, None);
        for request in std::iter::once(first).chain(rx.try_iter()) {
            match request {
                Request::Load(range, app) => load = Some((range, app)),
                Request::Moment(range, ts) => moment = Some((range, ts)),
            }
        }
        // Opened on first use and retried until diskMon has recorded something.
        if store.is_none() {
            match resource_store::default_path().and_then(|path| Store::open_read_only(&path)) {
                Ok(opened) => store = Some(opened),
                Err(e) => {
                    loaded.lock().unwrap().error = Some(e.to_string());
                    ctx.request_repaint();
                    continue;
                }
            }
        }
        let Some(db) = store.as_ref() else { continue };
        let now = resource_store::unix(SystemTime::now());
        let timeline = load.map(|(range, app)| db.timeline(range, now, TOP_APPS, app.as_deref()));
        let moment = moment.map(|(range, ts)| db.moment(range, ts));

        let mut l = loaded.lock().unwrap();
        l.error = None;
        match timeline {
            Some(Ok(t)) => l.timeline = Some(t),
            Some(Err(e)) => l.error = Some(e.to_string()),
            None => {}
        }
        match moment {
            Some(Ok(m)) => l.moment = Some(m),
            Some(Err(e)) => l.error = Some(e.to_string()),
            None => {}
        }
        drop(l);
        ctx.request_repaint();
    }
}

/// Maps times and bytes to the plot area.
struct Chart<'a> {
    plot: egui::Rect,
    timeline: &'a resource_store::Timeline,
    selected: Option<&'a str>,
    /// Bytes between gridlines, and the top of the scale.
    step: u64,
    max: u64,
}

impl<'a> Chart<'a> {
    fn new(rect: egui::Rect, timeline: &'a resource_store::Timeline, selected: Option<&'a str>) -> Self {
        // Room for byte labels on the left, times below and alert markers above.
        let plot = egui::Rect::from_min_max(rect.min + Vec2::new(64.0, 14.0), rect.max - Vec2::new(8.0, 20.0));
        let shown = |s: &&Series| selected.is_none_or(|key| s.app.key == key);
        let peak = timeline.apps.iter().filter(shown).flat_map(|s| s.points.iter().map(|p| p.1)).max().unwrap_or(0);
        let (step, max) = scale(peak);
        Self { plot, timeline, selected, step, max }
    }

    fn x(&self, ts: i64) -> f32 {
        let span = (self.timeline.to - self.timeline.from).max(1) as f32;
        self.plot.left() + (ts - self.timeline.from) as f32 / span * self.plot.width()
    }

    fn y(&self, bytes: u64) -> f32 {
        self.plot.bottom() - bytes as f32 / self.max as f32 * self.plot.height()
    }

    /// The recorded time closest to `x`.
    fn nearest(&self, x: f32) -> Option<i64> {
        self.timeline.system.iter().map(|p| p.ts).min_by(|a, b| (self.x(*a) - x).abs().total_cmp(&(self.x(*b) - x).abs()))
    }

    /// Alert events whose markers are within a few pixels of `x`.
    fn events_near(&self, x: f32) -> Vec<&'a Event> {
        self.timeline.events.iter().filter(|e| (self.x(e.ts) - x).abs() <= 4.0).collect()
    }

    fn draw(&self, painter: &egui::Painter, colors: &[Color32], moment: Option<i64>) {
        let font = FontId::monospace(10.0);
        // Byte gridlines.
        for i in 0..=self.max / self.step {
            let bytes = i * self.step;
            let y = self.y(bytes);
            painter.hline(self.plot.x_range(), y, Stroke::new(1.0, if i == 0 { BORDER } else { BORDER.gamma_multiply(0.5) }));
            painter.text(Pos2::new(self.plot.left() - 8.0, y), Align2::RIGHT_CENTER, theme::bytes(bytes), font.clone(), MUTED);
        }
        // Time labels.
        let format = if self.timeline.range == Range::Week { "%a %H:%M" } else { "%H:%M" };
        for i in 0..=5 {
            let ts = self.timeline.from + (self.timeline.to - self.timeline.from) * i / 5;
            let align = match i {
                0 => Align2::LEFT_TOP,
                5 => Align2::RIGHT_TOP,
                _ => Align2::CENTER_TOP,
            };
            painter.text(Pos2::new(self.x(ts), self.plot.bottom() + 5.0), align, time_label(ts, format), font.clone(), MUTED);
        }
        // Alerts: a marker above the plot and a faint line through it.
        for e in &self.timeline.events {
            let (x, color) = (self.x(e.ts), severity_color(&e.severity));
            painter.vline(x, self.plot.y_range(), Stroke::new(1.0, color.gamma_multiply(0.25)));
            let top = self.plot.top() - 2.0;
            painter.add(Shape::convex_polygon(
                vec![Pos2::new(x - 4.0, top - 7.0), Pos2::new(x + 4.0, top - 7.0), Pos2::new(x, top)],
                color,
                Stroke::NONE,
            ));
        }
        if let Some(ts) = moment {
            painter.vline(self.x(ts), self.plot.y_range(), Stroke::new(1.5, ACCENT));
        }
        // App lines, broken where the app wasn't recorded (not running, small or paused).
        let gap = range_step(self.timeline.range) * 3;
        for (series, color) in self.timeline.apps.iter().zip(colors).rev() {
            let (width, color) = match self.selected {
                Some(key) if key == series.app.key => (2.5, *color),
                Some(_) => (1.0, color.gamma_multiply(0.2)),
                None => (1.5, *color),
            };
            let mut run: Vec<Pos2> = Vec::new();
            let mut last_ts = None;
            for &(ts, bytes) in &series.points {
                if last_ts.is_some_and(|last| ts - last > gap) {
                    flush(painter, &mut run, width, color);
                }
                run.push(Pos2::new(self.x(ts), self.y(bytes)));
                last_ts = Some(ts);
            }
            flush(painter, &mut run, width, color);
        }
    }
}

/// Draws a run of points as a line, or a dot if it's a single point.
fn flush(painter: &egui::Painter, run: &mut Vec<Pos2>, width: f32, color: Color32) {
    match run.len() {
        0 => {}
        1 => {
            painter.circle_filled(run[0], width, color);
        }
        _ => {
            painter.add(Shape::line(std::mem::take(run), Stroke::new(width, color)));
        }
    }
    run.clear();
}

fn hover(ui: &mut egui::Ui, timeline: &resource_store::Timeline, colors: &[Color32], ts: i64, events: &[&Event]) {
    ui.label(RichText::new(time_label(ts, "%a %e %b, %H:%M:%S")).strong());
    if let Some(p) = timeline.system.iter().find(|p| p.ts == ts) {
        ui.label(RichText::new(format!("{} available · {:.0}% pressure", theme::bytes(p.available), p.pressure_pct)).color(MUTED).small());
    }
    for (series, color) in timeline.apps.iter().zip(colors) {
        let Ok(i) = series.points.binary_search_by_key(&ts, |p| p.0) else { continue };
        ui.horizontal(|ui| {
            ui.colored_label(*color, "■");
            ui.label(RichText::new(&series.app.name).small());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(theme::bytes(series.points[i].1)).small().monospace());
            });
        });
    }
    for e in events {
        ui.label(RichText::new(format!("{}  {}", time_label(e.ts, "%H:%M:%S"), e.title)).color(severity_color(&e.severity)).small());
    }
    ui.label(RichText::new("Click for this moment's apps and alerts").color(MUTED).small());
}

/// The category colour; later apps of the same category get lighter, then darker shades.
fn line_colors(apps: &[Series]) -> Vec<Color32> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    apps.iter()
        .map(|s| {
            let base = theme::category_color(&s.app.category);
            let n = seen.entry(theme::category_name(&s.app.category)).or_default();
            *n += 1;
            match *n - 1 {
                0 => base,
                1 => theme::mix(base, TEXT, 0.45),
                2 => theme::mix(base, BG, 0.45),
                k => theme::mix(base, TEXT, (0.2 * k as f32).min(0.8)),
            }
        })
        .collect()
}

fn severity_color(severity: &DiagnosticSeverity) -> Color32 {
    match severity {
        DiagnosticSeverity::Critical => CORAL,
        DiagnosticSeverity::Warning => theme::AMBER,
        DiagnosticSeverity::Info => MUTED,
    }
}

fn range_label(range: Range) -> &'static str {
    match range {
        Range::Hour => "1 h",
        Range::Day => "24 h",
        Range::Week => "7 d",
    }
}

fn range_step(range: Range) -> i64 {
    range.tier().step_secs()
}

fn resolution(step: i64) -> String {
    if step < 60 { format!("{step}-second samples") } else { format!("{}-minute averages", step / 60) }
}

fn time_label(ts: i64, format: &str) -> String {
    Local.timestamp_opt(ts, 0).single().map(|t| t.format(format).to_string()).unwrap_or_default()
}

/// The gridline step and the top of the scale for values up to `peak`. Steps are powers
/// of two from 1 MB, so labels come out round in MB and GB, and 3 to 5 of them cover `peak`.
fn scale(peak: u64) -> (u64, u64) {
    let step = peak.div_ceil(5).max(1024 * 1024).next_power_of_two();
    (step, peak.div_ceil(step).max(1) * step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_have_round_steps() {
        const MB: u64 = 1024 * 1024;
        assert_eq!(scale(0), (MB, MB));
        assert_eq!(scale(3 * MB), (MB, 3 * MB));
        assert_eq!(scale(1100 * MB), (256 * MB, 1280 * MB));
        assert_eq!(scale(2048 * MB), (512 * MB, 2048 * MB));
        assert_eq!(scale(2049 * MB), (512 * MB, 2560 * MB));
    }
}
