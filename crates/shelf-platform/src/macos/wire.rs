//! Frames the clipboard helper writes to its parent over a pipe, little-endian.
//!
//! Both ends are the same executable, so there is no versioning beyond [`MAGIC`], which catches an
//! app replaced on disk while the old one is still running.

use std::io::{self, Read, Write};

use crate::traits::{MAX_REPRESENTATION_BYTES, MissingReason};

const MAGIC: u32 = 0x5348_4C31;
/// Longest type name and largest item or type count accepted, so a bad frame cannot ask for
/// unbounded memory.
const MAX_NAME_BYTES: usize = 64 * 1024;
const MAX_ENTRIES: usize = 1_000_000;

/// What is on the clipboard, before any bytes are read.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Board {
    pub(super) change_count: i64,
    /// Type names per item, in order. A type's "slot" is its position across all items.
    pub(super) layout: Vec<Vec<String>>,
    pub(super) is_internal: bool,
    pub(super) is_concealed: bool,
    pub(super) is_denied: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Frame {
    /// Starts a read. One with a different [`Board`] replaces everything sent before it.
    Board {
        board: Board,
        front_pid: i32,
    },
    /// About to ask the source app for this slot, which is where a stuck app blocks.
    Begin(u32),
    Data(u32, Vec<u8>),
    Missing(u32, MissingReason),
    /// Finished, and the clipboard did not change meanwhile.
    End,
    /// Gave up: the clipboard changed during every attempt.
    Unstable,
}

pub(super) fn write_frame(out: &mut impl Write, frame: &Frame) -> io::Result<()> {
    match frame {
        Frame::Board { board, front_pid } => {
            out.write_all(b"H")?;
            put_u32(out, MAGIC)?;
            out.write_all(&board.change_count.to_le_bytes())?;
            out.write_all(&front_pid.to_le_bytes())?;
            out.write_all(&[
                u8::from(board.is_internal),
                u8::from(board.is_concealed),
                u8::from(board.is_denied),
            ])?;
            put_len(out, board.layout.len())?;
            for item in &board.layout {
                put_len(out, item.len())?;
                for uti in item {
                    put_len(out, uti.len())?;
                    out.write_all(uti.as_bytes())?;
                }
            }
        }
        Frame::Begin(slot) => {
            out.write_all(b"B")?;
            put_u32(out, *slot)?;
        }
        Frame::Data(slot, bytes) => {
            out.write_all(b"D")?;
            put_u32(out, *slot)?;
            put_len(out, bytes.len())?;
            out.write_all(bytes)?;
        }
        Frame::Missing(slot, reason) => {
            let (code, size) = match reason {
                MissingReason::TooLarge { byte_size } => (0u8, byte_size.unwrap_or(0)),
                MissingReason::TimedOut => (1, 0),
                MissingReason::Denied => (2, 0),
                MissingReason::NotProvided => (3, 0),
            };
            out.write_all(b"M")?;
            put_u32(out, *slot)?;
            out.write_all(&[code])?;
            out.write_all(&size.to_le_bytes())?;
        }
        Frame::End => out.write_all(b"E")?,
        Frame::Unstable => out.write_all(b"U")?,
    }
    out.flush()
}

pub(super) fn read_frame(input: &mut impl Read) -> io::Result<Frame> {
    let [tag] = take(input)?;
    Ok(match tag {
        b'H' => {
            if get_u32(input)? != MAGIC {
                return Err(bad("clipboard helper is a different version"));
            }
            let change_count = i64::from_le_bytes(take(input)?);
            let front_pid = i32::from_le_bytes(take(input)?);
            let [internal, concealed, denied] = take(input)?;
            let mut layout = Vec::new();
            for _ in 0..get_len(input, MAX_ENTRIES)? {
                let mut item = Vec::new();
                for _ in 0..get_len(input, MAX_ENTRIES)? {
                    let name = get_bytes(input, MAX_NAME_BYTES)?;
                    item.push(String::from_utf8_lossy(&name).into_owned());
                }
                layout.push(item);
            }
            Frame::Board {
                board: Board {
                    change_count,
                    layout,
                    is_internal: internal != 0,
                    is_concealed: concealed != 0,
                    is_denied: denied != 0,
                },
                front_pid,
            }
        }
        b'B' => Frame::Begin(get_u32(input)?),
        b'D' => {
            let slot = get_u32(input)?;
            Frame::Data(slot, get_bytes(input, MAX_REPRESENTATION_BYTES)?)
        }
        b'M' => {
            let slot = get_u32(input)?;
            let [code] = take(input)?;
            let size = u64::from_le_bytes(take(input)?);
            let reason = match code {
                0 => MissingReason::TooLarge {
                    byte_size: (size > 0).then_some(size),
                },
                1 => MissingReason::TimedOut,
                2 => MissingReason::Denied,
                3 => MissingReason::NotProvided,
                _ => return Err(bad("unknown missing reason")),
            };
            Frame::Missing(slot, reason)
        }
        b'E' => Frame::End,
        b'U' => Frame::Unstable,
        _ => return Err(bad("unknown clipboard helper frame")),
    })
}

fn bad(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn put_u32(out: &mut impl Write, value: u32) -> io::Result<()> {
    out.write_all(&value.to_le_bytes())
}

fn put_len(out: &mut impl Write, len: usize) -> io::Result<()> {
    put_u32(
        out,
        u32::try_from(len).map_err(|_| bad("length over 4 GiB"))?,
    )
}

fn take<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

fn get_u32(input: &mut impl Read) -> io::Result<u32> {
    Ok(u32::from_le_bytes(take(input)?))
}

fn get_len(input: &mut impl Read, max: usize) -> io::Result<usize> {
    let len = usize::try_from(get_u32(input)?).map_err(|_| bad("length overflow"))?;
    if len > max {
        return Err(bad("length over limit"));
    }
    Ok(len)
}

fn get_bytes(input: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let len = get_len(input, max)?;
    let mut buf = vec![0u8; len];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_bad_input_is_an_error() {
        let frames = [
            Frame::Board {
                board: Board {
                    change_count: -7,
                    layout: vec![vec!["a".into(), "é".into()], vec![]],
                    is_internal: false,
                    is_concealed: true,
                    is_denied: false,
                },
                front_pid: 42,
            },
            Frame::Begin(1),
            Frame::Data(1, b"bytes".to_vec()),
            Frame::Missing(
                2,
                MissingReason::TooLarge {
                    byte_size: Some(1 << 33),
                },
            ),
            Frame::Missing(3, MissingReason::Denied),
            Frame::End,
            Frame::Unstable,
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            write_frame(&mut wire, frame).unwrap();
        }
        let mut input = wire.as_slice();
        for frame in &frames {
            assert_eq!(&read_frame(&mut input).unwrap(), frame);
        }
        assert!(read_frame(&mut input).is_err(), "end of pipe");
        assert!(read_frame(&mut &b"H\0\0\0\0"[..]).is_err(), "wrong magic");
        assert!(
            read_frame(&mut &b"D\0\0\0\0\xff\xff\xff\xff"[..]).is_err(),
            "length over the cap"
        );
    }
}
