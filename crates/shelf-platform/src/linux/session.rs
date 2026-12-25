//! What must happen before `main` does anything else on Linux.

use crate::linux::holder;

/// Call first in `main`, before any thread starts.
///
/// GNOME lets no Wayland program hear another app's copy, but mirrors every copy to X11. Rune
/// watches X11 only when `WAYLAND_DISPLAY` is absent, so on GNOME this removes it, however the
/// program was started. The window runs under XWayland too, which is what lets it dock to the
/// bottom edge.
///
/// A process started by [`crate::LinuxClipboard::outliving_process`] does its work here and exits.
pub fn begin() {
    holder::run_if_asked();
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if is_gnome() && set("DISPLAY") && set("WAYLAND_DISPLAY") {
        remove_wayland_display();
    }
}

#[must_use]
pub fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|desktop| desktop.to_ascii_lowercase().contains("gnome"))
}

/// Whether the desktop is Wayland, even when this process talks X11 to it.
pub(crate) fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind.eq_ignore_ascii_case("wayland"))
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

#[expect(
    unsafe_code,
    reason = "Rune picks its clipboard watcher from the environment and has no other switch"
)]
fn remove_wayland_display() {
    let threads = std::fs::read_dir("/proc/self/task").map_or(0, Iterator::count);
    assert_eq!(
        threads, 1,
        "shelf_platform::linux::begin must run before any thread starts"
    );
    // SAFETY: this is the process's only thread, checked above, so nothing can be reading the
    // environment while it changes.
    unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
}
