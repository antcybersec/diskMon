//! The menu bar icon (macOS) or tray icon (Windows, Linux) that keeps diskMon running, and
//! recording, after its window is closed. Its menu: Show diskMon, Pause or Resume
//! recording, Quit.
//!
//! macOS and Windows use `tray-icon`; Linux uses `ksni`, a StatusNotifierItem over D-Bus in
//! pure Rust, so no GTK is needed. The menu's handlers run outside egui, and egui runs no
//! frame while the window is hidden, so they queue viewport commands and request a repaint:
//! eframe then runs `App::logic`, which applies them, even with the window hidden.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use eframe::egui::{self, ViewportCommand};

/// What the menu acts on.
#[derive(Clone)]
pub struct Actions {
    pub ctx: egui::Context,
    pub recording_paused: Arc<AtomicBool>,
    /// Set by Quit, so the close that follows isn't turned into hiding.
    pub quitting: Arc<AtomicBool>,
}

/// Closing the window minimises it on macOS, where clicking the Dock icon brings a
/// minimised window back but not a hidden one; elsewhere closing hides it.
pub const MINIMISE_ON_CLOSE: bool = cfg!(target_os = "macos");

/// What closing the window does while the icon is there.
pub fn close_command() -> ViewportCommand {
    if MINIMISE_ON_CLOSE { ViewportCommand::Minimized(true) } else { ViewportCommand::Visible(false) }
}

impl Actions {
    fn show(&self) {
        let ctx = &self.ctx;
        ctx.send_viewport_cmd(if MINIMISE_ON_CLOSE { ViewportCommand::Minimized(false) } else { ViewportCommand::Visible(true) });
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// Returns whether recording is now paused.
    fn toggle_recording(&self) -> bool {
        !self.recording_paused.fetch_xor(true, Ordering::Relaxed)
    }

    fn quit(&self) {
        self.quitting.store(true, Ordering::Relaxed);
        self.ctx.send_viewport_cmd(ViewportCommand::Close);
        self.ctx.request_repaint();
    }
}

fn recording_label(paused: bool) -> &'static str {
    if paused { "Resume recording" } else { "Pause recording" }
}

/// The app icon, scaled down to `size` × `size` RGBA.
fn icon_rgba(size: u32) -> Vec<u8> {
    let icon = eframe::icon_data::from_png_bytes(crate::ICON_PNG).expect("bundled icon is a valid PNG");
    let image = image::RgbaImage::from_raw(icon.width, icon.height, icon.rgba).expect("icon pixels match its size");
    image::imageops::resize(&image, size, size, image::imageops::FilterType::Triangle).into_raw()
}

/// Keeps the icon in place; dropping it removes the icon.
pub struct Tray {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    _icon: tray_icon::TrayIcon,
    #[cfg(target_os = "linux")]
    _handle: ksni::blocking::Handle<platform::LinuxTray>,
}

/// Adds the icon. Must be called on the main thread once the event loop runs (macOS).
/// Fails e.g. on Linux without a StatusNotifier host; closing the window then quits.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn create(actions: Actions) -> Result<Tray, String> {
    platform::create(actions).map(|icon| Tray { _icon: icon })
}

#[cfg(target_os = "linux")]
pub fn create(actions: Actions) -> Result<Tray, String> {
    platform::create(actions).map(|handle| Tray { _handle: handle })
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn create(_actions: Actions) -> Result<Tray, String> {
    Err("no tray icon on this system".into())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod platform {
    use std::cell::RefCell;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    use super::{icon_rgba, recording_label, Actions};

    thread_local! {
        /// The Pause/Resume item. Menu items can't move between threads, and the menu
        /// handler runs on the main thread that made them, so it finds the item here.
        static RECORD_ITEM: RefCell<Option<MenuItem>> = const { RefCell::new(None) };
    }

    pub fn create(actions: Actions) -> Result<TrayIcon, String> {
        let show = MenuItem::with_id("show", "Show diskMon", true, None);
        let record = MenuItem::with_id("record", recording_label(actions.recording_paused.load(Ordering::Relaxed)), true, None);
        let quit = MenuItem::with_id("quit", "Quit diskMon", true, None);
        let menu = Menu::new();
        menu.append_items(&[&show, &PredefinedMenuItem::separator(), &record, &PredefinedMenuItem::separator(), &quit])
            .map_err(|e| e.to_string())?;

        // 18 points at 2 pixels per point in the macOS menu bar; 32 pixels in the Windows tray.
        let (size, scale) = if cfg!(target_os = "macos") { (36, 2.0) } else { (32, 1.0) };
        let icon = Icon::from_rgba_with_scale(icon_rgba(size), size, size, scale).map_err(|e| e.to_string())?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .with_tooltip("diskMon")
            .build()
            .map_err(|e| e.to_string())?;

        RECORD_ITEM.with(|item| *item.borrow_mut() = Some(record));
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if event.id == "show" {
                actions.show();
            } else if event.id == "record" {
                let paused = actions.toggle_recording();
                RECORD_ITEM.with(|item| {
                    if let Some(item) = item.borrow().as_ref() {
                        item.set_text(recording_label(paused));
                    }
                });
            } else if event.id == "quit" {
                actions.quit();
            }
        })));
        Ok(tray)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::sync::atomic::Ordering;

    use ksni::blocking::TrayMethods;
    use ksni::menu::{MenuItem, StandardItem};

    use super::{icon_rgba, recording_label, Actions};

    pub struct LinuxTray {
        actions: Actions,
        icon: ksni::Icon,
    }

    impl ksni::Tray for LinuxTray {
        fn id(&self) -> String {
            "diskmon".into()
        }

        fn title(&self) -> String {
            "diskMon".into()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }

        /// A left click shows the window.
        fn activate(&mut self, _x: i32, _y: i32) {
            self.actions.show();
        }

        // ksni rebuilds the menu after each click, so the label follows the state.
        fn menu(&self) -> Vec<MenuItem<Self>> {
            let paused = self.actions.recording_paused.load(Ordering::Relaxed);
            vec![
                StandardItem { label: "Show diskMon".into(), activate: Box::new(|t: &mut Self| t.actions.show()), ..Default::default() }
                    .into(),
                MenuItem::Separator,
                StandardItem {
                    label: recording_label(paused).into(),
                    activate: Box::new(|t: &mut Self| {
                        t.actions.toggle_recording();
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem { label: "Quit diskMon".into(), activate: Box::new(|t: &mut Self| t.actions.quit()), ..Default::default() }
                    .into(),
            ]
        }
    }

    pub fn create(actions: Actions) -> Result<ksni::blocking::Handle<LinuxTray>, String> {
        const SIZE: i32 = 32;
        // ksni wants ARGB32 in network byte order.
        let rgba = icon_rgba(SIZE as u32);
        let data = rgba.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, a]| [a, r, g, b]).collect();
        let tray = LinuxTray { actions, icon: ksni::Icon { width: SIZE, height: SIZE, data } };
        tray.spawn().map_err(|e| e.to_string())
    }
}
