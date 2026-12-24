//! Runs the paste tools (`wtype`, `xdotool`, `ydotool`) with a strict time limit, and asks the
//! desktop's settings tools.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Checks whether an executable `name` exists on the current `PATH`.
#[must_use]
pub(crate) fn command_exists(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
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

/// What `program` printed, when it ran and succeeded.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): settings tools that answer and exit at once"
)]
pub(crate) fn output(program: &str, args: &[&str]) -> Option<String> {
    let done = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    done.status
        .success()
        .then(|| String::from_utf8_lossy(&done.stdout).into_owned())
}
