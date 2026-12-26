//! Deterministic in-memory platform backend for unit, CLI, MCP, and headless Rune UI tests.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::PlatformError;
use crate::traits::{
    ActiveAppBackend, ActiveAppInfo, CaretBounds, ClipboardBackend, ClipboardRepresentation,
    ClipboardSnapshot, DisplayGeometryBackend, FilePreviewBackend, FileQuickInfo, KeyMove,
    KeyWatchBackend, MissingRepresentation, PasteInjectorBackend, PasteOutcome, SHELF_INTERNAL_UTI,
    ShelfBounds, WindowContext, is_concealed_uti, split_repeated_types,
};

#[derive(Debug)]
struct FakeState {
    change_count: i64,
    items: Vec<Vec<ClipboardRepresentation>>,
    missing: Vec<MissingRepresentation>,
    /// Reads that still see an empty clipboard before `items` appears.
    empty_reads: u32,
    read_delay: Duration,
    frontmost_app: Option<ActiveAppInfo>,
    window_context: Option<WindowContext>,
    caret_bounds: Option<CaretBounds>,
    last_activated_pid: Option<i32>,
    has_accessibility: bool,
    secure_input: bool,
    paste_count: u64,
    asked_to_paste: u64,
    bounds: ShelfBounds,
    work_area: ShelfBounds,
    key_moves: Vec<KeyMove>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            change_count: 1,
            items: Vec::new(),
            missing: Vec::new(),
            empty_reads: 0,
            read_delay: Duration::ZERO,
            frontmost_app: Some(ActiveAppInfo {
                bundle_id: "dev.zed.Zed".to_owned(),
                name: "Zed".to_owned(),
                pid: 4242,
                icon_png: None,
            }),
            window_context: None,
            caret_bounds: None,
            last_activated_pid: None,
            has_accessibility: true,
            secure_input: false,
            paste_count: 0,
            asked_to_paste: 0,
            bounds: ShelfBounds {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 332.0,
                scale_factor: 2.0,
            },
            work_area: ShelfBounds {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 900.0,
                scale_factor: 2.0,
            },
            key_moves: Vec::new(),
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

    /// Simulates a user copying one item, `reps`, inside `source_app`.
    pub fn simulate_user_copy(
        &self,
        reps: Vec<ClipboardRepresentation>,
        source_app: Option<ActiveAppInfo>,
    ) -> i64 {
        self.simulate_user_copy_items(vec![reps], source_app)
    }

    /// Simulates a user copying several items at once, such as three files in Finder.
    ///
    /// As on macOS, a copy carrying a concealed or internal marker is read back as type names with
    /// no bytes.
    pub fn simulate_user_copy_items(
        &self,
        items: Vec<Vec<ClipboardRepresentation>>,
        source_app: Option<ActiveAppInfo>,
    ) -> i64 {
        let mut st = self.lock();
        st.frontmost_app = source_app;
        st.replace(items)
    }

    /// Simulates a copy where some types could not be read. Each entry of `missing` names a type
    /// that is not in `items`, but was on the clipboard at that item index.
    pub fn simulate_partial_copy(
        &self,
        items: Vec<Vec<ClipboardRepresentation>>,
        missing: Vec<MissingRepresentation>,
        source_app: Option<ActiveAppInfo>,
    ) -> i64 {
        let mut st = self.lock();
        st.frontmost_app = source_app;
        let count = st.replace(items);
        st.missing = missing;
        count
    }

    /// Simulates an app that clears the clipboard, which moves the change count, and writes later,
    /// which does not. The next `empty_reads` snapshots find nothing, then `items` appears.
    pub fn simulate_clear_then_write(
        &self,
        items: Vec<Vec<ClipboardRepresentation>>,
        source_app: Option<ActiveAppInfo>,
        empty_reads: u32,
    ) -> i64 {
        let mut st = self.lock();
        st.frontmost_app = source_app;
        let count = st.replace(items);
        st.empty_reads = empty_reads;
        count
    }

    /// Simulates a key going down or coming up while Shelf has the keyboard.
    pub fn simulate_key(&self, key: KeyMove) {
        self.lock().key_moves.push(key);
    }

    /// Makes every later `read_snapshot` block for `delay`, like a slow source app.
    pub fn set_read_delay(&self, delay: Duration) {
        self.lock().read_delay = delay;
    }

    /// Changes which app is in front.
    pub fn set_frontmost_app(&self, app: Option<ActiveAppInfo>) {
        self.lock().frontmost_app = app;
    }

