//! Shelf desktop application — native Anomaly Rune bottom-edge translucent clipboard shelf for
//! macOS (and future Linux).
//!
//! Render headless fixture scenes without touching the live store or OS clipboard:
//!   `cargo run -p shelf-desktop -- --list-scenes`
//!   `cargo run -p shelf-desktop -- --snap /tmp/shelf-default-dark.png --scene default --theme dark`

#![forbid(unsafe_code)]

mod away;
mod capture;
mod desktop;
mod fixtures;
mod list;
mod menu;
mod model;
mod notice;
mod pictures;
mod press;
mod state;
mod sync_bridge;
#[cfg(test)]
mod tests;
mod theme;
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

use crate::state::{MIN_WIDTH, ShelfState};
use crate::theme::{DEFAULT_WIDTH, PANEL_RADIUS, SHELF_HEIGHT};
use crate::worker::ShelfWorker;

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
        .on_modifiers(ShelfState::handle_modifiers)
        .on_key_up_capture(ShelfState::handle_key_up)
        .on_popup_menu(ShelfState::draw_menu)
        .on_focus(ShelfState::handle_focus_change)
        .on_rest(|s: &mut ShelfState, _tx| s.trim_memory(false))
        .on_active_trim(|s: &mut ShelfState, _tx| s.trim_memory(false))
        .on_memory_warning(|s: &mut ShelfState, _tx| s.trim_memory(true))
        .on_close(|s: &mut ShelfState, _tx| s.shut_down())
        .on_quit(|s: &mut ShelfState, _tx| s.shut_down())
}

fn main() {
    shelf_platform::run_helper_if_requested();
    #[cfg(target_os = "linux")]
    shelf_platform::linux::begin();
    rune::set_app_id("dev.fairlycertain.shelf");

    let mut spec = spec();
    if rune::is_headless() {
        // The system draws menus outside the window, where a snapshot cannot see them.
        app(spec).in_window_popup_menus(true).run();
        return;
    }
    #[cfg(target_os = "linux")]
    {
        use shelf_platform::linux::app::{APP_ID, replace_other_programs, stop_other_copies};
        // An older version hands over by stopping: its shortcut, sockets and bus name go with it.
        replace_other_programs();
        if !rune::single_instance(APP_ID) {
            return;
        }
        stop_other_copies();
    }

    let start_hidden = std::env::args().any(|a| a == "--hidden");
    let width =
        state::active_bounds(SHELF_HEIGHT).map_or(DEFAULT_WIDTH, |b| b.width.max(MIN_WIDTH));
    spec.size = (width, SHELF_HEIGHT);

    let opts = WindowOptions::launcher_panel()
        .visible(!start_hidden)
        .always_on_top(true)
        .linux(|l| l.skip_taskbar(true))
        .macos(|m| {
            m.level(3)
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
    let data_dir = default_data_dir();
    let device_id = shelf_sync::device_id_for_data_dir(&data_dir).unwrap_or_else(|_| {
        DeviceId::new(if cfg!(target_os = "macos") {
            "local:mac"
        } else {
            "local:linux"
        })
    });
    let worker = ShelfWorker::spawn(data_dir, device_id, Arc::new(SystemClock))
        .unwrap_or_else(|e| panic!("failed to spawn shelf-worker: {e}"));

    app.init(move || ShelfState::live(worker, handle, !start_hidden))
        .run();
}
