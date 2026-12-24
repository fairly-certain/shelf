//! One Shelf runs in a desktop session, and it is the installed one.
//!
//! Everything that opens Shelf (a shortcut, the app grid, `shelf toggle --spawn`, login) asks for
//! the one service named [`APP_ID`] and never starts the program itself. Starting the program is
//! what replaces a running copy: [`replace_other_programs`].

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rune_dbus::{Connection, DecodeBody, EncodeBody};
use rustix::process::{Pid, Signal, kill_process};

use crate::PlatformError;
use crate::linux::process::output;

/// Shelf's name on the bus, and in its unit and desktop entry.
pub const APP_ID: &str = "dev.fairlycertain.shelf";
/// The desktop portal reads the app's name out of the unit's.
const UNIT: &str = "app-dev.fairlycertain.shelf.service";
const PROGRAM: &str = "shelf-desktop";

const START_WITHIN: Duration = Duration::from_secs(20);
/// How long a copy may take to stop before it is killed.
const STOP_WITHIN: Duration = Duration::from_secs(3);

/// A running Shelf window process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub pid: i32,
    pub program: PathBuf,
    /// Its program has been deleted or replaced since it started.
    pub outdated: bool,
    file: (u64, u64),
    started: u64,
}

/// The Shelf window processes of this desktop session, this one included. Headless runs and other
/// sessions of the same person are left out.
#[must_use]
pub fn copies() -> Vec<Copy> {
    let Some(session) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Vec::new();
    };
    let session = [b"XDG_RUNTIME_DIR=", session.as_encoded_bytes()].concat();
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found: Vec<Copy> = processes
        .filter_map(|entry| copy_at(&entry.ok()?.path(), &session))
        .collect();
    found.sort_by_key(|copy| copy.pid);
    found
}

fn copy_at(process: &Path, session: &[u8]) -> Option<Copy> {
    let pid = process.file_name()?.to_str()?.parse().ok()?;
    // Only a process of the same person can be looked into, so this also skips everyone else's.
    let link = fs::read_link(process.join("exe")).ok()?;
    let link = link.to_str()?;
    let program = Path::new(link.strip_suffix(" (deleted)").unwrap_or(link));
    if program.file_name()? != PROGRAM {
        return None;
    }
    let has = |file: &str, wanted: &dyn Fn(&[u8]) -> bool| {
        fs::read(process.join(file)).is_ok_and(|bytes| bytes.split(|&b| b == 0).any(wanted))
    };
    let is_headless = has("cmdline", &|arg| {
        arg.starts_with(b"--") && arg != b"--hidden"
    });
    if is_headless || !has("environ", &|var| var == session) {
        return None;
    }
    // Through the link this is the file it runs, even one that has been deleted.
    let running = fs::metadata(process.join("exe")).ok()?;
    let file = (running.dev(), running.ino());
    Some(Copy {
        pid,
        program: program.to_owned(),
        outdated: fs::metadata(program).map_or(true, |now| (now.dev(), now.ino()) != file),
        file,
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

/// Stops every running copy that runs another program file than this one: an older version, one
/// whose file is gone, or a development build. Whoever starts last wins, so call this only on the
/// way to becoming the running app. A copy of this same file stays; the launch is handed to it.
pub fn replace_other_programs() {
    let me = this_process();
    let copies = copies();
    let mine = copies.iter().find(|c| c.pid == me).map(|c| c.file);
    stop(copies.into_iter().filter(|c| Some(c.file) != mine));
}

/// Stops every other copy. For a launch that has just become the running app: a copy still there
/// did not answer it.
pub fn stop_other_copies() {
    let me = this_process();
    stop(copies().into_iter().filter(|c| c.pid != me));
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
pub fn start() -> Result<(), PlatformError> {
    let started: Result<u32, _> = ask_bus("StartServiceByName", &(APP_ID, 0_u32));
    started.map(|_| ()).map_err(|why| {
        PlatformError::Unavailable(format!(
            "the {APP_ID} service did not start ({why}); scripts/install-linux.sh sets it up"
        ))
    })
}

fn ask_bus<A: EncodeBody, R: DecodeBody>(question: &str, about: &A) -> rune_dbus::Result<R> {
    const BUS: &str = "org.freedesktop.DBus";
    let connection = Connection::session_timeout(START_WITHIN)?;
    let path = "/org/freedesktop/DBus";
    let answer = connection.call(Some(BUS), path, Some(BUS), question, about, START_WITHIN);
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
    output("systemctl", &["--user", what, UNIT]).is_some()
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
    let pid: u32 = ask_bus("GetConnectionUnixProcessID", &(APP_ID,)).ok()?;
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
    let paths = output("gsettings", &["get", KEYS, "custom-keybindings"])
        .ok_or("GNOME's settings cannot be read")?;
    let mut shortcuts = Vec::new();
    // `['/path/one/', '/path/two/']`
    for path in paths.split('\'').filter(|path| path.starts_with('/')) {
        let get = |key: &str| {
            let place = format!("{KEYS}.custom-keybinding:{path}");
            let value = output("gsettings", &["get", &place, key])?;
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
    let settings = output("gsettings", &["list-recursively", keyboard])?;
    let value = |name: &str| {
        let line = settings
            .lines()
            .find(|l| l.split(' ').nth(1) == Some(name))?;
        line.rsplit(' ').next()?.parse().ok()
    };
    Some((value("delay")?, value("repeat-interval")?))
}

/// How long ago this process was started, to about 10 ms.
///
/// A shortcut's command says this with its request, so that how long a busy machine takes to start
/// a program does not blur when the key went down.
#[must_use]
pub fn started_ms_ago() -> Option<u64> {
    let started = when_started(Path::new("/proc/self"))?;
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    let (seconds, rest) = uptime.split(' ').next()?.split_once('.')?;
    let now = seconds.parse::<u64>().ok()? * 100 + rest.parse::<u64>().ok()?;
    Some(now.saturating_sub(started) * 10)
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
        let before = started_ms_ago().unwrap();
        std::thread::park_timeout(Duration::from_millis(50));
        let passed = started_ms_ago().unwrap() - before;
        assert!((30..5_000).contains(&passed), "{passed}");
    }
}
