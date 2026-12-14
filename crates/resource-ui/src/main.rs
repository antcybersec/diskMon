// Hide the console window that would otherwise open next to the app on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod sampler;
mod theme;
mod timeline;
mod tray;
mod treemap;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// The app icon: the window's, the tray's and the packages'.
pub const ICON_PNG: &[u8] = include_bytes!("../../../packaging/diskmon.png");

fn main() -> eframe::Result {
    let telemetry = Arc::new(Mutex::new(sampler::Telemetry::default()));
    let paused = Arc::new(AtomicBool::new(false));
    let recording_paused = Arc::new(AtomicBool::new(false));

    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("diskMon")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 560.0])
            .with_icon(
                eframe::icon_data::from_png_bytes(ICON_PNG).expect("bundled icon is a valid PNG"),
            ),
        ..Default::default()
    };
    // OpenGL works on far more Linux machines (VMs, older GPUs) than Vulkan.
    #[cfg(target_os = "linux")]
    {
        options.renderer = eframe::Renderer::Glow;
    }

    eframe::run_native(
        "diskMon",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            sampler::spawn(Arc::clone(&telemetry), Arc::clone(&paused), Arc::clone(&recording_paused), move || {
                ctx.request_repaint()
            });
            Ok(Box::new(app::DiskMonApp::new(cc, telemetry, paused, recording_paused)))
        }),
    )
}
