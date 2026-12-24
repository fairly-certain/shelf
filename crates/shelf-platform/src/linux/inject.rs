//! Native Linux synthetic paste injector (`wtype` on Wayland, `xdotool` on X11, `ydotool`
//! fallback) with graceful copy-only fallback when no input-injection tool is installed.

use std::time::Duration;

use crate::linux::process::{command_exists, run_status};
use crate::{PasteInjectorBackend, PasteOutcome, PlatformError};

const INJECT_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InjectorTool {
    Wtype,
    Xdotool,
    Ydotool,
}

/// Linux paste shortcut injector (`Ctrl+V`) with automatic copy-only fallback.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxPasteInjector;

impl LinuxPasteInjector {
    fn detect_tool() -> Option<InjectorTool> {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());

        if has_wayland && command_exists("wtype") {
            return Some(InjectorTool::Wtype);
        }
        if has_x11 && command_exists("xdotool") {
            return Some(InjectorTool::Xdotool);
        }
        if (has_wayland || has_x11) && command_exists("ydotool") {
            return Some(InjectorTool::Ydotool);
        }
        None
    }
}

impl PasteInjectorBackend for LinuxPasteInjector {
    fn has_accessibility_permission(&self) -> bool {
        Self::detect_tool().is_some()
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        let Some(tool) = Self::detect_tool() else {
            return Ok(PasteOutcome::CopiedOnlyNoAccessibility);
        };
        let ok = match tool {
            InjectorTool::Wtype => {
                run_status("wtype", &["-M", "ctrl", "v", "-m", "ctrl"], INJECT_TIMEOUT)
            }
            InjectorTool::Xdotool => run_status(
                "xdotool",
                &["key", "--clearmodifiers", "ctrl+v"],
                INJECT_TIMEOUT,
            ),
            InjectorTool::Ydotool => run_status(
                "ydotool",
                &["key", "29:1", "47:1", "47:0", "29:0"],
                INJECT_TIMEOUT,
            ),
        };

        if ok {
            Ok(PasteOutcome::Pasted)
        } else {
            Ok(PasteOutcome::CopiedOnlyNoAccessibility)
        }
    }
}
