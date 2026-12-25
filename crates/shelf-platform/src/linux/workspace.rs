//! Native Linux workspace inspection (active app on Hyprland and X11),
//! window activation, and local file metadata inspection.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::linux::x11::{self, ActiveWindow, X11};
use crate::{ActiveAppBackend, ActiveAppInfo, FilePreviewBackend, FileQuickInfo, PlatformError};

const HYPRLAND_TIMEOUT: Duration = Duration::from_millis(15);

/// Native Linux desktop workspace and file metadata adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxWorkspace;

impl LinuxWorkspace {
    /// Fast, icon-free `(bundle_id, name)` lookup for the active window matching `pid`
    /// without reading icon PNGs from disk.
    pub fn app_identity_for_pid(pid: i32) -> Option<(Option<String>, String)> {
        let ActiveWindow {
            pid: active_pid,
            class,
        } = hyprland_active().or_else(|| x11::with(X11::active))?;
        if active_pid != pid {
            return None;
        }
        let bundle_id = format!("linux.{}", class.to_ascii_lowercase());
        Some((Some(bundle_id), friendly_app_name(&class)))
    }
}

impl ActiveAppBackend for LinuxWorkspace {
    /// `None` when the desktop does not say, which on GNOME is whenever a Wayland app is in front.
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        let ActiveWindow { pid, class } = hyprland_active().or_else(|| x11::with(X11::active))?;
        Some(ActiveAppInfo {
            bundle_id: format!("linux.{}", class.to_ascii_lowercase()),
            name: friendly_app_name(&class),
            pid,
            icon_png: load_desktop_icon_png(&class),
        })
    }

    fn frontmost_pid(&self) -> Option<i32> {
        hyprland_active()
            .map(|window| window.pid)
            .or_else(|| x11::with(X11::active_pid))
    }

    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError> {
        x11::with(|server| server.activate(pid));
        Ok(())
    }
}

impl FilePreviewBackend for LinuxWorkspace {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        FileQuickInfo::from_metadata(path)
    }
}

/// Asks Hyprland directly over its request socket, as `hyprctl activewindow -j` does.
fn hyprland_active() -> Option<ActiveWindow> {
    let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let socket = Path::new(&runtime)
        .join("hypr")
        .join(signature)
        .join(".socket.sock");
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(HYPRLAND_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(HYPRLAND_TIMEOUT)).ok()?;
    stream.write_all(b"j/activewindow").ok()?;
    let mut body = String::new();
    stream.take(32 * 1024).read_to_string(&mut body).ok()?;
    let class = extract_json_string(&body, "\"class\"").filter(|class| !class.is_empty())?;
    let pid = extract_json_i32(&body, "\"pid\"").filter(|&pid| pid > 0)?;
    Some(ActiveWindow { pid, class })
}

fn friendly_app_name(class: &str) -> String {
    let short = class.rsplit('.').next().unwrap_or(class);
    let mut chars = short.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => class.to_owned(),
    }
}

/// Best-effort PNG icon lookup in standard freedesktop icon directories.
fn load_desktop_icon_png(app_class: &str) -> Option<Vec<u8>> {
    let slug = app_class
        .rsplit('.')
        .next()
        .unwrap_or(app_class)
        .to_ascii_lowercase();
    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let base = PathBuf::from(home).join(".local/share/icons/hicolor");
        candidates.push(base.join(format!("64x64/apps/{slug}.png")));
        candidates.push(base.join(format!("128x128/apps/{slug}.png")));
    }
    candidates.push(PathBuf::from(format!(
        "/usr/share/icons/hicolor/64x64/apps/{slug}.png"
    )));
    candidates.push(PathBuf::from(format!(
        "/usr/share/icons/hicolor/128x128/apps/{slug}.png"
    )));
    candidates.push(PathBuf::from(format!("/usr/share/pixmaps/{slug}.png")));

    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path)
            && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        {
            return Some(bytes);
        }
    }
    None
}

fn extract_json_string(body: &str, key: &str) -> Option<String> {
    let pos = body.find(key)?;
    let rest = &body[pos + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let after = after.strip_prefix('"')?;
    let end = after.find('"')?;
    Some(after[..end].to_owned())
}

fn extract_json_i32(body: &str, key: &str) -> Option<i32> {
    let pos = body.find(key)?;
    let rest = &body[pos + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse::<i32>().ok()
}
