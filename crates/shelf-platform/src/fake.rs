//! Deterministic in-memory platform backend for unit, CLI, MCP, and headless Rune UI tests.

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::PlatformError;
use crate::traits::{
    ActiveAppBackend, ActiveAppInfo, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot,
    DisplayGeometryBackend, FilePreviewBackend, FileQuickInfo, PasteInjectorBackend, PasteOutcome,
    SHELF_INTERNAL_UTI, ShelfBounds,
};

#[derive(Debug)]
struct FakeState {
    change_count: i64,
    items: Vec<Vec<ClipboardRepresentation>>,
    is_internal: bool,
    frontmost_app: Option<ActiveAppInfo>,
    last_activated_pid: Option<i32>,
    has_accessibility: bool,
    paste_count: u64,
    bounds: ShelfBounds,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            change_count: 1,
            items: Vec::new(),
            is_internal: false,
            frontmost_app: Some(ActiveAppInfo {
                bundle_id: "dev.zed.Zed".to_owned(),
                name: "Zed".to_owned(),
                pid: 4242,
                icon_png: None,
            }),
            last_activated_pid: None,
            has_accessibility: true,
            paste_count: 0,
            bounds: ShelfBounds {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 332.0,
                scale_factor: 2.0,
            },
        }
    }
}

/// Cloneable handle to a deterministic in-memory [`FakePlatform`] shared across tests.
#[derive(Debug, Default, Clone)]
pub struct FakePlatform {
    state: Arc<Mutex<FakeState>>,
}

impl FakePlatform {
    /// Creates a new fake platform with default display bounds and Accessibility enabled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Simulates a user copying `reps` inside `source_app` on the OS clipboard.
    pub fn simulate_user_copy(
        &self,
        reps: Vec<ClipboardRepresentation>,
        source_app: Option<ActiveAppInfo>,
    ) -> i64 {
        let mut st = self.lock();
        st.change_count += 1;
        st.is_internal = reps.iter().any(|r| r.uti == SHELF_INTERNAL_UTI);
        st.items = vec![reps];
        st.frontmost_app = source_app;
        st.change_count
    }

    /// Configures whether simulated Accessibility permission is granted.
    pub fn set_accessibility(&self, granted: bool) {
        self.lock().has_accessibility = granted;
    }

    /// Configures simulated active display bounds.
    pub fn set_bounds(&self, bounds: ShelfBounds) {
        self.lock().bounds = bounds;
    }

    /// Returns how many times `send_paste_shortcut` successfully pasted.
    #[must_use]
    pub fn paste_count(&self) -> u64 {
        self.lock().paste_count
    }

    /// Returns the last PID passed to `activate_pid`.
    #[must_use]
    pub fn last_activated_pid(&self) -> Option<i32> {
        self.lock().last_activated_pid
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ClipboardBackend for FakePlatform {
    fn change_count(&self) -> Result<i64, PlatformError> {
        Ok(self.lock().change_count)
    }

    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        let st = self.lock();
        Ok(ClipboardSnapshot {
            change_count: st.change_count,
            items: st.items.clone(),
            source_app: st.frontmost_app.clone(),
            is_internal: st.is_internal,
        })
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        let mut st = self.lock();
        st.change_count += 1;
        let mut stored = reps.to_vec();
        if mark_internal && !stored.iter().any(|r| r.uti == SHELF_INTERNAL_UTI) {
            stored.push(ClipboardRepresentation {
                uti: SHELF_INTERNAL_UTI.to_owned(),
                bytes: Vec::new(),
            });
        }
        st.is_internal = mark_internal;
        st.items = vec![stored];
        Ok(st.change_count)
    }
}

impl ActiveAppBackend for FakePlatform {
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        self.lock().frontmost_app.clone()
    }

    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError> {
        self.lock().last_activated_pid = Some(pid);
        Ok(())
    }
}

impl PasteInjectorBackend for FakePlatform {
    fn has_accessibility_permission(&self) -> bool {
        self.lock().has_accessibility
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        let mut st = self.lock();
        if !st.has_accessibility {
            return Ok(PasteOutcome::CopiedOnlyNoAccessibility);
        }
        st.paste_count += 1;
        Ok(PasteOutcome::Pasted)
    }
}

impl DisplayGeometryBackend for FakePlatform {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        let mut b = self.lock().bounds;
        b.height = shelf_height;
        b
    }
}

impl FilePreviewBackend for FakePlatform {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        let meta = std::fs::metadata(path).ok();
        FileQuickInfo {
            path: path.to_string_lossy().into_owned(),
            exists: meta.is_some(),
            is_dir: meta.as_ref().is_some_and(std::fs::Metadata::is_dir),
            byte_size: meta.as_ref().map(std::fs::Metadata::len),
            thumb_png: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_platform_round_trips_clipboard_and_internal_marker() {
        let fake = FakePlatform::new();
        let c1 = fake.write_plain_text("hello shelf", true).unwrap();
        let snap = fake.read_snapshot().unwrap();
        assert_eq!(snap.change_count, c1);
        assert!(snap.is_internal);
        assert!(snap.all_utis().contains(&SHELF_INTERNAL_UTI));

        fake.set_accessibility(false);
        assert_eq!(
            fake.send_paste_shortcut().unwrap(),
            PasteOutcome::CopiedOnlyNoAccessibility
        );
        fake.set_accessibility(true);
        assert_eq!(fake.send_paste_shortcut().unwrap(), PasteOutcome::Pasted);
        assert_eq!(fake.paste_count(), 1);
    }
}
