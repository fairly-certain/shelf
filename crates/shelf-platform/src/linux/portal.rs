//! GNOME Wayland `Ctrl+V` injection via `org.freedesktop.portal.RemoteDesktop` over pure-safe
//! `rune-dbus`.
//!
//! Keeps a lazy cached portal session so once the user approves keyboard control once (with
//! `persist_mode = 2`), later pastes reuse the active session or restore token with zero dialogs.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rune_dbus::{Connection, MatchRule, ObjectPath, Value, VarDict};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";

const TOKEN_FILE_NAME: &str = "remote-desktop-token";
const MAX_TOKEN_BYTES: usize = 4096;

/// `org.freedesktop.portal.RemoteDesktop` device bitmask for keyboard input.
const DEVICE_KEYBOARD: u32 = 1;
/// `persist_mode = 2`: persist permission until explicitly revoked by the user.
const PERSIST_UNTIL_REVOKED: u32 = 2;

/// X11 keysyms for `Control_L` and `v`.
const KEYSYM_CONTROL_L: i32 = 0xffe3;
const KEYSYM_V: i32 = 0x0076;
const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;

/// Exact keysym sequence posted via `NotifyKeyboardKeysym` for `Ctrl+V`.
pub(crate) const CTRL_V_KEYSYMS: [(i32, u32); 4] = [
    (KEYSYM_CONTROL_L, KEY_PRESSED),
    (KEYSYM_V, KEY_PRESSED),
    (KEYSYM_V, KEY_RELEASED),
    (KEYSYM_CONTROL_L, KEY_RELEASED),
];

const BUS_TIMEOUT: Duration = Duration::from_millis(800);
const RESTORE_TIMEOUT: Duration = Duration::from_millis(1500);
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(20);
const NOTIFY_TIMEOUT: Duration = Duration::from_millis(400);

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);
static SESSION: Mutex<Option<PortalSession>> = Mutex::new(None);
static HAS_ACTIVE_SESSION: AtomicBool = AtomicBool::new(false);
static INTERACTIVE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct InteractiveGuard;

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        INTERACTIVE_IN_FLIGHT.store(false, Ordering::Release);
    }
}

enum RequestOutcome {
    Ok(VarDict),
    /// Portal explicitly returned a non-zero response code.
    Rejected,
    /// Bus/portal unavailable, closed, or timed out before a response arrived.
    Unavailable,
}

enum OpenOutcome {
    Opened(PortalSession),
    /// Portal explicitly rejected the session/token (non-zero response code or missing keyboard device).
    Rejected,
    /// Bus/portal unavailable, closed, or timed out before a response arrived.
    Unavailable,
}

enum CreateOutcome {
    Handle(ObjectPath),
    Rejected,
    Unavailable,
}

struct PortalSession {
    conn: Connection,
    session_handle: ObjectPath,
}

impl PortalSession {
    fn close(self) {
        drop(self.conn.call_noreply(
            Some(PORTAL_BUS),
            self.session_handle.as_str(),
            Some(SESSION_IFACE),
            "Close",
            &(),
        ));
        self.conn.close();
    }
}

/// Fast non-blocking check: `true` if a portal session is active or a saved `restore_token`
/// exists on disk. Never acquires `SESSION`, connects to D-Bus, or spawns a dialog.
pub(crate) fn has_active_or_saved_session() -> bool {
    HAS_ACTIVE_SESSION.load(Ordering::Acquire) || read_saved_token().is_some()
}

/// Sends `Ctrl+V` through the cached RemoteDesktop portal session, restoring a saved token once
/// if needed, or starting a one-shot background permission request when no session or token exists.
/// Never blocks the UI thread on an interactive portal dialog or holds `SESSION` across D-Bus I/O.
pub(crate) fn send_ctrl_v() -> bool {
    if !has_session_bus() {
        return false;
    }

    let cached = {
        let mut guard = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
        let taken = guard.take();
        if taken.is_some() {
            HAS_ACTIVE_SESSION.store(false, Ordering::Release);
        }
        taken
    };

    if let Some(session) = cached {
        if !session.conn.is_closed() && send_keys(&session).is_ok() {
            store_session(session);
            return true;
        }
        session.close();
        if let Some(token) = read_saved_token() {
            return restore_and_send(&token);
        }
        return false;
    }

    if let Some(token) = read_saved_token() {
        return restore_and_send(&token);
    }

    if can_spawn_interactive() {
        spawn_interactive_session();
    }
    false
}

