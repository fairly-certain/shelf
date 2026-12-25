//! Runs the paste tools (`wtype`, `xdotool`, `ydotool`) and the desktop's settings tools, each with
//! a strict time limit.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const FAST_POLL_INTERVAL: Duration = Duration::from_millis(1);
const SLOW_POLL_INTERVAL: Duration = Duration::from_millis(5);
const FAST_POLL_WINDOW: Duration = Duration::from_millis(15);

fn poll_interval(elapsed: Duration) -> Duration {
    if elapsed < FAST_POLL_WINDOW {
        FAST_POLL_INTERVAL
    } else {
        SLOW_POLL_INTERVAL
    }
}

/// Checks whether an executable `name` exists on the current `PATH`.
#[must_use]
pub(crate) fn command_exists(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

/// Runs `program`, returning `true` when it exits cleanly within `timeout`.
pub(crate) fn run_status(program: &str, args: &[&str], timeout: Duration) -> bool {
    run(program, args, Stdio::null(), timeout).is_some()
}

/// What `program` printed, when it ran and succeeded. For tools that print a few lines: more than a
/// pipe holds would keep them from ending within `timeout`.
pub(crate) fn output(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut printed = Vec::new();
    run(program, args, Stdio::piped(), timeout)?
        .stdout?
        .read_to_end(&mut printed)
        .ok()?;
    Some(String::from_utf8_lossy(&printed).into_owned())
}

/// The ended process if it succeeded. One that takes longer than `timeout` is stopped.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded Linux utility runner with strict timeout"
)]
fn run(program: &str, args: &[&str], stdout: Stdio, timeout: Duration) -> Option<Child> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    let deadline = started + timeout;
    loop {
        match child.try_wait() {
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    drop(child.kill());
                    drop(child.wait());
                    return None;
                }
                let sleep_for = poll_interval(now.saturating_duration_since(started))
                    .min(deadline.saturating_duration_since(now));
                thread::sleep(sleep_for);
            }
            Ok(Some(status)) => return status.success().then_some(child),
            Err(_) => {
                drop(child.kill());
                drop(child.wait());
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_that_hangs_is_stopped() {
        let short = Duration::from_millis(100);
        let long = Duration::from_secs(20);
        assert_eq!(output("echo", &["hello"], long).unwrap(), "hello\n");
        assert_eq!(output("false", &[], long), None);
        assert_eq!(output("sleep", &["30"], short), None);
        assert!(!run_status("sleep", &["30"], short));
    }

    #[test]
    fn adaptive_poll_interval_ramps_from_1ms_to_5ms() {
        assert_eq!(poll_interval(Duration::ZERO), FAST_POLL_INTERVAL);
        assert_eq!(poll_interval(Duration::from_millis(14)), FAST_POLL_INTERVAL);
        assert_eq!(poll_interval(Duration::from_millis(15)), SLOW_POLL_INTERVAL);
        assert_eq!(
            poll_interval(Duration::from_millis(100)),
            SLOW_POLL_INTERVAL
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): verifies fast command exit latency"
    )]
    fn fast_command_exits_without_excessive_poll_delay() {
        let started = Instant::now();
        assert!(run_status("true", &[], Duration::from_secs(5)));
        assert!(started.elapsed() < Duration::from_millis(250));
    }
}
