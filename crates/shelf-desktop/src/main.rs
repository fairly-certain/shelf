//! Shelf desktop application — native Anomaly Rune bottom-edge translucent clipboard shelf for
//! macOS (and future Linux).
//!
//! Render headless fixture scenes without touching the live store or OS clipboard:
//!   `cargo run -p shelf-desktop -- --list-scenes`
//!   `cargo run -p shelf-desktop -- --snap /tmp/shelf-default-dark.png --scene default --theme dark`

#![forbid(unsafe_code)]

mod aim;
mod away;
mod capture;
mod desktop;
mod filters;
mod fixtures;
mod list;
mod menu;
mod model;
mod notice;
mod pictures;
mod press;
mod qr;
mod sense_client;
mod site_icons;
mod state;
mod sync_bridge;
#[cfg(test)]
mod tests;
mod theme;
mod time;
mod timings;
#[cfg(debug_assertions)]
mod turns;
mod ui;
mod worker;

use std::sync::Arc;
use std::time::Duration;

use rune::{
    App, AppSpec, GpuBudget, KeyboardDispatch, PointerDispatch, WindowBackdrop, WindowOptions,
};
use shelf_core::SystemClock;
use shelf_protocol::DeviceId;
use shelf_store::default_data_dir;

use crate::site_icons::Net;
use crate::state::ShelfState;
use crate::theme::{DEFAULT_WIDTH, PANEL_RADIUS, SHELF_HEIGHT, STACK_HEIGHT, STACK_WIDTH};
use crate::worker::ShelfWorker;

fn requested_headless_scene() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--scene" {
            return args.next();
        }
        if let Some(value) = arg.strip_prefix("--scene=") {
            return Some(value.to_owned());
        }
    }
    None
}

fn spec() -> AppSpec<ShelfState> {
    let mut spec = AppSpec::new(
        "Shelf",
        (DEFAULT_WIDTH, SHELF_HEIGHT),
        ShelfState::default,
        ui::view,
    );
    spec.setup = Some(ShelfState::setup);
    spec.poll = Some(ShelfState::poll);
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;
    spec.scenes = fixtures::SCENES;
    spec
}

/// The app with everything that decides how it behaves. Headless runs use exactly this, so a
/// script can press keys and be believed.
fn app(spec: AppSpec<ShelfState>) -> App<ShelfState> {
    App::new(spec)
        .on_open_args(|s: &mut ShelfState, launch, tx| {
            // A second launch lands here instead of running: show the shelf, as the first would.
            if !s.is_open() && !launch.args.iter().any(|arg| arg == "--hidden") {
                s.toggle_shelf(None, tx);
            }
        })
        .on_clipboard_change(|s: &mut ShelfState, _tx| s.on_clipboard_change())
        .on_key_capture(ShelfState::handle_key_capture)
        .on_modifiers(ui::on_modifiers)
        .on_popup_menu(ShelfState::draw_menu)
        .on_focus(ShelfState::handle_focus_change)
        .on_rest(|s: &mut ShelfState, _tx| {
            s.save_timings();
            // Skip synchronous `malloc_zone_pressure_relief` on quick hides; `evict_idle_caches`
            // reclaims heap and SQLite pages once hidden for 9 s.
            s.trim_memory(false)
        })
        .on_frame_drawn(|rt| rt.state.on_drawn())
        .on_active_trim(|s: &mut ShelfState, _tx| {
            let keep = s.trim_memory(false);
            shelf_platform::memory::release_unused_heap();
            keep
        })
        .on_memory_warning(|s: &mut ShelfState, _tx| {
            let keep = s.trim_memory(true);
            shelf_platform::memory::release_unused_heap();
            keep
        })
        .on_close(|s: &mut ShelfState, _tx| s.shut_down())
        .on_quit(|s: &mut ShelfState, _tx| s.shut_down())
}