fn store_session(session: PortalSession) {
    let old = {
        let mut guard = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
        let old = guard.replace(session);
        HAS_ACTIVE_SESSION.store(true, Ordering::Release);
        old
    };
    if let Some(old) = old {
        old.close();
    }
}

fn restore_and_send(token: &str) -> bool {
    match open_session(Some(token), false) {
        OpenOutcome::Opened(session) => {
            if send_keys(&session).is_ok() {
                store_session(session);
                return true;
            }
            session.close();
            false
        }
        OpenOutcome::Rejected => {
            remove_saved_token();
            false
        }
        OpenOutcome::Unavailable => false,
    }
}

fn can_spawn_interactive() -> bool {
    has_session_bus()
        && std::env::var_os("SHELF_FAKE_PLATFORM").is_none_or(|v| v.is_empty())
        && !INTERACTIVE_IN_FLIGHT.load(Ordering::Acquire)
        && portal_bus_owned()
}

fn portal_bus_owned() -> bool {
    let Ok(conn) = Connection::session_timeout(BUS_TIMEOUT) else {
        return false;
    };
    let owned = conn.name_has_owner(PORTAL_BUS, BUS_TIMEOUT).ok() == Some(true);
    conn.close();
    owned
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(spawn): one-shot background thread for GNOME RemoteDesktop permission dialog so the UI thread never blocks"
)]
fn spawn_interactive_session() {
    if INTERACTIVE_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let guard = InteractiveGuard;
    // On spawn failure, the closure (and moved `guard`) drops immediately, resetting the flag.
    drop(
        std::thread::Builder::new()
            .name("shelf-portal".into())
            .spawn(move || {
                let _guard = guard;
                if let OpenOutcome::Opened(session) = open_session(None, true) {
                    store_session(session);
                }
            }),
    );
}

fn has_session_bus() -> bool {
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
}

fn send_keys(session: &PortalSession) -> rune_dbus::Result<()> {
    let options = VarDict::new();
    for (keysym, state) in CTRL_V_KEYSYMS {
        session.conn.call::<_, ()>(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP_IFACE),
            "NotifyKeyboardKeysym",
            &(
                session.session_handle.clone(),
                options.clone(),
                keysym,
                state,
            ),
            NOTIFY_TIMEOUT,
        )?;
    }
    Ok(())
}

fn open_session(restore_token: Option<&str>, interactive: bool) -> OpenOutcome {
    let Ok(conn) = Connection::session_timeout(BUS_TIMEOUT) else {
        return OpenOutcome::Unavailable;
    };
    if conn.name_has_owner(PORTAL_BUS, BUS_TIMEOUT).ok() != Some(true) {
        conn.close();
        return OpenOutcome::Unavailable;
    }

    match create_and_start(&conn, restore_token, interactive) {
        CreateOutcome::Handle(session_handle) => OpenOutcome::Opened(PortalSession {
            conn,
            session_handle,
        }),
        CreateOutcome::Rejected => {
            conn.close();
            OpenOutcome::Rejected
        }
        CreateOutcome::Unavailable => {
            conn.close();
            OpenOutcome::Unavailable
        }
    }
}

