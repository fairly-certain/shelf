//! Native Linux clipboard backend supporting Wayland (`wl-paste`/`wl-copy`) and X11 (`xclip`)
//! with canonical UTI normalisation, concealed password-manager filtering, bounded reads, and
//! loop-free internal write tracking.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::linux::mime::{
    CONCEALED_UTI, SHELF_INTERNAL_MIME, is_concealed_mime, mime_read_priority, mime_to_uti,
    parse_uri_list, uti_to_mime, uti_write_priority,
};
use crate::linux::process::{command_exists, run_bounded_stdout, write_detached_stdin};
use crate::linux::workspace::LinuxWorkspace;
use crate::{
    ActiveAppBackend, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot,
    MAX_REPRESENTATION_BYTES, PlatformError, SHELF_INTERNAL_UTI,
};

/// Upper bound on how long a clipboard helper process (`wl-paste` / `xclip`) may block before we
/// cancel it (prevents hung X11/Wayland selection owners from wedging Shelf).
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_millis(800);
/// Cap on how many distinct canonical UTIs we capture per clipboard snapshot.
const MAX_SNAPSHOT_REPS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    Wayland,
    X11,
}

#[derive(Debug, Default)]
struct ClipboardTracker {
    change_count: i64,
    last_fingerprint: Option<u64>,
    last_internal_fingerprint: Option<u64>,
}

/// Thread-safe Linux clipboard adapter (`Wayland` via `wl-clipboard`, `X11` via `xclip`).
#[derive(Debug, Clone)]
pub struct LinuxClipboard {
    tracker: Arc<Mutex<ClipboardTracker>>,
    forced_backend: Option<BackendKind>,
}

impl Default for LinuxClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxClipboard {
    /// Creates a clipboard adapter that auto-detects Wayland (`wl-paste`/`wl-copy`) or X11
    /// (`xclip`) from the current environment.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tracker: Arc::new(Mutex::new(ClipboardTracker::default())),
            forced_backend: None,
        }
    }

    fn resolve_backend(&self) -> Result<BackendKind, PlatformError> {
        if let Some(kind) = self.forced_backend {
            return Ok(kind);
        }
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let prefer_x11_bridge = should_prefer_x11_over_wl_clipboard(
            std::env::var("WINIT_UNIX_BACKEND").ok().as_deref(),
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        );

        if prefer_x11_bridge && has_x11 && command_exists("xclip") {
            return Ok(BackendKind::X11);
        }
        if has_wayland && command_exists("wl-paste") && command_exists("wl-copy") {
            return Ok(BackendKind::Wayland);
        }
        if has_x11 && command_exists("xclip") {
            return Ok(BackendKind::X11);
        }
        if has_wayland {
            return Err(PlatformError::Unavailable(
                "WAYLAND_DISPLAY is set but wl-clipboard (wl-paste/wl-copy) is not installed"
                    .into(),
            ));
        }
        if has_x11 {
            return Err(PlatformError::Unavailable(
                "DISPLAY is set but xclip is not installed".into(),
            ));
        }
        Err(PlatformError::Unavailable(
            "no Linux display server (WAYLAND_DISPLAY or DISPLAY) is active".into(),
        ))
    }

    fn list_types(backend: BackendKind) -> Result<Vec<String>, PlatformError> {
        let out = match backend {
            BackendKind::Wayland => run_bounded_stdout(
                "wl-paste",
                &["--list-types"],
                64 * 1024,
                CLIPBOARD_CMD_TIMEOUT,
            )?,
            BackendKind::X11 => run_bounded_stdout(
                "xclip",
                &["-selection", "clipboard", "-o", "-t", "TARGETS"],
                64 * 1024,
                CLIPBOARD_CMD_TIMEOUT,
            )?,
        };
        let text = String::from_utf8_lossy(&out);
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    fn read_mime(backend: BackendKind, mime: &str) -> Result<Vec<u8>, PlatformError> {
        match backend {
            BackendKind::Wayland => run_bounded_stdout(
                "wl-paste",
                &["--no-newline", "--type", mime],
                MAX_REPRESENTATION_BYTES,
                CLIPBOARD_CMD_TIMEOUT,
            ),
            BackendKind::X11 => run_bounded_stdout(
                "xclip",
                &["-selection", "clipboard", "-o", "-t", mime],
                MAX_REPRESENTATION_BYTES,
                CLIPBOARD_CMD_TIMEOUT,
            ),
        }
    }

    fn probe_fingerprint(&self, backend: BackendKind) -> Result<(u64, Vec<String>), PlatformError> {
        let types = Self::list_types(backend)?;
        if types.is_empty() {
            return Ok((0, types));
        }
        if types.iter().any(|t| is_concealed_mime(t)) {
            return Ok((fnv1a_hash_str("concealed"), types));
        }
        let primary = pick_probe_mime(&types);
        let payload = primary
            .and_then(|m| Self::read_mime(backend, m).ok())
            .unwrap_or_default();
        let fp = fingerprint_payload(primary.unwrap_or(""), &payload);
        Ok((fp, types))
    }
}

