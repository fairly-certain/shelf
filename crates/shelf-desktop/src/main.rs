//! Shelf desktop application — native Anomaly Rune bottom-edge translucent clipboard shelf for
//! macOS (and future Linux).
//!
//! Render headless fixture scenes without touching the live store or OS clipboard:
//!   `cargo run -p shelf-desktop -- --list-scenes`
//!   `cargo run -p shelf-desktop -- --snap /tmp/shelf-default-dark.png --scene default --theme dark`

#![forbid(unsafe_code)]

mod fixtures;
mod model;
mod state;
mod sync_bridge;
mod theme;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the call sites land with the F0 interface work")
)]
mod timings;
mod ui;
mod worker;

use std::time::Duration;

use rune::{
    App, AppSpec, GpuBudget, KeyboardDispatch, PointerDispatch, WindowBackdrop, WindowOptions,
};
use shelf_protocol::DeviceId;
use shelf_store::default_data_dir;

use crate::state::ShelfState;
use crate::theme::{DEFAULT_WIDTH, SHELF_HEIGHT};
use crate::worker::ShelfWorker;

fn main() {
    shelf_platform::run_helper_if_requested();
    #[cfg(target_os = "linux")]
    shelf_platform::linux::begin();
    rune::set_app_id("dev.fairlycertain.shelf");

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
    spec.scenes = &[
        ("default", |s| *s = fixtures::scene_default()),
        ("files", |s| *s = fixtures::scene_files_and_tokens()),
        ("preview", |s| *s = fixtures::scene_preview()),
        ("preview-image", |s| *s = fixtures::scene_preview_image()),
        ("settings", |s| *s = fixtures::scene_settings()),
        ("empty", |s| *s = fixtures::scene_empty()),
    ];

    // Let Rune handle headless fixture/snapshot flags before spawning live worker/IPC handles.
    if rune::is_headless() {
        rune::run(spec);
        return;
    }
    #[cfg(target_os = "linux")]
    if !rune::single_instance("dev.fairlycertain.shelf") {
        return;
    }

    let start_hidden = std::env::args().any(|a| a == "--hidden");

    #[cfg(target_os = "macos")]
    let initial_width = {
        use shelf_platform::DisplayGeometryBackend;
        shelf_platform::MacDisplayGeometry
            .active_shelf_bounds(SHELF_HEIGHT)
            .width
            .max(900.0)
    };
    #[cfg(target_os = "linux")]
    let initial_width = {
        use shelf_platform::DisplayGeometryBackend;
        shelf_platform::LinuxDisplayGeometry
            .active_shelf_bounds(SHELF_HEIGHT)
            .width
            .max(900.0)
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let initial_width = DEFAULT_WIDTH;

    spec.size = (initial_width, SHELF_HEIGHT);

    let opts = WindowOptions::launcher_panel()
        .visible(!start_hidden)
        .always_on_top(true)
        .linux(|l| l.skip_taskbar(true))
        .macos(|m| {
            m.level(3)
                .corner_radius(16.0)
                .shadow(true)
                .accepts_first_mouse(true)
        });

    let shortcut_accel = if cfg!(target_os = "macos") {
        "cmd+shift+b"
    } else {
        "ctrl+shift+b"
    };

    let app = App::new(spec)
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
        .rest_after(Duration::from_secs(5))
        .global_shortcut_named(
            shortcut_accel,
            "toggle-shelf",
            "Toggle Shelf clipboard history",
            |s: &mut ShelfState, tx| {
                s.toggle_shelf(tx);
            },
        )
        .on_open_args(|s: &mut ShelfState, launch, tx| {
            // A second launch lands here instead of running: show the shelf, as the first would.
            if !s.visible && !launch.args.iter().any(|arg| arg == "--hidden") {
                s.toggle_shelf(tx);
            }
        })
        .on_clipboard_change(|s: &mut ShelfState, _tx| {
            s.capture_clipboard_on_main_thread();
        })
        .on_key_capture(|s: &mut ShelfState, ev, tx| s.handle_key_capture(ev, tx))
        .on_focus(|s: &mut ShelfState, focused, tx| {
            s.handle_focus_change(focused, tx);
        })
        .on_rest(|s: &mut ShelfState, _tx| s.trim_memory(false))
        .on_active_trim(|s: &mut ShelfState, _tx| s.trim_memory(false))
        .on_memory_warning(|s: &mut ShelfState, _tx| s.trim_memory(true))
        .on_close(|s: &mut ShelfState, _tx| {
            if let Some(ref mut worker) = s.worker {
                worker.shutdown();
            }
        })
        .on_quit(|s: &mut ShelfState, _tx| {
            if let Some(ref mut worker) = s.worker {
                worker.shutdown();
            }
        });

    #[cfg(not(debug_assertions))]
    let app = app.args([]);

    let handle = app.handle();
    let data_dir = default_data_dir();
    let device_id = shelf_sync::device_id_for_data_dir(&data_dir).unwrap_or_else(|_| {
        DeviceId::new(if cfg!(target_os = "macos") {
            "local:mac"
        } else {
            "local:linux"
        })
    });
    let worker = ShelfWorker::spawn(data_dir, device_id)
        .unwrap_or_else(|e| panic!("failed to spawn shelf-worker: {e}"));

    app.init(move || ShelfState::live(worker, handle, !start_hidden))
        .run();
}
