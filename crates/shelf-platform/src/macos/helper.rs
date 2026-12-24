//! The helper: this same executable, started to read the clipboard once or draw one icon, and then
//! gone.
//!
//! Reading a type can block for two minutes when the app that copied it is stuck, and
//! `NSPasteboard` cannot be read from a second thread: every caller in a process shares one
//! instance whose type cache is not locked. Two threads reading while a third writes crashed in
//! each of three ten-second runs on macOS 27.3. A process has its own instance, does all its AppKit
//! work on its own main thread, and can be killed.
//!
//! Icons are drawn here for the same reason. Apple lists `NSImage` and `NSGraphicsContext` as not
//! thread safe, with one image cache shared by all threads, and Shelf needs icons on background
//! threads while the window's own drawing goes on. A lock around our drawing would not cover that.

#![allow(unsafe_code)]

use std::ffi::{OsString, c_void};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rune_objc::app_kit::{NSPasteboard, NSPasteboardItem};
use rune_objc::cf::NSString;
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{BOOL, NSInteger, from_objc_bool};
use rune_objc::{msg_send, sel};

use crate::macos::clipboard::pasteboard_named;
use crate::macos::icon::{IconOf, draw};
use crate::macos::wire::{Board, Frame, write_frame};
use crate::macos::workspace::frontmost_running_app;
use crate::traits::{
    MAX_REPRESENTATION_BYTES, MissingReason, SHELF_INTERNAL_UTI, is_concealed_uti,
};

/// First argument that turns a process into the helper, by job.
const READ_ARG: &str = "--shelf-read-pasteboard";
const DRAW_ARG: &str = "--shelf-draw-icon";

/// Waits before looking again at an empty clipboard, or at a type with no data yet. An app clears
/// the clipboard first and writes second, and only the clear moves the change count.
const RETRY_AFTER: [Duration; 3] = [
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(200),
];
/// Fresh starts allowed when the clipboard changes during a read.
pub(super) const MAX_ATTEMPTS: usize = 5;

/// `NSPasteboardAccessBehaviorAsk` and `NSPasteboardAccessBehaviorAlwaysDeny`.
const ACCESS_ASK: NSInteger = 1;
const ACCESS_ALWAYS_DENY: NSInteger = 3;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_early: u8) -> i32;
}

/// Whether this executable checks for a helper argument at startup. If it does not, starting it again
/// would start the whole program rather than the helper.
static CAN_SERVE: AtomicBool = AtomicBool::new(false);

pub(super) fn can_serve() -> bool {
    CAN_SERVE.load(Ordering::Relaxed)
}

/// Arguments for a helper reading pasteboard `name`, skipping the first `resume_slot` types if the
/// change count is still `resume_count`.
pub(super) fn read_args(name: &str, resume_count: i64, resume_slot: usize) -> Vec<String> {
    vec![
        READ_ARG.to_owned(),
        name.to_owned(),
        resume_count.to_string(),
        resume_slot.to_string(),
    ]
}

/// Arguments for a helper drawing `icon`.
pub(super) fn draw_args(icon: IconOf<'_>) -> Vec<String> {
    let (kind, of) = match icon {
        IconOf::App(pid) => ("app", pid.to_string()),
        IconOf::File(path) => ("file", path.to_owned()),
    };
    vec![DRAW_ARG.to_owned(), kind.to_owned(), of]
}

/// See [`crate::run_helper_if_requested`].
pub(crate) fn run_if_requested() {
    let mut args = std::env::args_os().skip(1);
    let mut next = || args.next().map(OsString::into_string).and_then(Result::ok);
    let out = &mut io::stdout().lock();
    let served = match next().as_deref() {
        Some(READ_ARG) => autoreleasepool(|| {
            let pb = pasteboard_named(&next()?)?;
            let resume = (next()?.parse().ok()?, next()?.parse().ok()?);
            serve(&pb, resume, out).ok()
        }),
        Some(DRAW_ARG) => autoreleasepool(|| {
            let (kind, of) = (next()?, next()?);
            let png = match kind.as_str() {
                "app" => draw(IconOf::App(of.parse().ok()?)),
                _ => draw(IconOf::File(&of)),
            }?;
            write_frame(out, &Frame::Data(0, png)).ok()
        }),
        _ => {
            CAN_SERVE.store(true, Ordering::Relaxed);
            return;
        }
    };
    std::process::exit(i32::from(served.is_none()));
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
            is_concealed: is_kept_from_history(pb),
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
    for _ in 0..MAX_ATTEMPTS {
        let front_pid = front_pid();
        let mut waits = RETRY_AFTER.into_iter();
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

/// Process ID of the app in front, or 0. AppKit goes on giving its first answer until the main run
/// loop turns, so this turns it.
fn front_pid() -> i32 {
    // SAFETY: The default mode is a constant, and this runs the calling thread's own run loop, for
    // no longer than what is already waiting in it.
    unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, 1) };
    frontmost_running_app().map_or(0, |app| app.process_identifier())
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

/// Whether the app asked for this copy to stay out of clipboard histories. Chromium does for
/// Incognito windows and Safari for private ones, both by giving the copy a few minutes to live, and
/// neither adds a marker. macOS 26 and later say so; before that there is no way to tell.
fn is_kept_from_history(pb: &NSPasteboard) -> bool {
    // SAFETY: `respondsToSelector:` is an `NSObject` method taking a selector.
    let known: BOOL =
        unsafe { msg_send![pb.as_objc_ptr(), respondsToSelector: sel!(_shouldExcludeFromHistory)] };
    if !from_objc_bool(known) {
        return false;
    }
    // SAFETY: Checked above that `pb` responds; the getter takes nothing and returns a `BOOL`.
    let kept: BOOL = unsafe { msg_send![pb.as_objc_ptr(), _shouldExcludeFromHistory] };
    from_objc_bool(kept)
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