    /// Configures simulated focused-window context returned by `frontmost_context` and snapshots.
    pub fn set_window_context(&self, ctx: Option<WindowContext>) {
        self.lock().window_context = ctx;
    }

    /// Configures simulated focused caret bounds returned by `focused_caret_bounds`.
    pub fn set_caret_bounds(&self, bounds: Option<CaretBounds>) {
        self.lock().caret_bounds = bounds;
    }

    /// Configures whether a password field, or similar, has the keyboard.
    pub fn set_secure_input(&self, on: bool) {
        self.lock().secure_input = on;
    }

    /// What is on the clipboard, bytes included, as a receiving app would find it.
    #[must_use]
    pub fn clipboard_items(&self) -> Vec<Vec<ClipboardRepresentation>> {
        self.lock().items.clone()
    }

    /// Configures whether simulated Accessibility permission is granted.
    pub fn set_accessibility(&self, granted: bool) {
        self.lock().has_accessibility = granted;
    }

    /// Configures simulated active display bounds.
    pub fn set_bounds(&self, bounds: ShelfBounds) {
        self.lock().bounds = bounds;
    }

    /// Configures simulated full screen work-area bounds.
    pub fn set_work_area(&self, work_area: ShelfBounds) {
        self.lock().work_area = work_area;
    }

    /// Returns how many times `send_paste_shortcut` successfully pasted.
    #[must_use]
    pub fn paste_count(&self) -> u64 {
        self.lock().paste_count
    }

    /// Returns how many times the person was asked to press the paste shortcut themselves.
    #[must_use]
    pub fn asked_to_paste(&self) -> u64 {
        self.lock().asked_to_paste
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

impl FakeState {
    fn replace(&mut self, items: Vec<Vec<ClipboardRepresentation>>) -> i64 {
        self.change_count += 1;
        self.items = items;
        self.missing.clear();
        self.empty_reads = 0;
        self.change_count
    }

    fn snapshot(&mut self) -> ClipboardSnapshot {
        let mut snap = ClipboardSnapshot {
            change_count: self.change_count,
            source_app: self.frontmost_app.clone(),
            ..ClipboardSnapshot::default()
        };
        if self.empty_reads > 0 {
            self.empty_reads -= 1;
            return snap;
        }
        snap.items.clone_from(&self.items);
        snap.missing.clone_from(&self.missing);
        let utis = snap.all_utis();
        let is_internal = utis.contains(&SHELF_INTERNAL_UTI);
        let is_concealed = utis.into_iter().any(is_concealed_uti);
        if is_internal || is_concealed {
            for rep in snap.items.iter_mut().flatten() {
                rep.bytes.clear();
            }
        }
        snap.is_internal = is_internal;
        snap.is_concealed = is_concealed;
        if !is_internal && !is_concealed {
            snap.window_context.clone_from(&self.window_context);
        }
        snap
    }
}

impl ClipboardBackend for FakePlatform {
    fn change_count(&self) -> Result<i64, PlatformError> {
        Ok(self.lock().change_count)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): simulates a source app that is slow to answer"
    )]
    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        let delay = self.lock().read_delay;
        if !delay.is_zero() {
            // Outside the lock, so a newer copy can land meanwhile, as it can for real.
            std::thread::sleep(delay);
        }
        Ok(self.lock().snapshot())
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        self.write_items(&[reps.to_vec()], mark_internal)
    }

    fn write_items(
        &self,
        items: &[Vec<ClipboardRepresentation>],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        let slices: Vec<&[ClipboardRepresentation]> = items.iter().map(Vec::as_slice).collect();
        let mut stored: Vec<Vec<ClipboardRepresentation>> = split_repeated_types(&slices)
            .into_iter()
            .map(|item| item.into_iter().cloned().collect())
            .collect();
        let marked = stored.iter().flatten().any(|r| r.uti == SHELF_INTERNAL_UTI);
        let Some(first) = stored.first_mut() else {
            return Err(PlatformError::InvalidData(
                "nothing to write to the clipboard".into(),
            ));
        };
        if mark_internal && !marked {
            first.push(ClipboardRepresentation {
                uti: SHELF_INTERNAL_UTI.to_owned(),
                bytes: Vec::new(),
            });
        }
        Ok(self.lock().replace(stored))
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

    fn frontmost_context(&self, _pid: i32) -> WindowContext {
        self.lock().window_context.clone().unwrap_or_default()
    }

    fn focused_caret_bounds(&self, _pid: i32) -> Option<CaretBounds> {
        self.lock().caret_bounds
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
        Ok(if st.secure_input {
            PasteOutcome::PastedDuringSecureInput
        } else {
            PasteOutcome::Pasted
        })
    }

    fn ask_to_paste(&self) {
        self.lock().asked_to_paste += 1;
    }
}

