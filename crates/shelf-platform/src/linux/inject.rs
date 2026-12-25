//! Pressing `Ctrl+V` for the user (`wtype`, `xdotool` or `ydotool`), where the desktop allows it.
//!
//! GNOME on Wayland does not: it has no virtual keyboard for `wtype`, and `xdotool` reports success
//! while reaching X11 windows only. There the answer is always "copied, press Ctrl+V" unless
//! `ydotool` is installed. The way in is the RemoteDesktop portal, which asks the user once.

use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::time::Duration;

use rune_notify::{Identity, Notification};

use crate::linux::portal;
use crate::linux::process::{command_exists, run_status};
use crate::linux::session::{is_gnome, is_wayland};
use crate::{PasteInjectorBackend, PasteOutcome, PlatformError};

const INJECT_TIMEOUT: Duration = Duration::from_millis(400);

type Tool = (&'static str, &'static [&'static str]);

const WTYPE: Tool = ("wtype", &["-M", "ctrl", "v", "-m", "ctrl"]);
const XDOTOOL: Tool = ("xdotool", &["key", "--clearmodifiers", "ctrl+v"]);
/// Kernel key codes: left Ctrl and V.
const YDOTOOL: Tool = ("ydotool", &["key", "29:1", "47:1", "47:0", "29:0"]);

/// Linux paste shortcut injector (`Ctrl+V`) with copy-only fallback.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxPasteInjector;

/// The installed tools that can reach every window on this kind of desktop, best first.
fn usable_tool(wayland: bool, gnome: bool, installed: impl Fn(&str) -> bool) -> Option<Tool> {
    let candidates: &[Tool] = match (wayland, gnome) {
        (true, true) => &[YDOTOOL],
        (true, false) => &[WTYPE, YDOTOOL],
        (false, _) => &[XDOTOOL, YDOTOOL],
    };
    candidates.iter().copied().find(|(name, _)| installed(name))
}

fn ydotool_socket_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(explicit) = std::env::var_os("YDOTOOL_SOCKET").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(explicit));
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(runtime).join(".ydotool_socket"));
    }
    let uid = rustix::process::getuid().as_raw();
    paths.push(PathBuf::from(format!("/run/user/{uid}/.ydotool_socket")));
    paths.push(PathBuf::from("/tmp/.ydotool_socket"));
    paths
}

fn ydotool_socket_exists(candidates: &[PathBuf]) -> bool {
    candidates
        .iter()
        .any(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()))
}

fn detect_tool() -> Option<Tool> {
    let wayland = is_wayland();
    if !wayland && std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
        return None;
    }
    let ydotool_ready = ydotool_socket_exists(&ydotool_socket_candidates());
    usable_tool(wayland, is_gnome(), |name| {
        command_exists(name) && (name != "ydotool" || ydotool_ready)
    })
}

impl PasteInjectorBackend for LinuxPasteInjector {
    fn has_accessibility_permission(&self) -> bool {
        if detect_tool().is_some() {
            return true;
        }
        is_wayland() && is_gnome() && portal::has_active_or_saved_session()
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        let pasted =
            detect_tool().is_some_and(|(tool, args)| run_status(tool, args, INJECT_TIMEOUT));
        if pasted {
            return Ok(PasteOutcome::Pasted);
        }
        if is_wayland() && is_gnome() && portal::send_ctrl_v() {
            return Ok(PasteOutcome::Pasted);
        }
        self.ask_to_paste();
        Ok(PasteOutcome::CopiedOnlyNoAccessibility)
    }

    /// With a desktop notification. The shelf has closed by now, so a message in its window is not
    /// seen.
    fn ask_to_paste(&self) {
        rune_notify::register(&Identity::new("dev.fairlycertain.shelf", "Shelf")).ok();
        // `post` drops messages until the notification service has answered once, and never waits
        // for it. `permission` calls back when it has.
        rune_notify::permission(|_| {
            rune_notify::post(
                &Notification::new("paste", "Copied")
                    .body("Press Ctrl+V to paste.")
                    .expires_after(Duration::from_secs(3)),
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_never_claims_a_paste_through_a_tool_that_cannot_reach_wayland_windows() {
        let x11_and_wlroots_tools = |name: &str| name != "ydotool";
        assert_eq!(usable_tool(true, true, x11_and_wlroots_tools), None);
        assert_eq!(usable_tool(true, false, x11_and_wlroots_tools), Some(WTYPE));
        assert_eq!(usable_tool(false, true, |_| true), Some(XDOTOOL));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a regular file in a throwaway temp dir to prove it is rejected as a non-socket"
    )]
    fn ydotool_requires_live_unix_socket() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("shelf-ydotool-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        assert!(std::fs::create_dir_all(&dir).is_ok());

        let missing = dir.join("missing.sock");
        assert!(!ydotool_socket_exists(std::slice::from_ref(&missing)));

        let regular = dir.join("not-a-socket");
        assert!(std::fs::write(&regular, b"stale").is_ok());
        assert!(!ydotool_socket_exists(std::slice::from_ref(&regular)));

        let sock = dir.join(".ydotool_socket");
        let _listener = UnixListener::bind(&sock).expect("bind test unix socket");
        assert!(ydotool_socket_exists(&[missing, regular, sock]));

        drop(std::fs::remove_dir_all(&dir));
    }
}
