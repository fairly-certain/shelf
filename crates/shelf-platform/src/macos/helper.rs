//! The clipboard helper: this same executable, started for one read and then gone.
//!
//! Reading a type can block for two minutes when the app that copied it is stuck, and
//! `NSPasteboard` cannot be read from a second thread: every caller in a process shares one
//! instance whose type cache is not locked. Two threads reading while a third writes crashed in
//! each of three ten-second runs on macOS 27.3. A process has its own instance, does all its AppKit
//! work on its own main thread, and can be killed.

#![allow(unsafe_code)]

use std::ffi::OsString;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rune_objc::app_kit::{NSPasteboard, NSPasteboardItem};
use rune_objc::cf::NSString;
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{BOOL, NSInteger, from_objc_bool};
use rune_objc::{msg_send, sel};

use crate::macos::clipboard::pasteboard_named;
use crate::macos::wire::{Board, Frame, write_frame};
use crate::macos::workspace::frontmost_running_app;
use crate::traits::{
    MAX_REPRESENTATION_BYTES, MissingReason, SHELF_INTERNAL_UTI, is_concealed_uti,
};

/// First argument that turns a process into the helper.
const HELPER_ARG: &str = "--shelf-read-pasteboard";

/// Waits before looking again at an empty clipboard, or at a type with no data yet. An app clears
/// the clipboard first and writes second, and only the clear moves the change count.
const RETRY_AFTER: [Duration; 3] = [
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(200),
];
/// Fresh starts allowed when the clipboard changes during a read.
const MAX_ATTEMPTS: usize = 5;

/// `NSPasteboardAccessBehaviorAsk` and `NSPasteboardAccessBehaviorAlwaysDeny`.
const ACCESS_ASK: NSInteger = 1;
const ACCESS_ALWAYS_DENY: NSInteger = 3;

/// Whether this executable checks for [`HELPER_ARG`] at startup. If it does not, starting it again
/// would start the whole program rather than the helper.
static CAN_SERVE: AtomicBool = AtomicBool::new(false);

pub(super) fn can_serve() -> bool {
    CAN_SERVE.load(Ordering::Relaxed)
}

/// Arguments for a helper reading pasteboard `name`, skipping the first `resume_slot` types if the
/// change count is still `resume_count`.
pub(super) fn helper_args(name: &str, resume_count: i64, resume_slot: usize) -> [String; 4] {
    [
        HELPER_ARG.to_owned(),
        name.to_owned(),
        resume_count.to_string(),
        resume_slot.to_string(),
    ]
}

/// See [`crate::run_helper_if_requested`].
pub(crate) fn run_if_requested() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|arg| arg != HELPER_ARG) {
        CAN_SERVE.store(true, Ordering::Relaxed);
        return;
    }
    let mut next = || args.next().map(OsString::into_string).and_then(Result::ok);
    let request = (|| {
        Some((
            next()?,
            next()?.parse::<i64>().ok()?,
            next()?.parse::<u32>().ok()?,
        ))
    })();
    let served = request.is_some_and(|(name, count, slot)| {
        autoreleasepool(|| {
            pasteboard_named(&name)
                .is_some_and(|pb| serve(&pb, (count, slot), &mut io::stdout().lock()).is_ok())
        })
    });
    std::process::exit(i32::from(!served));
}

/// A listing of the clipboard, holding the live items so their bytes can be asked for.
struct Listing {
    board: Board,
    slots: Vec<(Retained<NSPasteboardItem>, NSString)>,
}

impl Listing {
    /// Lists type names. Asks no app for data.
    fn open(pb: &NSPasteboard) -> Self {
        let mut board = Board {
            change_count: i64::try_from(pb.change_count()).unwrap_or(0),
            is_denied: access_behavior(pb) == ACCESS_ALWAYS_DENY,
            ..Board::default()
        };
        let mut slots = Vec::new();
        for raw_item in pb
            .pasteboard_items()
            .map(|a| a.to_vec())
            .unwrap_or_default()
        {
            // SAFETY: Every element of `-[NSPasteboard pasteboardItems]` is an `NSPasteboardItem`.
            let item = unsafe { raw_item.cast::<NSPasteboardItem>() };
            let mut names = Vec::new();
            for raw_uti in item.types().to_vec() {
                // SAFETY: Every element of `-[NSPasteboardItem types]` is an `NSString`.
                let Some(uti) = (unsafe { NSString::retain_ptr(raw_uti.as_ptr()) }) else {
                    continue;
                };
                let name = uti.to_string_utf8();
                board.is_internal |= name == SHELF_INTERNAL_UTI;
                board.is_concealed |= is_concealed_uti(&name);
                names.push(name);
                slots.push((item.clone(), uti));
            }
            board.layout.push(names);
        }
        Self { board, slots }
    }
}