/// Holds `data_dir` for this app until the file is dropped or the process dies. Fails only while
/// another app holds it: not being able to tell is no reason to keep no copies at all.
#[cfg(any(target_os = "macos", test))]
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): an empty file that is only ever locked"
)]
fn only_app(data_dir: &std::path::Path) -> Result<Option<std::fs::File>, AlreadyRunning> {
    drop(std::fs::create_dir_all(data_dir));
    let file = std::fs::File::create(data_dir.join("app.lock")).ok();
    match file.as_ref().map(std::fs::File::try_lock) {
        Some(Err(std::fs::TryLockError::WouldBlock)) => Err(AlreadyRunning),
        _ => Ok(file),
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
struct AlreadyRunning;

fn main() {
    shelf_platform::run_helper_if_requested();
    #[cfg(target_os = "linux")]
    shelf_platform::linux::begin();
    rune::set_app_id("dev.fairlycertain.shelf");

    let mut spec = spec();
    if rune::is_headless() {
        if requested_headless_scene()
            .as_deref()
            .is_some_and(|s| s.starts_with("stack"))
        {
            spec.size = (STACK_WIDTH, STACK_HEIGHT);
        }
        // The system draws menus outside the window, where a snapshot cannot see them.
        app(spec).in_window_popup_menus(true).run();
        return;
    }
    #[cfg(target_os = "linux")]
    if !shelf_platform::linux::app::become_the_app(rune::single_instance) {
        return;
    }

    // Launch Services only knows of one copy of the app at a time, and there may be two on the disk.
    #[cfg(target_os = "macos")]
    let Ok(_held) = only_app(&default_data_dir()) else {
        eprintln!("shelf-desktop: Shelf is already running");
        return;
    };

    let start_hidden = std::env::args().any(|a| a == "--hidden");
    let width = state::active_bounds(SHELF_HEIGHT).map_or(DEFAULT_WIDTH, |b| b.width);
    spec.size = (width, SHELF_HEIGHT);

    // Matches Rune's LAUNCHER_PANEL_COLLECTION_BEHAVIOR (MoveToActiveSpace | Stationary |
    // IgnoresCycle | FullScreenAuxiliary | CanJoinAllApplications) while keeping `launcher = false`
    // so Rune shrinks CAMetalLayer.drawableSize to 1x1 on hide (reclaiming ~14.7 MB IOSurface),
    // runs `rest_unseen()` on hide, and skips hidden background redraws while closed.
    const LAUNCHER_PANEL_COLLECTION_BEHAVIOR: usize = 0x40152;
    let opts = WindowOptions::default()
        .visible(!start_hidden)
        .borderless(true)
        .transparent(true)
        .resizable(false)
        .min_size((0.0, 0.0))
        .always_on_top(true)
        .linux(|l| l.skip_taskbar(true))
        .macos(|m| {
            m.nonactivating_panel(true)
                .collection_behavior(LAUNCHER_PANEL_COLLECTION_BEHAVIOR)
                .level(3)
                .corner_radius(PANEL_RADIUS)
                .shadow(true)
                .accepts_first_mouse(true)
        });

    let app = app(spec)
        .accessory()
        .keep_running()
        .window_options(opts)
        .window_backdrop(if cfg!(target_os = "linux") {
            WindowBackdrop::Blur
        } else {
            WindowBackdrop::None
        })
        .keyboard_dispatch(KeyboardDispatch::Immediate)
        .pointer_dispatch(PointerDispatch::Immediate)
        // Strict 16 MiB GPU image ceiling (12 MiB resident + 4 MiB volatile) for low RSS.
        .image_gpu_budget(Some(GpuBudget {
            resident: 12 * 1024 * 1024,
            volatile: 4 * 1024 * 1024,
        }))
        .rest_after(Duration::from_secs(5));

    // On GNOME the installer gives the keys to `shelf toggle` instead. GNOME's shortcut portal
    // does not say that a key came up when its modifiers came up first, and when it does say so it
    // keeps that from the window, where the shortcut's own letter then types itself without end.
    #[cfg(target_os = "linux")]
    let registers_shortcut = !shelf_platform::linux::is_gnome();
    #[cfg(not(target_os = "linux"))]
    let registers_shortcut = true;
    let app = if registers_shortcut {
        // Rune passes on one press however long the key is held.
        app.global_shortcut_hold_named(
            if cfg!(target_os = "macos") {
                "cmd+shift+b"
            } else {
                "ctrl+shift+b"
            },
            "toggle-shelf",
            "Toggle Shelf clipboard history",
            |s: &mut ShelfState, event, tx| {
                if event.phase == rune::ShortcutPhase::Pressed {
                    let token = tx.activation_token().map(str::to_owned);
                    s.toggle_shelf(token, tx);
                }
            },
        )
    } else {
        app
    };

    #[cfg(not(debug_assertions))]
    let app = app.args([]);
    #[cfg(debug_assertions)]
    let app = turns::report_slow_ones(app);

    let handle = app.handle();
    let displays = handle.clone();
    let app = app.on_displays(move |_, _| {
        displays.update(|s: &mut ShelfState, _tx| s.on_displays_changed());
    });
    let data_dir = default_data_dir();
    let device_id = shelf_sync::device_id_for_data_dir(&data_dir).unwrap_or_else(|_| {
        DeviceId::new(if cfg!(target_os = "macos") {
            "local:mac"
        } else {
            "local:linux"
        })
    });
    let worker = ShelfWorker::spawn(data_dir, device_id, Arc::new(SystemClock), Net::real())
        .unwrap_or_else(|e| panic!("failed to spawn shelf-worker: {e}"));

    app.init(move || ShelfState::live(worker, handle, !start_hidden))
        .run();
}
