//! One Shelf runs in a desktop session, and it is the installed one.
//!
//! Everything that opens Shelf (a shortcut, the app grid, `shelf toggle --spawn`, login) asks for
//! the one service named [`APP_ID`] and never starts the program itself. Only that service, which
//! the installer starts with [`SERVICE_FLAG`], stops a copy that is already running. Any other
//! start of the program, such as `cargo run`, hands over to the service: [`become_the_app`].
//!
//! A program with a `SHELF_DATA_DIR` of its own has nothing to do with the installed one. It has
//! another name, and neither sees the other.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rune_dbus::{Connection, DecodeBody, EncodeBody, Value};
use rustix::process::{Pid, Signal, kill_process};

use crate::PlatformError;
use crate::linux::keys::ms_since_boot;
use crate::linux::process::{output, run_status};

/// Shelf's name on the bus, and in its unit and desktop entry.
pub const APP_ID: &str = "dev.fairlycertain.shelf";
/// The desktop portal reads the app's name out of the unit's.
const UNIT: &str = "app-dev.fairlycertain.shelf.service";
const PROGRAM: &str = "shelf-desktop";
/// What the unit starts the program with, and nothing else does.
const SERVICE_FLAG: &str = "--service";
const DATA_DIR: &str = "SHELF_DATA_DIR";

const START_WITHIN: Duration = Duration::from_secs(20);
/// How long a copy may take to stop before it is killed.
const STOP_WITHIN: Duration = Duration::from_secs(3);
/// How long a settings tool may take. They answer in a few hundredths of a second.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);

/// A running Shelf window process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub pid: i32,
    pub program: PathBuf,
    /// Its program has been deleted or replaced since it started.
    pub outdated: bool,
    started: u64,
}

/// The app's name on the bus: another for each `SHELF_DATA_DIR`.
fn bus_name() -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    own_data_dir().map_or_else(
        || APP_ID.to_owned(),
        |dir| {
            let mut hash = DefaultHasher::new();
            dir.hash(&mut hash);
            format!("{APP_ID}.data{:x}", hash.finish())
        },
    )
}

fn own_data_dir() -> Option<std::ffi::OsString> {
    std::env::var_os(DATA_DIR).filter(|dir| !dir.is_empty())
}

/// The Shelf window processes of this desktop session with the same store, this one included.
/// Headless runs and other sessions of the same person are left out.
#[must_use]
pub fn copies() -> Vec<Copy> {
    let Some(session) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Vec::new();
    };
    let session = [b"XDG_RUNTIME_DIR=", session.as_encoded_bytes()].concat();
    let store = own_data_dir().unwrap_or_default();
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found: Vec<Copy> = processes
        .filter_map(|entry| copy_at(&entry.ok()?.path(), &session, store.as_encoded_bytes()))
        .collect();
    found.sort_by_key(|copy| copy.pid);
    found
}

fn copy_at(process: &Path, session: &[u8], store: &[u8]) -> Option<Copy> {
    let pid = process.file_name()?.to_str()?.parse().ok()?;
    // Only a process of the same person can be looked into, so this also skips everyone else's.
    let link = fs::read_link(process.join("exe")).ok()?;
    let link = link.to_str()?;
    let program = Path::new(link.strip_suffix(" (deleted)").unwrap_or(link));
    if program.file_name()? != PROGRAM {
        return None;
    }
    let words = |file: &str| fs::read(process.join(file)).ok();
    let is_headless = words("cmdline")?
        .split(|&b| b == 0)
        .any(|arg| arg.starts_with(b"--") && arg != b"--hidden" && arg != SERVICE_FLAG.as_bytes());
    let environment = words("environ")?;
    let mut variables = environment.split(|&b| b == 0);
    let its_store = variables
        .clone()
        .find_map(|var| var.strip_prefix(DATA_DIR.as_bytes())?.strip_prefix(b"="))
        .unwrap_or_default();
    if is_headless || its_store != store || !variables.any(|var| var == session) {
        return None;
    }
    // Through the link this is the file it runs, even one that has been deleted.
    let running = fs::metadata(process.join("exe")).ok()?;
    let file = (running.dev(), running.ino());
    Some(Copy {
        pid,
        program: program.to_owned(),
        outdated: fs::metadata(program).map_or(true, |now| (now.dev(), now.ino()) != file),
        started: when_started(process)?,
    })
}

/// When a process started, in hundredths of a second since boot. `None` once it has ended and let
/// go of its files and sockets, even if its parent has not taken note of that yet.
fn when_started(process: &Path) -> Option<u64> {
    let stat = fs::read_to_string(process.join("stat")).ok()?;
    // Fields are counted after the program's name, which is in brackets and may hold spaces. Linux
    // counts in hundredths here on every machine it runs on.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    (state != "Z" && state != "X").then(|| fields.nth(18)?.parse().ok())?
}

