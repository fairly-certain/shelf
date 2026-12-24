//! Bounded subprocess runner for Linux clipboard, workspace, display, and paste helpers.
//!
//! All Linux external process execution (`wl-paste`, `wl-copy`, `xclip`, `hyprctl`, `xprop`,
//! `xrandr`, `wtype`, `xdotool`, `ydotool`) is isolated here with strict timeouts, `/dev/null`
//! detached stdio handling, and `MAX_REPRESENTATION_BYTES` read caps.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::PlatformError;

/// Checks whether an executable `name` exists on the current `PATH`.
#[must_use]
pub(crate) fn command_exists(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

/// Runs `program` with `args`, reads at most `max_bytes` from stdout within `timeout`, and kills
/// the process if it hangs. Returns `Ok(Vec::new())` on non-zero exit (e.g. empty clipboard).
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded Linux helper runner with strict timeout, cap, and joined reader"
)]
pub(crate) fn run_bounded_stdout(
    program: &str,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, PlatformError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| PlatformError::Unavailable(format!("{program} unavailable: {e}")))?;

    let Some(stdout) = child.stdout.take() else {
        drop(child.kill());
        drop(child.wait());
        return Err(PlatformError::Unavailable(format!(
            "{program} had no stdout pipe"
        )));
    };

    let limit = (max_bytes as u64).saturating_add(1);
    let reader = thread::Builder::new()
        .name(format!("shelf-{program}-read"))
        .spawn(move || {
            let mut buf = Vec::new();
            let res = stdout.take(limit).read_to_end(&mut buf);
            res.map(|_| buf)
        })
        .map_err(PlatformError::Io)?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => {
                let bytes = reader
                    .join()
                    .map_err(|_| PlatformError::Unavailable(format!("{program} reader panicked")))?
                    .map_err(PlatformError::Io)?;
                if !status.success() {
                    return Ok(Vec::new());
                }
                if bytes.len() > max_bytes {
                    return Err(PlatformError::InvalidData(format!(
                        "{program} output exceeds {max_bytes} byte limit"
                    )));
                }
                return Ok(bytes);
            }
            None if Instant::now() >= deadline => {
                drop(child.kill());
                drop(child.wait());
                drop(reader.join());
                return Err(PlatformError::Unavailable(format!("{program} timed out")));
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Writes `stdin_bytes` to `program` with stdout/stderr redirected to `/dev/null` (so detached
/// clipboard daemons forked by `wl-copy` or `xclip -i` do not hold pipes open) and waits up to
/// `timeout`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded Linux clipboard writer with /dev/null stdio and timeout"
)]
pub(crate) fn write_detached_stdin(
    program: &str,
    args: &[&str],
    stdin_bytes: &[u8],
    timeout: Duration,
) -> Result<(), PlatformError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| PlatformError::Unavailable(format!("{program} spawn failed: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => {
                return Err(PlatformError::Unavailable(format!(
                    "{program} exited with status {status}"
                )));
            }
            None if Instant::now() >= deadline => {
                drop(child.kill());
                drop(child.wait());
                return Err(PlatformError::Unavailable(format!("{program} timed out")));
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Runs `program` with `args` and `/dev/null` stdio, returning `true` when it exits cleanly within
/// `timeout`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded Linux utility runner with strict timeout"
)]
pub(crate) fn run_status(program: &str, args: &[&str], timeout: Duration) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() >= deadline => {
                drop(child.kill());
                drop(child.wait());
                return false;
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return false,
        }
    }
}