/// Reads the clipboard once and reports a result that did not change underneath it.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): a one-shot helper process waiting for another app to finish writing"
)]
fn serve(pb: &NSPasteboard, resume: (i64, u32), out: &mut impl Write) -> io::Result<()> {
    let front_pid = frontmost_running_app().map_or(0, |app| app.process_identifier());
    let mut waits = RETRY_AFTER.into_iter();

    for _ in 0..MAX_ATTEMPTS {
        let mut listing = Listing::open(pb);
        while listing.slots.is_empty()
            && !listing.board.is_denied
            && let Some(wait) = waits.next()
        {
            std::thread::sleep(wait);
            listing = Listing::open(pb);
        }
        let board = listing.board.clone();
        write_frame(
            out,
            &Frame::Board {
                board: board.clone(),
                front_pid,
            },
        )?;
        if board.is_internal || board.is_concealed || board.is_denied || listing.slots.is_empty() {
            return write_frame(out, &Frame::End);
        }

        let first = if resume.0 == board.change_count {
            resume.1
        } else {
            0
        };
        let mut unfilled = Vec::new();
        for slot in (0u32..).take(listing.slots.len()).filter(|s| *s >= first) {
            if !send_slot(pb, &listing, slot, out)? {
                unfilled.push(slot);
            }
        }

        // A type can be declared before its data is set, again without moving the change count.
        let mut now = Listing::open(pb);
        while !unfilled.is_empty()
            && now.board == board
            && let Some(wait) = waits.next()
        {
            std::thread::sleep(wait);
            now = Listing::open(pb);
            if now.board == board {
                let mut still = Vec::new();
                for slot in unfilled {
                    if !send_slot(pb, &now, slot, out)? {
                        still.push(slot);
                    }
                }
                unfilled = still;
                now = Listing::open(pb);
            }
        }
        if now.board == board {
            return write_frame(out, &Frame::End);
        }
    }
    write_frame(out, &Frame::Unstable)
}

/// Asks for one type and reports it. Returns `false` when the source app had nothing for it.
fn send_slot(
    pb: &NSPasteboard,
    listing: &Listing,
    slot: u32,
    out: &mut impl Write,
) -> io::Result<bool> {
    let Some((item, uti)) = usize::try_from(slot)
        .ok()
        .and_then(|at| listing.slots.get(at))
    else {
        return Ok(true);
    };
    write_frame(out, &Frame::Begin(slot))?;
    autoreleasepool(|| {
        let frame = match item.data_for_type(uti) {
            Some(data) if data.len() > MAX_REPRESENTATION_BYTES => Frame::Missing(
                slot,
                MissingReason::TooLarge {
                    byte_size: u64::try_from(data.len()).ok(),
                },
            ),
            Some(data) => Frame::Data(slot, data.to_vec()),
            None if matches!(access_behavior(pb), ACCESS_ASK | ACCESS_ALWAYS_DENY) => {
                Frame::Missing(slot, MissingReason::Denied)
            }
            None => Frame::Missing(slot, MissingReason::NotProvided),
        };
        write_frame(out, &frame)?;
        Ok(frame != Frame::Missing(slot, MissingReason::NotProvided))
    })
}

/// `-[NSPasteboard accessBehavior]`, or 0 (default) before macOS 15.4.
fn access_behavior(pb: &NSPasteboard) -> NSInteger {
    // SAFETY: `respondsToSelector:` is an `NSObject` method taking a selector.
    let known: BOOL =
        unsafe { msg_send![pb.as_objc_ptr(), respondsToSelector: sel!(accessBehavior)] };
    if !from_objc_bool(known) {
        return 0;
    }
    // SAFETY: Checked above that `pb` responds; the getter returns an `NSInteger` enum.
    unsafe { msg_send![pb.as_objc_ptr(), accessBehavior] }
}