impl ClipboardBackend for LinuxClipboard {
    fn change_count(&self) -> Result<i64, PlatformError> {
        let backend = self.resolve_backend()?;
        let (fp, _types) = self.probe_fingerprint(backend)?;
        let mut guard = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.last_fingerprint != Some(fp) {
            guard.last_fingerprint = Some(fp);
            guard.change_count += 1;
        }
        Ok(guard.change_count)
    }

    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        let backend = self.resolve_backend()?;
        let types = Self::list_types(backend)?;
        let has_concealed = types.iter().any(|t| is_concealed_mime(t));
        let has_internal_mime = types
            .iter()
            .any(|t| t.eq_ignore_ascii_case(SHELF_INTERNAL_MIME) || t == SHELF_INTERNAL_UTI);

        if types.is_empty() {
            let count = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .change_count;
            return Ok(ClipboardSnapshot {
                change_count: count,
                items: Vec::new(),
                ..ClipboardSnapshot::default()
            });
        }

        if has_concealed {
            let count = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .change_count;
            return Ok(ClipboardSnapshot {
                change_count: count,
                items: vec![vec![ClipboardRepresentation {
                    uti: CONCEALED_UTI.to_owned(),
                    bytes: Vec::new(),
                }]],
                source_app: LinuxWorkspace.frontmost_app(),
                is_concealed: true,
                ..ClipboardSnapshot::default()
            });
        }

        // Order supported MIME types by priority and deduplicate by canonical UTI.
        let mut ranked: Vec<(&str, u8)> = types
            .iter()
            .filter_map(|m| mime_read_priority(m).map(|prio| (m.as_str(), prio)))
            .collect();
        ranked.sort_by_key(|&(_, prio)| prio);

        let mut seen_utis = HashSet::new();
        let mut reps = Vec::new();
        let mut file_items: Vec<Vec<ClipboardRepresentation>> = Vec::new();
        let mut primary_fp: Option<u64> = None;

        for (mime, _prio) in ranked {
            if reps.len() >= MAX_SNAPSHOT_REPS {
                break;
            }
            let Some(uti) = mime_to_uti(mime) else {
                continue;
            };
            if !seen_utis.insert(uti) {
                continue;
            }
            let Ok(bytes) = Self::read_mime(backend, mime) else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            if primary_fp.is_none() {
                primary_fp = Some(fingerprint_payload(mime, &bytes));
            }
            if uti == "public.file-url" {
                let uris = parse_uri_list(&bytes);
                for uri in uris {
                    file_items.push(vec![ClipboardRepresentation {
                        uti: "public.file-url".to_owned(),
                        bytes: uri.into_bytes(),
                    }]);
                }
            } else {
                reps.push(ClipboardRepresentation {
                    uti: uti.to_owned(),
                    bytes,
                });
            }
        }

        let (change_count, matches_internal) = {
            let mut guard = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(fp) = primary_fp {
                if guard.last_fingerprint != Some(fp) {
                    guard.last_fingerprint = Some(fp);
                    guard.change_count += 1;
                }
                let matched = guard.last_internal_fingerprint == Some(fp);
                (guard.change_count, matched)
            } else {
                (guard.change_count, false)
            }
        };