fn create_and_start(
    conn: &Connection,
    restore_token: Option<&str>,
    interactive: bool,
) -> CreateOutcome {
    let Some(unique) = conn.unique_name().map(ToOwned::to_owned) else {
        return CreateOutcome::Unavailable;
    };

    // 1. CreateSession
    let create_token = next_token("shelf_create");
    let session_token = next_token("shelf_session");
    let mut create_opts = VarDict::new();
    create_opts.insert("handle_token".to_owned(), Value::Str(create_token.clone()));
    create_opts.insert("session_handle_token".to_owned(), Value::Str(session_token));
    let create_results = match portal_request(
        conn,
        &unique,
        &create_token,
        "CreateSession",
        &(create_opts,),
        RESTORE_TIMEOUT,
    ) {
        RequestOutcome::Ok(results) => results,
        RequestOutcome::Rejected | RequestOutcome::Unavailable => {
            return CreateOutcome::Unavailable;
        }
    };
    let Some(session_handle) = extract_session_handle(&create_results) else {
        return CreateOutcome::Unavailable;
    };

    // 2. SelectDevices (keyboard only, persist until explicitly revoked)
    let select_token = next_token("shelf_select");
    let mut select_opts = VarDict::new();
    select_opts.insert("handle_token".to_owned(), Value::Str(select_token.clone()));
    select_opts.insert("types".to_owned(), Value::U32(DEVICE_KEYBOARD));
    select_opts.insert("persist_mode".to_owned(), Value::U32(PERSIST_UNTIL_REVOKED));
    if let Some(token) = restore_token {
        select_opts.insert("restore_token".to_owned(), Value::Str(token.to_owned()));
    }
    match portal_request(
        conn,
        &unique,
        &select_token,
        "SelectDevices",
        &(session_handle.clone(), select_opts),
        RESTORE_TIMEOUT,
    ) {
        RequestOutcome::Ok(_) => {}
        RequestOutcome::Rejected => {
            close_session_handle(conn, &session_handle);
            return CreateOutcome::Rejected;
        }
        RequestOutcome::Unavailable => {
            close_session_handle(conn, &session_handle);
            return CreateOutcome::Unavailable;
        }
    }

    // 3. Start (bounded short timeout when restoring a saved token)
    let start_token = next_token("shelf_start");
    let mut start_opts = VarDict::new();
    start_opts.insert("handle_token".to_owned(), Value::Str(start_token.clone()));
    let start_timeout = if interactive {
        INTERACTIVE_TIMEOUT
    } else {
        RESTORE_TIMEOUT
    };
    let start_results = match portal_request(
        conn,
        &unique,
        &start_token,
        "Start",
        &(session_handle.clone(), "", start_opts),
        start_timeout,
    ) {
        RequestOutcome::Ok(results) => results,
        RequestOutcome::Rejected => {
            close_session_handle(conn, &session_handle);
            return CreateOutcome::Rejected;
        }
        RequestOutcome::Unavailable => {
            close_session_handle(conn, &session_handle);
            return CreateOutcome::Unavailable;
        }
    };

    if !has_keyboard_device(&start_results) {
        close_session_handle(conn, &session_handle);
        return CreateOutcome::Rejected;
    }

    if let Some(new_token) = start_results.get("restore_token").and_then(Value::as_str)
        && !new_token.is_empty()
        && let Some(path) = token_path()
    {
        drop(write_token_at(&path, new_token));
    }

    CreateOutcome::Handle(session_handle)
}

fn portal_request<A: rune_dbus::EncodeBody>(
    conn: &Connection,
    unique_name: &str,
    handle_token: &str,
    method: &str,
    args: &A,
    wait_timeout: Duration,
) -> RequestOutcome {
    let Some(expected_path) = request_object_path(unique_name, handle_token) else {
        return RequestOutcome::Unavailable;
    };
    let rule = MatchRule::signal()
        .sender(PORTAL_BUS)
        .interface(REQUEST_IFACE)
        .member("Response")
        .path(expected_path.as_str());
    let Ok(mut sub) = conn.subscribe(rule, BUS_TIMEOUT) else {
        return RequestOutcome::Unavailable;
    };

    let returned_path: ObjectPath = match conn.call(
        Some(PORTAL_BUS),
        PORTAL_PATH,
        Some(REMOTE_DESKTOP_IFACE),
        method,
        args,
        BUS_TIMEOUT,
    ) {
        Ok(path) => path,
        Err(_) => {
            conn.unsubscribe(sub);
            return RequestOutcome::Unavailable;
        }
    };

    // Legacy v1 portals may return a Request ObjectPath differing from `expected_path`.
    if returned_path != expected_path {
        let alt_rule = MatchRule::signal()
            .sender(PORTAL_BUS)
            .interface(REQUEST_IFACE)
            .member("Response")
            .path(returned_path.as_str());
        let Ok(alt_sub) = conn.subscribe(alt_rule, BUS_TIMEOUT) else {
            conn.unsubscribe(sub);
            return RequestOutcome::Unavailable;
        };
        conn.unsubscribe(sub);
        sub = alt_sub;
    }

    let sig = conn.wait_signal(sub, Some(wait_timeout), None).ok();
    conn.unsubscribe(sub);
    let Some(sig) = sig else {
        return RequestOutcome::Unavailable;
    };
    let Ok((code, results)): Result<(u32, VarDict), _> = sig.decode_body() else {
        return RequestOutcome::Unavailable;
    };
    if code == 0 {
        RequestOutcome::Ok(results)
    } else {
        RequestOutcome::Rejected
    }
}

fn close_session_handle(conn: &Connection, handle: &ObjectPath) {
    drop(conn.call_noreply(
        Some(PORTAL_BUS),
        handle.as_str(),
        Some(SESSION_IFACE),
        "Close",
        &(),
    ));
}

fn next_token(prefix: &str) -> String {
    let n = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{n}", std::process::id())
}

