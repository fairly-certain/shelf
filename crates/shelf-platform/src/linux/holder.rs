//! A background process that keeps one clip on the clipboard after the command that wrote it has
//! exited. It is this same program, started again with [`HOLD_ARG`], and ends when something else
//! is copied.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use rune_transfer::clipboard::ClipboardOffer;

use crate::PlatformError;
use crate::linux::clipboard::offer;

const HOLD_ARG: &str = "--hold-clipboard";
const READY: &str = "ready";

/// Starts a holder for `formats` and returns once it owns the clipboard.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): the holder outlives its parent by design and ends on the next copy"
)]
pub(crate) fn spawn(formats: &[(String, Vec<u8>)]) -> Result<(), PlatformError> {
    // The link, not the path: it still opens after an upgrade has replaced the file.
    let mut child = Command::new("/proc/self/exe")
        .arg(HOLD_ARG)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        write_formats(&mut stdin, formats)?;
    }
    let mut answer = String::new();
    if let Some(stdout) = child.stdout.take() {
        BufReader::new(stdout).read_line(&mut answer)?;
    }
    match answer.trim() {
        READY => Ok(()),
        "" => Err(PlatformError::Unavailable(
            "the process that keeps the clipboard did not start".into(),
        )),
        error => Err(PlatformError::Unavailable(error.to_owned())),
    }
}

/// Becomes the holder, and never returns, when this process was started as one.
pub(crate) fn run_if_asked() {
    if std::env::args_os().nth(1).is_none_or(|arg| arg != HOLD_ARG) {
        return;
    }
    let held = read_formats(&mut std::io::stdin().lock())
        .map_err(PlatformError::from)
        .and_then(|formats| {
            let (lost, wait) = mpsc::channel::<()>();
            // The sender is dropped with the offer, so a lost display ends the wait as well.
            let on_lost = ClipboardOffer::new().on_lost(move || drop(lost));
            offer(formats, on_lost).map(|()| wait)
        });
    let answer = match &held {
        Ok(_) => READY.to_owned(),
        Err(error) => error.to_string(),
    };
    let told = writeln!(std::io::stdout(), "{answer}").is_ok();
    if let Ok(wait) = held
        && told
    {
        wait.recv().ok();
    }
    std::process::exit(0);
}

fn write_formats(to: &mut impl Write, formats: &[(String, Vec<u8>)]) -> std::io::Result<()> {
    for (mime, bytes) in formats {
        writeln!(to, "{} {mime}", bytes.len())?;
        to.write_all(bytes)?;
    }
    to.flush()
}

fn read_formats(from: &mut impl BufRead) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut formats = Vec::new();
    let mut head = String::new();
    while from.read_line(&mut head)? > 0 {
        let (len, mime) = head
            .trim_end()
            .split_once(' ')
            .and_then(|(len, mime)| Some((len.parse::<usize>().ok()?, mime.to_owned())))
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let mut bytes = vec![0; len];
        from.read_exact(&mut bytes)?;
        formats.push((mime, bytes));
        head.clear();
    }
    Ok(formats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_survive_the_pipe() {
        let formats = vec![
            (
                "text/plain;charset=utf-8".to_owned(),
                b"two\nlines\n".to_vec(),
            ),
            ("image/png".to_owned(), vec![0, 10, 255]),
            ("application/x-empty".to_owned(), Vec::new()),
        ];
        let mut pipe = Vec::new();
        write_formats(&mut pipe, &formats).unwrap();
        assert_eq!(read_formats(&mut pipe.as_slice()).unwrap(), formats);
    }
}