/// Makes this process the running app, or returns false when there is one, which has then been told
/// of this launch. `claim` takes the app's name, or hands the launch to whoever has it.
///
/// The service stops any other copy: an older version, one whose program file is gone, or a build
/// that was started while the service was not running. Their shortcuts and sockets go with them.
pub fn become_the_app(claim: impl Fn(&str) -> bool) -> bool {
    if std::env::args().any(|arg| arg == SERVICE_FLAG) {
        let me = this_process();
        stop(copies().into_iter().filter(|copy| copy.pid != me));
        return claim(&bus_name());
    }
    // Fails where nothing is installed. This program is then as good as any.
    let is_installed = start().is_ok();
    let first = claim(&bus_name());
    if !first {
        let whose = if is_installed { "installed" } else { "running" };
        eprintln!(
            "shelf-desktop: opened the {whose} Shelf instead; set {DATA_DIR} to run this one"
        );
    }
    first
}

fn this_process() -> i32 {
    i32::try_from(std::process::id()).unwrap_or(-1)
}

/// Returns once they have gone, and with them their shortcut and sockets.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): waits for another process, before this one has a window"
)]
fn stop(copies: impl Iterator<Item = Copy>) {
    let signal = |pid: i32, signal: Signal| {
        if let Some(pid) = Pid::from_raw(pid) {
            kill_process(pid, signal).ok();
        }
    };
    let stopping: Vec<Copy> = copies.collect();
    for copy in &stopping {
        signal(copy.pid, Signal::TERM);
    }
    let deadline = Instant::now() + STOP_WITHIN;
    // The process ID alone could by now be someone else's.
    let is_there =
        |copy: &Copy| when_started(Path::new(&format!("/proc/{}", copy.pid))) == Some(copy.started);
    for copy in &stopping {
        while is_there(copy) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if is_there(copy) {
            signal(copy.pid, Signal::KILL);
        }
    }
}

/// Starts the service if it is not running, and returns once it has taken its name on the bus.
///
/// With a `SHELF_DATA_DIR` there is no service to start: whoever wants that app runs it.
pub fn start() -> Result<(), PlatformError> {
    if own_data_dir().is_some() {
        return Err(PlatformError::Unavailable(format!(
            "with {DATA_DIR} set, start shelf-desktop yourself"
        )));
    }
    let started: Result<u32, _> = ask_bus("StartServiceByName", &(APP_ID, 0_u32));
    started.map(|_| ()).map_err(|why| {
        PlatformError::Unavailable(format!(
            "the {APP_ID} service did not start ({why}); scripts/install-linux.sh sets it up"
        ))
    })
}

fn ask_bus<A: EncodeBody, R: DecodeBody>(question: &str, about: &A) -> rune_dbus::Result<R> {
    const BUS: &str = "org.freedesktop.DBus";
    ask(
        BUS,
        ("/org/freedesktop/DBus", BUS),
        question,
        about,
        START_WITHIN,
    )
}

fn ask<A: EncodeBody, R: DecodeBody>(
    whom: &str,
    (path, interface): (&str, &str),
    question: &str,
    about: &A,
    within: Duration,
) -> rune_dbus::Result<R> {
    let connection = Connection::session_timeout(within)?;
    let answer = connection.call(Some(whom), path, Some(interface), question, about, within);
    connection.close();
    answer
}

/// Whether systemd starts Shelf at login.
#[must_use]
pub fn starts_at_login() -> bool {
    config_dir().is_some_and(|dir| {
        dir.join("systemd/user/graphical-session.target.wants")
            .join(UNIT)
            .symlink_metadata()
            .is_ok()
    })
}

pub fn start_at_login(on: bool) -> bool {
    let what = if on { "enable" } else { "disable" };
    run_status("systemctl", &["--user", what, UNIT], START_WITHIN)
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))
}

/// The process that serves the app's name on the bus. That one is the app.
#[must_use]
pub fn service_pid() -> Option<i32> {
    let pid: u32 = ask_bus("GetConnectionUnixProcessID", &(bus_name(),)).ok()?;
    i32::try_from(pid).ok()
}

/// Whether this session runs GNOME, also when asked from outside it, as over SSH.
#[must_use]
pub fn session_is_gnome() -> bool {
    ask_bus("NameHasOwner", &("org.gnome.Shell",)).unwrap_or(false)
}