        let items = if !file_items.is_empty() {
            file_items
        } else if reps.is_empty() {
            Vec::new()
        } else {
            vec![reps]
        };

        Ok(ClipboardSnapshot {
            change_count,
            items,
            source_app: LinuxWorkspace.frontmost_app(),
            is_internal: has_internal_mime || matches_internal,
            ..ClipboardSnapshot::default()
        })
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        let backend = self.resolve_backend()?;
        let primary = reps
            .iter()
            .filter(|r| r.uti != SHELF_INTERNAL_UTI && !r.bytes.is_empty())
            .min_by_key(|r| uti_write_priority(&r.uti))
            .ok_or_else(|| {
                PlatformError::InvalidData(
                    "cannot write empty clipboard representation list".into(),
                )
            })?;

        let mime = uti_to_mime(&primary.uti);
        match backend {
            BackendKind::Wayland => {
                write_detached_stdin(
                    "wl-copy",
                    &["--type", mime],
                    &primary.bytes,
                    CLIPBOARD_CMD_TIMEOUT,
                )?;
            }
            BackendKind::X11 => {
                write_detached_stdin(
                    "xclip",
                    &["-selection", "clipboard", "-i", "-t", mime],
                    &primary.bytes,
                    CLIPBOARD_CMD_TIMEOUT,
                )?;
            }
        }

        let fp = fingerprint_payload(mime, &primary.bytes);
        let mut guard = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.change_count += 1;
        guard.last_fingerprint = Some(fp);
        guard.last_internal_fingerprint = if mark_internal { Some(fp) } else { None };
        Ok(guard.change_count)
    }
}

fn pick_probe_mime(types: &[String]) -> Option<&str> {
    types
        .iter()
        .filter_map(|m| mime_read_priority(m).map(|prio| (m.as_str(), prio)))
        .min_by_key(|&(_, prio)| prio)
        .map(|(m, _)| m)
}

fn fingerprint_payload(mime: &str, bytes: &[u8]) -> u64 {
    // Normalise text MIME aliases (`text/plain;charset=utf-8` vs `UTF8_STRING` vs `text/plain`) so
    // an internal write stamped as `text/plain;charset=utf-8` matches even if X11/Wayland reports
    // `UTF8_STRING` or `text/plain`.
    let canonical = mime_to_uti(mime).unwrap_or(mime);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(0x0100_0000_01b3);
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn fnv1a_hash_str(s: &str) -> u64 {
    fingerprint_payload("meta", s.as_bytes())
}

/// On GNOME Wayland (which lacks `zwlr_data_control_manager_v1`), `wl-paste` creates a temporary
/// surface that steals keyboard focus from the active window on every call. Preferring XWayland
/// `xclip` on GNOME or explicit `WINIT_UNIX_BACKEND=x11` reads the exact same Mutter-bridged
/// clipboard with zero focus stealing.
fn should_prefer_x11_over_wl_clipboard(
    winit_backend: Option<&str>,
    xdg_current_desktop: Option<&str>,
) -> bool {
    if winit_backend.is_some_and(|b| b.eq_ignore_ascii_case("x11")) {
        return true;
    }
    xdg_current_desktop.is_some_and(|d| d.to_ascii_lowercase().contains("gnome"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_x11_xclip_on_gnome_and_x11_backend_but_keeps_wayland_on_hyprland() {
        assert!(should_prefer_x11_over_wl_clipboard(
            None,
            Some("ubuntu:GNOME")
        ));
        assert!(should_prefer_x11_over_wl_clipboard(
            Some("x11"),
            Some("Hyprland")
        ));
        assert!(!should_prefer_x11_over_wl_clipboard(None, Some("Hyprland")));
        assert!(!should_prefer_x11_over_wl_clipboard(None, Some("KDE")));
    }

    #[test]
    fn fingerprint_normalises_utf8_mime_aliases() {
        let a = fingerprint_payload("text/plain;charset=utf-8", b"hello shelf");
        let b = fingerprint_payload("UTF8_STRING", b"hello shelf");
        let c = fingerprint_payload("text/plain", b"hello shelf");
        let d = fingerprint_payload("text/plain", b"different");
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_ne!(a, d);
    }
}
