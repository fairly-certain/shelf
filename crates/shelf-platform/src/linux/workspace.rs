//! Native Linux workspace inspection (active app across Hyprland, X11, and GNOME fallback),
//! window activation, and local file metadata inspection.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::linux::process::{command_exists, run_bounded_stdout, run_status};
use crate::{ActiveAppBackend, ActiveAppInfo, FilePreviewBackend, FileQuickInfo, PlatformError};

const WORKSPACE_CMD_TIMEOUT: Duration = Duration::from_millis(300);

/// Native Linux desktop workspace and file metadata adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxWorkspace;

impl ActiveAppBackend for LinuxWorkspace {
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            && command_exists("hyprctl")
            && let Some(app) = query_hyprland_active()
        {
            return Some(app);
        }
        if std::env::var_os("DISPLAY").is_some()
            && command_exists("xprop")
            && let Some(app) = query_x11_active()
        {
            return Some(app);
        }
        None
    }

    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError> {
        if pid <= 0 {
            return Ok(());
        }
        if std::env::var_os("DISPLAY").is_some() && command_exists("xdotool") {
            let pid_str = pid.to_string();
            let _ = run_status(
                "xdotool",
                &["search", "--pid", &pid_str, "windowactivate"],
                WORKSPACE_CMD_TIMEOUT,
            );
        }
        Ok(())
    }
}

impl FilePreviewBackend for LinuxWorkspace {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        let meta = std::fs::metadata(path).ok();
        let exists = meta.is_some();
        let is_dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
        let byte_size = meta.as_ref().map(std::fs::Metadata::len);
        FileQuickInfo {
            path: path.to_string_lossy().into_owned(),
            exists,
            is_dir,
            byte_size,
            thumb_png: None,
        }
    }
}

fn query_hyprland_active() -> Option<ActiveAppInfo> {
    let out = run_bounded_stdout(
        "hyprctl",
        &["activewindow", "-j"],
        32 * 1024,
        WORKSPACE_CMD_TIMEOUT,
    )
    .ok()?;
    let body = String::from_utf8_lossy(&out);
    let class = extract_json_string(&body, "\"class\"")?;
    if class.is_empty() {
        return None;
    }
    let pid = extract_json_i32(&body, "\"pid\"").unwrap_or(0);
    let name = friendly_app_name(&class);
    let icon_png = load_desktop_icon_png(&class);
    Some(ActiveAppInfo {
        bundle_id: format!("linux.{}", class.to_ascii_lowercase()),
        name,
        pid,
        icon_png,
    })
}

fn query_x11_active() -> Option<ActiveAppInfo> {
    let root = run_bounded_stdout(
        "xprop",
        &["-root", "_NET_ACTIVE_WINDOW"],
        8 * 1024,
        WORKSPACE_CMD_TIMEOUT,
    )
    .ok()?;
    let root_text = String::from_utf8_lossy(&root);
    let win_id = root_text.split_whitespace().last()?.trim();
    if win_id.is_empty() || win_id == "0x0" || !win_id.starts_with("0x") {
        return None;
    }

    let prop = run_bounded_stdout(
        "xprop",
        &["-id", win_id, "WM_CLASS", "_NET_WM_PID"],
        16 * 1024,
        WORKSPACE_CMD_TIMEOUT,
    )
    .ok()?;
    let text = String::from_utf8_lossy(&prop);
    let mut class = None;
    let mut pid = 0i32;
    for line in text.lines() {
        if line.starts_with("WM_CLASS") {
            let quoted: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            if let Some(last) = quoted.last()
                && !last.is_empty()
            {
                class = Some((*last).to_owned());
            }
        } else if line.starts_with("_NET_WM_PID")
            && let Some(num) = line.split('=').nth(1)
        {
            pid = num.trim().parse::<i32>().unwrap_or(0);
        }
    }
    let class = class?;
    let name = friendly_app_name(&class);
    let icon_png = load_desktop_icon_png(&class);
    Some(ActiveAppInfo {
        bundle_id: format!("linux.{}", class.to_ascii_lowercase()),
        name,
        pid,
        icon_png,
    })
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
