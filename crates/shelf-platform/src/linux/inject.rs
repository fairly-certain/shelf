//! Pressing `Ctrl+V` for the user (`wtype`, `xdotool` or `ydotool`), where the desktop allows it.
//!
//! GNOME on Wayland does not: it has no virtual keyboard for `wtype`, and `xdotool` reports success
//! while reaching X11 windows only. There the answer is always "copied, press Ctrl+V" unless
//! `ydotool` is installed. The way in is the RemoteDesktop portal, which asks the user once.

use std::time::Duration;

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

fn detect_tool() -> Option<Tool> {
    let wayland = is_wayland();
    if !wayland && std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
        return None;
    }
    usable_tool(wayland, is_gnome(), command_exists)
}

impl PasteInjectorBackend for LinuxPasteInjector {
    fn has_accessibility_permission(&self) -> bool {
        detect_tool().is_some()
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        let pasted =
            detect_tool().is_some_and(|(tool, args)| run_status(tool, args, INJECT_TIMEOUT));
        Ok(if pasted {
            PasteOutcome::Pasted
        } else {
            PasteOutcome::CopiedOnlyNoAccessibility
        })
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
}