impl KeyWatchBackend for FakePlatform {
    fn watch_keys(&self, _on: bool) -> bool {
        self.lock().key_moves.clear();
        true
    }

    fn take_key_moves(&self) -> Vec<KeyMove> {
        std::mem::take(&mut self.lock().key_moves)
    }
}

impl DisplayGeometryBackend for FakePlatform {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        let mut b = self.lock().bounds;
        b.height = shelf_height;
        b
    }

    fn active_work_area(&self) -> ShelfBounds {
        self.lock().work_area
    }
}

impl FilePreviewBackend for FakePlatform {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        FileQuickInfo::from_metadata(path)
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

    #[test]
    fn write_concealed_plain_text_marks_concealed_and_internal() {
        let fake = FakePlatform::new();
        let c1 = fake
            .write_concealed_plain_text("https://shelf-host.example.ts.net/#token=demo")
            .unwrap();
        let snap = fake.read_snapshot().unwrap();
        assert_eq!(snap.change_count, c1);
        assert!(snap.is_concealed && snap.is_internal);
        assert!(snap.all_utis().contains(&"org.nspasteboard.ConcealedType"));
        assert!(snap.all_utis().contains(&SHELF_INTERNAL_UTI));
        assert!(snap.items.iter().flatten().all(|r| r.bytes.is_empty()));

        // The actual clipboard still carries the text for the user to paste manually.
        let raw = fake.clipboard_items();
        assert!(raw.iter().flatten().any(|r| {
            r.uti == "public.utf8-plain-text"
                && r.bytes == b"https://shelf-host.example.ts.net/#token=demo"
        }));
    }

    fn text(s: &str) -> ClipboardRepresentation {
        ClipboardRepresentation {
            uti: "public.utf8-plain-text".into(),
            bytes: s.into(),
        }
    }

    #[test]
    fn several_items_stay_several_and_a_marked_copy_hides_its_bytes() {
        let fake = FakePlatform::new();
        let items = vec![vec![text("a")], vec![text("b")], vec![text("c")]];
        fake.simulate_user_copy_items(items.clone(), None);
        assert_eq!(fake.read_snapshot().unwrap().items, items);

        fake.write_items(&items, true).unwrap();
        assert_eq!(fake.clipboard_items().len(), 3);
        assert_eq!(fake.clipboard_items()[2], items[2]);

        fake.simulate_user_copy(
            vec![
                text("hunter2"),
                ClipboardRepresentation {
                    uti: "org.nspasteboard.ConcealedType".into(),
                    bytes: Vec::new(),
                },
            ],
            None,
        );
        let snap = fake.read_snapshot().unwrap();
        assert!(snap.is_concealed && !snap.is_internal);
        assert!(snap.items.iter().flatten().all(|r| r.bytes.is_empty()));
    }

    #[test]
    fn a_cleared_clipboard_fills_in_without_a_new_change_count() {
        let fake = FakePlatform::new();
        let count = fake.simulate_clear_then_write(vec![vec![text("late")]], None, 2);
        for expected in [0, 0, 1] {
            let snap = fake.read_snapshot().unwrap();
            assert_eq!((snap.change_count, snap.items.len()), (count, expected));
        }
    }

    #[test]
    fn window_context_and_caret_bounds_round_trip_and_skip_concealed() {
        use crate::traits::CaretSource;

        let fake = FakePlatform::new();
        let ctx = WindowContext {
            window_title: Some("main.rs — shelf".into()),
            document_path: Some("/repo/src/main.rs".into()),
            document_url: None,
            git_repo: Some("shelf".into()),
            git_branch: Some("main".into()),
        };
        let caret = CaretBounds {
            x: 120.0,
            y: 340.0,
            width: 1.0,
            height: 18.0,
            source: CaretSource::SelectedRange,
        };
        fake.set_window_context(Some(ctx.clone()));
        fake.set_caret_bounds(Some(caret));

        assert_eq!(fake.frontmost_context(4242), ctx);
        assert_eq!(fake.focused_caret_bounds(4242), Some(caret));

        fake.simulate_user_copy(vec![text("normal")], None);
        assert_eq!(fake.read_snapshot().unwrap().window_context, Some(ctx));

        fake.simulate_user_copy(
            vec![
                text("secret"),
                ClipboardRepresentation {
                    uti: "org.nspasteboard.ConcealedType".into(),
                    bytes: Vec::new(),
                },
            ],
            None,
        );
        assert_eq!(fake.read_snapshot().unwrap().window_context, None);
    }
}