fn request_object_path(unique_name: &str, handle_token: &str) -> Option<ObjectPath> {
    let sender = unique_name.strip_prefix(':')?.replace('.', "_");
    ObjectPath::new(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
    .ok()
}

fn extract_session_handle(results: &VarDict) -> Option<ObjectPath> {
    let val = results.get("session_handle")?;
    val.as_object_path()
        .cloned()
        .or_else(|| val.as_str().and_then(|s| ObjectPath::new(s).ok()))
}

fn has_keyboard_device(results: &VarDict) -> bool {
    results
        .get("devices")
        .and_then(Value::as_u32)
        .is_some_and(|mask| (mask & DEVICE_KEYBOARD) != 0)
}

fn data_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var("SHELF_DATA_DIR")
        && !override_dir.trim().is_empty()
    {
        return Some(PathBuf::from(override_dir));
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("shelf"));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share/shelf"))
}

fn token_path() -> Option<PathBuf> {
    data_dir().map(|dir| dir.join(TOKEN_FILE_NAME))
}

fn read_saved_token() -> Option<String> {
    token_path().and_then(|path| read_token_at(&path))
}

fn remove_saved_token() {
    if let Some(path) = token_path() {
        remove_token_at(&path);
    }
}

fn remove_token_at(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        // Leave best-effort cleanup silent for platform helper.
    }
}

fn read_token_at(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TOKEN_BYTES {
        return None;
    }
    Some(trimmed.to_owned())
}

#[expect(
    clippy::disallowed_methods,
    reason = "shelf-platform sits below shelf-store in the crate DAG; atomic temp-file + fsync + rename writes the 0600 portal restore token"
)]
fn write_token_at(path: &Path, token: &str) -> io::Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TOKEN_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid remote desktop restore token length",
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{TOKEN_FILE_NAME}.{}.{}.tmp",
        std::process::id(),
        TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    if let Err(err) = file
        .write_all(trimmed.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(fs::remove_file(&tmp_path));
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, path) {
        drop(fs::remove_file(&tmp_path));
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn ctrl_v_keysym_sequence_presses_and_releases_in_order() {
        assert_eq!(
            CTRL_V_KEYSYMS,
            [
                (0xffe3, 1), // Control_L down
                (0x0076, 1), // v down
                (0x0076, 0), // v up
                (0xffe3, 0), // Control_L up
            ]
        );
    }

    #[test]
    fn restore_token_persists_atomically_with_mode_0600() {
        let dir = std::env::temp_dir().join(format!(
            "shelf-portal-token-test-{}-{}",
            std::process::id(),
            TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join(TOKEN_FILE_NAME);
        assert!(write_token_at(&path, "restore-abc-123").is_ok());

        let meta = fs::metadata(&path).expect("token file should exist");
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(read_token_at(&path).as_deref(), Some("restore-abc-123"));

        // Overwrite preserves 0600 and updates content atomically.
        assert!(write_token_at(&path, "restore-xyz-789").is_ok());
        let meta = fs::metadata(&path).expect("updated token file should exist");
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(read_token_at(&path).as_deref(), Some("restore-xyz-789"));

        assert!(write_token_at(&path, "   ").is_err());
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn request_path_and_device_mask_match_portal_spec() {
        let path = request_object_path(":1.42", "shelf_create_1").expect("valid path");
        assert_eq!(
            path.as_str(),
            "/org/freedesktop/portal/desktop/request/1_42/shelf_create_1"
        );

        let mut results = VarDict::new();
        results.insert("devices".to_owned(), Value::U32(1));
        assert!(has_keyboard_device(&results));
        results.insert("devices".to_owned(), Value::U32(2));
        assert!(!has_keyboard_device(&results));
        results.insert("devices".to_owned(), Value::U32(3));
        assert!(has_keyboard_device(&results));
    }

    #[test]
    fn remove_saved_token_clears_revoked_file_and_status_check_skips_mutex() {
        let dir = std::env::temp_dir().join(format!(
            "shelf-portal-revoke-test-{}-{}",
            std::process::id(),
            TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join(TOKEN_FILE_NAME);
        assert!(write_token_at(&path, "revoked-token").is_ok());
        assert_eq!(read_token_at(&path).as_deref(), Some("revoked-token"));

        remove_token_at(&path);
        assert!(!path.exists());
        assert_eq!(read_token_at(&path), None);
        // Removing an already-absent file is a no-op.
        remove_token_at(&path);

        // Holding SESSION on this thread would deadlock if has_active_or_saved_session() locked it.
        let _held = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
        let prev = HAS_ACTIVE_SESSION.swap(true, Ordering::AcqRel);
        let active = has_active_or_saved_session();
        HAS_ACTIVE_SESSION.store(prev, Ordering::Release);
        assert!(active);

        drop(fs::remove_dir_all(&dir));
    }
}