/// The keys for which GNOME runs `shelf toggle`, such as `Ctrl+Shift+B`, or why there are none.
///
/// GNOME runs them from its settings, so they work whether or not Shelf is running, and no copy of
/// Shelf can hold them.
pub fn command_shortcuts() -> Result<Vec<String>, String> {
    const KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
    let paths =
        gsettings(&["get", KEYS, "custom-keybindings"]).ok_or("GNOME's settings cannot be read")?;
    let mut shortcuts = Vec::new();
    // `['/path/one/', '/path/two/']`
    for path in paths.split('\'').filter(|path| path.starts_with('/')) {
        let get = |key: &str| {
            let place = format!("{KEYS}.custom-keybinding:{path}");
            let value = gsettings(&["get", &place, key])?;
            Some(value.trim().trim_matches('\'').to_owned())
        };
        let command = get("command").unwrap_or_default();
        let mut words = command.split(' ');
        let program = Path::new(words.next().unwrap_or_default());
        if program.file_name().is_none_or(|name| name != "shelf") || words.next() != Some("toggle")
        {
            continue;
        }
        if !program.is_file() {
            return Err(format!("GNOME runs {command}, which does not exist"));
        }
        shortcuts.extend(get("binding").as_deref().and_then(readable));
    }
    if shortcuts.is_empty() {
        return Err("no GNOME custom shortcut runs shelf toggle".to_owned());
    }
    match ask_bus("NameHasOwner", &("org.gnome.SettingsDaemon.MediaKeys",)) {
        Ok(true) => Ok(shortcuts),
        _ => Err("GNOME's shortcut service, gsd-media-keys, is not running".to_owned()),
    }
}

fn gsettings(ask: &[&str]) -> Option<String> {
    output("gsettings", ask, ANSWER_WITHIN)
}

/// Leaves GNOME's overview, which gives no window the keyboard. Does nothing if it is not shown.
pub fn leave_overview() {
    const SHELL: &str = "org.gnome.Shell";
    let shown = (SHELL, "OverviewActive", Value::Bool(false));
    let to = ("/org/gnome/Shell", "org.freedesktop.DBus.Properties");
    drop(ask::<_, ()>(SHELL, to, "Set", &shown, ANSWER_WITHIN));
}

/// `<Shift><Control>b` as `Ctrl+Shift+B`.
fn readable(binding: &str) -> Option<String> {
    let (modifiers, key) = binding.rsplit_once('>').unwrap_or(("", binding));
    if key.is_empty() {
        return None;
    }
    let has = |name: &str| modifiers.contains(&format!("<{name}"));
    let mut words: Vec<&str> = [
        ("Super", "Super"),
        ("Control", "Ctrl"),
        ("Primary", "Ctrl"),
        ("Alt", "Alt"),
        ("Shift", "Shift"),
    ]
    .into_iter()
    .filter(|(name, _)| has(name))
    .map(|(_, word)| word)
    .collect();
    let key = match key.len() {
        1 => key.to_uppercase(),
        _ => key.to_owned(),
    };
    words.push(&key);
    Some(words.join("+"))
}

/// When a held key first repeats, and how often after that, in milliseconds.
#[must_use]
pub fn key_repeat() -> Option<(u64, u64)> {
    let keyboard = "org.gnome.desktop.peripherals.keyboard";
    let settings = gsettings(&["list-recursively", keyboard])?;
    let value = |name: &str| {
        let line = settings
            .lines()
            .find(|l| l.split(' ').nth(1) == Some(name))?;
        line.rsplit(' ').next()?.parse().ok()
    };
    Some((value("delay")?, value("repeat-interval")?))
}

/// When this process was started, in milliseconds since the machine was. Linux counts in hundredths
/// of a second. This is the end of the one it started in, so after the key that started it.
///
/// A shortcut's command says this with its request, so that how long a busy machine takes to start
/// a program does not blur when the key went down.
#[must_use]
pub fn started_at_ms() -> u64 {
    when_started(Path::new("/proc/self"))
        .map_or_else(ms_since_boot, |hundredths| (hundredths + 1) * 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_read_as_people_write_them() {
        assert_eq!(readable("<Shift><Control>b").unwrap(), "Ctrl+Shift+B");
        let toshy = readable("<Control><Alt><Shift>F9").unwrap();
        assert_eq!(toshy, "Ctrl+Alt+Shift+F9");
        assert_eq!(readable("F9").unwrap(), "F9");
        assert_eq!(readable(""), None);
    }

    #[test]
    fn this_test_is_no_copy_of_shelf_and_knows_when_it_started() {
        let me = this_process();
        assert!(copies().iter().all(|copy| copy.pid != me));
        let started = started_at_ms();
        std::thread::park_timeout(Duration::from_millis(50));
        assert_eq!(started_at_ms(), started);
        let passed = ms_since_boot() - started;
        assert!((30..600_000).contains(&passed), "{passed}");
    }
}
