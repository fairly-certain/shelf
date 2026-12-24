//! The Linux clipboard, read and written in process through Rune (Wayland data-control where the
//! compositor has it, X11 elsewhere, which on GNOME is Mutter's mirror of the same clipboard).
//!
//! No `wl-paste`, `wl-copy` or `xclip`: on GNOME `wl-paste` takes the keyboard focus on every call.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rune_transfer::clipboard::watch::is_wayland_focused_active;
use rune_transfer::clipboard::{
    ClipboardOffer, ClipboardSubscription, MAX_FORMAT_BYTES, clipboard_available_formats,
    clipboard_read_format, clipboard_write_formats, on_changed, revision,
};

use crate::linux::holder;
use crate::linux::marks::{self, Marked};
use crate::linux::mime::{
    CONCEALED_UTI, MIME_GNOME_FILES, MIME_TEXT, MIME_URI_LIST, SHELF_INTERNAL_MIME, UTI_FILE,
    UTI_TEXT, UTI_URL, formats_to_read, is_concealed, is_internal, is_plain_text, mime_for_uti,
    parse_uri_list, path_from_file_url,
};
use crate::linux::workspace::LinuxWorkspace;
use crate::{
    ActiveAppBackend, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot, PlatformError,
};

/// How often a read is tried when nothing arrives.
const READ_ATTEMPTS: usize = 2;
/// How many times a read starts again because something else was copied. When it gives up, the last
/// of those copies has already asked for a read of its own.
const MAX_INTERRUPTIONS: usize = 5;
/// How soon after its app closes a password is back on the clipboard without its marker. GNOME
/// takes about a millisecond.
const COMES_BACK_WITHIN: Duration = Duration::from_secs(2);

/// The system clipboard. Safe to call from any thread. A stuck source app holds a read for about
/// two seconds per format, twice over, so do not read on the UI thread.
#[derive(Clone)]
pub struct LinuxClipboard {
    memory: Arc<Mutex<Memory>>,
    outlives_process: bool,
}

/// What the last read saw, as keyed hashes. Never the content itself.
#[derive(Default)]
struct Memory {
    keys: RandomState,
    last: Seen,
    watch: Option<ClipboardSubscription>,
}

impl Memory {
    /// Rune counts copies only while something is subscribed.
    fn start_watching(&mut self) {
        self.watch.get_or_insert_with(|| on_changed(|| {}));
        marks::watch();
    }
}

#[derive(Default)]
struct Seen {
    concealed: bool,
    formats: Vec<(&'static str, u64)>,
    /// A marked copy whose content is unknown, because its app did not hand it over in time.
    unread: Option<Marked>,
}

impl std::fmt::Debug for LinuxClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxClipboard")
            .field("outlives_process", &self.outlives_process)
            .finish_non_exhaustive()
    }
}

impl Default for LinuxClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxClipboard {
    /// For a process that stays running: it answers pastes itself for as long as it owns the
    /// clipboard.
    #[must_use]
    pub fn new() -> Self {
        Self {
            memory: Arc::default(),
            outlives_process: false,
        }
    }

    /// For a command that exits after writing. A Linux clipboard lives in the process that wrote
    /// it, so a small background process keeps the clip until something else is copied. The
    /// program must call [`crate::linux::begin`] first in `main`.
    #[must_use]
    pub fn outliving_process() -> Self {
        Self {
            outlives_process: true,
            ..Self::new()
        }
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ClipboardBackend for LinuxClipboard {
    /// Counts copies seen since the first call, from the display server's own events.
    fn change_count(&self) -> Result<i64, PlatformError> {
        self.memory().start_watching();
        if is_wayland_focused_active() {
            return Err(PlatformError::Unavailable(
                "this compositor hides other apps' copies from Wayland programs, and there is no \
                 X11 display to watch instead"
                    .into(),
            ));
        }
        revision()
            .map(|count| i64::try_from(count).unwrap_or(i64::MAX))
            .ok_or_else(no_display)
    }

    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        if !has_display() {
            return Err(no_display());
        }
        let read = {
            let mut memory = self.memory();
            memory.start_watching();
            let Memory { keys, last, .. } = &mut *memory;
            read_board(&System, keys, last)?
        };
        Ok(ClipboardSnapshot {
            change_count: revision().map_or(0, |count| i64::try_from(count).unwrap_or(i64::MAX)),
            items: read.items,
            source_app: LinuxWorkspace.frontmost_app(),
            is_internal: read.is_internal,
            is_concealed: read.is_concealed,
            missing: Vec::new(),
        })
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        self.write_items(&[reps.to_vec()], mark_internal)
    }

    /// Offers every format at once. Linux clipboards have no items, so files go in one list and
    /// plain text is joined by line, as pasting several items on macOS does.
    fn write_items(
        &self,
        items: &[Vec<ClipboardRepresentation>],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        let formats = formats_to_write(items, mark_internal)?;
        if !has_display() {
            return Err(no_display());
        }
        if self.outlives_process {
            holder::spawn(&formats)?;
        } else {
            offer(formats, ClipboardOffer::new())?;
        }
        self.memory().last = Seen::default();
        Ok(revision().map_or(0, |count| i64::try_from(count).unwrap_or(i64::MAX)))
    }
}

/// Puts `formats` on the clipboard from this process.
pub(crate) fn offer(
    formats: Vec<(String, Vec<u8>)>,
    offer: ClipboardOffer,
) -> Result<(), PlatformError> {
    let offer = formats
        .into_iter()
        .fold(offer, |offer, (mime, bytes)| offer.mime(mime, bytes));
    clipboard_write_formats(offer).map_err(|e| PlatformError::Unavailable(e.to_string()))
}

fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

fn no_display() -> PlatformError {
    PlatformError::Unavailable("no display server (DISPLAY or WAYLAND_DISPLAY) to reach".into())
}

/// The clipboard as a list of types and their bytes.
trait Board {
    /// Changes with every copy. `None` when nothing is counting.
    fn revision(&self) -> Option<u64>;
    /// The marked copy that is on the clipboard, or was until the copy that is there now. `None`
    /// when an earlier call returned it.
    fn marked(&self) -> Option<Marked>;
    /// When the copy that is there now appeared, or now if nobody noticed.
    fn arrived(&self) -> Instant;
    fn types(&self) -> Vec<String>;
    fn read(&self, mime: &str) -> Option<Vec<u8>>;
}

struct System;

impl Board for System {
    fn revision(&self) -> Option<u64> {
        revision()
    }

    fn marked(&self) -> Option<Marked> {
        marks::take()
    }

    fn arrived(&self) -> Instant {
        marks::last_change()
    }

    fn types(&self) -> Vec<String> {
        clipboard_available_formats()
    }

    fn read(&self, mime: &str) -> Option<Vec<u8>> {
        clipboard_read_format(mime)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Read {
    items: Vec<Vec<ClipboardRepresentation>>,
    is_internal: bool,
    is_concealed: bool,
}

impl Read {
    fn concealed() -> Self {
        Self {
            items: vec![vec![ClipboardRepresentation {
                uti: CONCEALED_UTI.to_owned(),
                bytes: Vec::new(),
            }]],
            is_internal: false,
            is_concealed: true,
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): when another app's marker was last on the clipboard"
)]
fn read_board(
    board: &dyn Board,
    keys: &RandomState,
    last: &mut Seen,
) -> Result<Read, PlatformError> {
    let mut unanswered = 0;
    for _ in 0..MAX_INTERRUPTIONS {
        let revision = board.revision();
        let types = board.types();
        if types.is_empty() {
            return Ok(Read::default());
        }
        // Listing the types again takes a round trip to the display server, by which time a copy
        // made before it has been counted.
        let changed = || board.types() != types || board.revision() != revision;

        if types.iter().any(|t| is_concealed(t)) {
            // Mutter keeps the text of a closed app on the clipboard but not its marker, so the
            // password would come back as an ordinary copy. Remember it well enough to know it.
            let mut formats = Vec::new();
            for (mime, uti) in formats_to_read(&types) {
                let mut secret = board.read(&mime).unwrap_or_default();
                if !secret.is_empty() {
                    formats.push((uti, keys.hash_one(&secret)));
                }
                secret.fill(0);
                std::hint::black_box(&secret);
            }
            let changed = changed();
            if changed {
                // What was read may belong to the copy after the password.
                formats.clear();
            }
            // The watcher saw the same marker. It is dealt with here.
            board.marked();
            let is_unread = formats.is_empty();
            *last = Seen {
                concealed: true,
                formats,
                unread: is_unread.then(|| Marked {
                    types,
                    at: Instant::now(),
                }),
            };
            unanswered += usize::from(is_unread);
            if changed || (is_unread && unanswered < READ_ATTEMPTS) {
                continue;
            }
            return Ok(Read::concealed());
        }
        if types.iter().any(|t| is_internal(t)) {
            board.marked();
            *last = Seen::default();
            return Ok(Read {
                is_internal: true,
                ..Read::default()
            });
        }

        let wanted = formats_to_read(&types);
        let read: Vec<(&'static str, Vec<u8>)> = wanted
            .iter()
            .filter_map(|(mime, uti)| Some((*uti, board.read(mime)?)))
            .filter(|(_, bytes)| !bytes.is_empty())
            .collect();
        // Another app may have copied since the types were listed, and its password would be stored
        // under the previous copy's types.
        if changed() {
            continue;
        }
        if read.is_empty() && !wanted.is_empty() {
            unanswered += 1;
            if unanswered < READ_ATTEMPTS {
                // `xclip` cannot serve a large copy to Mutter and Shelf at once. The second try
                // works.
                continue;
            }
            return Err(PlatformError::Unavailable(format!(
                "the copied content did not arrive, or is over {} MB",
                MAX_FORMAT_BYTES / (1024 * 1024)
            )));
        }

        let formats: Vec<_> = read
            .iter()
            .map(|(uti, bytes)| (*uti, keys.hash_one(bytes)))
            .collect();
        let known = formats.iter().any(|format| last.formats.contains(format));
        // A password can come and go while Shelf waits for the copy before it. Then only the
        // watcher saw its marker. One that Shelf saw but could not read is back at once or never.
        let is_unread_secret = match (board.marked(), last.unread.take()) {
            (Some(secret), _) => is_all_that_is_left_of(&types, &secret.types),
            (None, Some(secret)) => {
                is_all_that_is_left_of(&types, &secret.types)
                    && board.arrived().saturating_duration_since(secret.at) <= COMES_BACK_WITHIN
            }
            (None, None) => false,
        };
        if is_unread_secret || (last.concealed && known) {
            *last = Seen {
                concealed: true,
                formats,
                unread: None,
            };
            return Ok(Read::concealed());
        }
        if !last.concealed && known && formats.len() == 1 && last.formats.len() > 1 {
            // The same keeper again: the app closed, and one format of its copy came back.
            return Ok(Read::default());
        }
        *last = Seen {
            formats,
            ..Seen::default()
        };
        return Ok(Read {
            items: into_items(read),
            ..Read::default()
        });
    }
    Err(PlatformError::Unavailable(
        "the clipboard kept changing while it was read".into(),
    ))
}

/// Whether `types` is what a compositor keeps of a closed app's copy: one of the types it
/// `offered`, alone. Apps offer their own text under several, so the person's next copy is not
/// taken for a password that Shelf could not read. Names without a slash (`UTF8_STRING`) are X11's
/// for text that is also listed under its MIME type.
fn is_all_that_is_left_of(types: &[String], offered: &[String]) -> bool {
    let mut left = types.iter().filter(|name| name.contains('/'));
    let (Some(one), None) = (left.next(), left.next()) else {
        return false;
    };
    offered.contains(one) || (is_plain_text(one) && offered.iter().any(|t| is_plain_text(t)))
}

/// One item per file, with the other formats on the first. Everything else is a single item.
fn into_items(read: Vec<(&'static str, Vec<u8>)>) -> Vec<Vec<ClipboardRepresentation>> {
    let rep = |uti: &str, bytes: Vec<u8>| ClipboardRepresentation {
        uti: uti.to_owned(),
        bytes,
    };
    let mut files = Vec::new();
    let mut others = Vec::new();
    for (uti, bytes) in read {
        if uti != UTI_FILE {
            others.push(rep(uti, bytes));
            continue;
        }
        for uri in parse_uri_list(&bytes) {
            if uri.starts_with("file:") {
                files.push(vec![rep(UTI_FILE, uri.into_bytes())]);
            } else if !others.iter().any(|r| r.uti == UTI_URL) {
                others.push(rep(UTI_URL, uri.into_bytes()));
            }
        }
    }
    match files.first_mut() {
        Some(first) => {
            first.append(&mut others);
            files
        }
        None if others.is_empty() => Vec::new(),
        None => vec![others],
    }
}

fn formats_to_write(
    items: &[Vec<ClipboardRepresentation>],
    mark_internal: bool,
) -> Result<Vec<(String, Vec<u8>)>, PlatformError> {
    let mut files: Vec<String> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut link: Option<String> = None;
    let mut formats: Vec<(String, Vec<u8>)> = Vec::new();
    for rep in items.iter().flatten().filter(|rep| !rep.bytes.is_empty()) {
        match rep.uti.as_str() {
            UTI_FILE => files.extend(parse_uri_list(&rep.bytes)),
            UTI_TEXT | "public.plain-text" | "public.text" => {
                let text = String::from_utf8_lossy(&rep.bytes).into_owned();
                if texts.last() != Some(&text) {
                    texts.push(text);
                }
            }
            UTI_URL => {
                link.get_or_insert_with(|| String::from_utf8_lossy(&rep.bytes).trim().to_owned());
            }
            uti => {
                if let Some(mime) = mime_for_uti(uti)
                    && !formats.iter().any(|(seen, _)| seen == mime)
                {
                    formats.push((mime.to_owned(), rep.bytes.clone()));
                }
            }
        }
    }
    if texts.is_empty() {
        texts.extend(files.iter().filter_map(|url| path_from_file_url(url)));
    }
    if texts.is_empty() && formats.is_empty() {
        texts.extend(link);
    }
    if !files.is_empty() {
        let list = files
            .iter()
            .map(|url| format!("{url}\r\n"))
            .collect::<String>();
        let copied = format!("copy\n{}", files.join("\n"));
        formats.insert(0, (MIME_URI_LIST.to_owned(), list.into_bytes()));
        formats.insert(1, (MIME_GNOME_FILES.to_owned(), copied.into_bytes()));
    }
    if !texts.is_empty() {
        let text = texts.join("\n").into_bytes();
        formats.push((MIME_TEXT.to_owned(), text.clone()));
        formats.push(("text/plain".to_owned(), text));
    }
    if formats.is_empty() {
        return Err(PlatformError::InvalidData(
            "this clip has no format that Linux apps can paste".into(),
        ));
    }
    if let Some((mime, bytes)) = formats.iter().find(|(_, b)| b.len() > MAX_FORMAT_BYTES) {
        return Err(PlatformError::InvalidData(format!(
            "{mime} is {} MB and the Linux clipboard takes {} MB",
            bytes.len().div_ceil(1024 * 1024),
            MAX_FORMAT_BYTES / (1024 * 1024)
        )));
    }
    if mark_internal {
        formats.push((SHELF_INTERNAL_MIME.to_owned(), b"1".to_vec()));
    }
    Ok(formats)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): a marker's age is compared with real time"
)]
mod tests {
    use std::cell::Cell;

    use super::*;

    type Copy = Vec<(&'static str, &'static [u8])>;

    /// A clipboard on which something else is copied while a certain read waits for its answer.
    struct Copies {
        now: Copy,
        next: Copy,
        interrupted_read: usize,
        reads: Cell<usize>,
        /// What the X11 watcher noticed meanwhile.
        noticed: Cell<Option<Marked>>,
    }

    impl Copies {
        fn one(copy: &[(&'static str, &'static [u8])]) -> Self {
            Self::interrupted(copy.to_vec(), usize::MAX, Vec::new())
        }

        fn interrupted(now: Copy, interrupted_read: usize, next: Copy) -> Self {
            Self {
                now,
                next,
                interrupted_read,
                reads: Cell::new(0),
                noticed: Cell::new(None),
            }
        }

        fn current(&self) -> &Copy {
            if self.reads.get() < self.interrupted_read {
                &self.now
            } else {
                &self.next
            }
        }
    }

    impl Board for Copies {
        fn revision(&self) -> Option<u64> {
            Some(u64::from(self.reads.get() >= self.interrupted_read))
        }

        fn marked(&self) -> Option<Marked> {
            self.noticed.take()
        }

        fn arrived(&self) -> Instant {
            Instant::now()
        }

        fn types(&self) -> Vec<String> {
            names(self.current())
        }

        fn read(&self, mime: &str) -> Option<Vec<u8>> {
            let plain = |m: &str| m.starts_with("text/plain") || m == "UTF8_STRING";
            self.reads.set(self.reads.get() + 1);
            self.current()
                .iter()
                .find(|(m, _)| *m == mime || (plain(mime) && plain(m)))
                .filter(|(_, bytes)| *bytes != GONE)
                .map(|(_, bytes)| bytes.to_vec())
        }
    }

    fn names(copy: &[(&'static str, &'static [u8])]) -> Vec<String> {
        copy.iter().map(|(m, _)| (*m).to_owned()).collect()
    }

    /// `text` as GNOME keeps it for an app that has closed.
    fn kept(text: &'static [u8]) -> Copy {
        vec![(MIME_TEXT, text), ("UTF8_STRING", text)]
    }

    /// Content an app offers but does not hand over.
    const GONE: &[u8] = b"<gone>";
    const HINT: (&str, &[u8]) = ("x-kde-passwordManagerHint", b"secret");

    fn rep(uti: &str, bytes: &[u8]) -> ClipboardRepresentation {
        ClipboardRepresentation {
            uti: uti.to_owned(),
            bytes: bytes.to_vec(),
        }
    }

    fn written(items: &[Vec<ClipboardRepresentation>], mime: &str) -> Option<String> {
        formats_to_write(items, true)
            .unwrap()
            .into_iter()
            .find(|(m, _)| m == mime)
            .map(|(_, bytes)| String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn a_password_stays_concealed_when_the_compositor_drops_its_marker() {
        // Handed over, or not because its app has already gone.
        for secret in [b"hunter2", GONE] {
            let (keys, mut last) = (RandomState::new(), Seen::default());
            let marked = Copies::one(&[(MIME_TEXT, secret), HINT]);
            assert_eq!(
                read_board(&marked, &keys, &mut last).unwrap(),
                Read::concealed()
            );
            for _ in 0..2 {
                assert_eq!(
                    read_board(&Copies::one(&kept(b"hunter2")), &keys, &mut last).unwrap(),
                    Read::concealed()
                );
            }
            let next = Copies::one(&kept(b"ordinary"));
            assert_eq!(
                read_board(&next, &keys, &mut last).unwrap().items,
                [[rep(UTI_TEXT, b"ordinary")]]
            );
        }
    }

    #[test]
    fn a_password_copied_during_a_read_is_never_stored() {
        let (keys, mut last) = (RandomState::new(), Seen::default());
        let marked: Copy = vec![(MIME_TEXT, b"hunter2"), HINT];
        let board = Copies::interrupted(kept(b"ordinary"), 1, marked.clone());
        assert_eq!(
            read_board(&board, &keys, &mut last).unwrap(),
            Read::concealed()
        );

        // Its app closes during the same read, so only the watcher ever saw the marker.
        let (keys, mut last) = (RandomState::new(), Seen::default());
        let board = Copies::interrupted(kept(b"ordinary"), 1, kept(b"hunter2"));
        board.noticed.set(Some(Marked {
            types: names(&marked),
            at: Instant::now(),
        }));
        for _ in 0..2 {
            assert_eq!(
                read_board(&board, &keys, &mut last).unwrap(),
                Read::concealed()
            );
        }
    }

    #[test]
    fn a_copy_of_the_same_types_during_a_read_is_not_mixed_with_the_one_before() {
        let rich = |b: &'static [u8]| vec![("text/html", b), ("text/plain", b)];
        let board = Copies::interrupted(rich(b"first"), 2, rich(b"second"));
        let read = read_board(&board, &RandomState::new(), &mut Seen::default()).unwrap();
        assert_eq!(
            read.items,
            [[rep(UTI_TEXT, b"second"), rep("public.html", b"second")]]
        );
    }

    /// After a password Shelf could not read, only what a compositor keeps of it is taken for it.
    #[test]
    fn the_next_ordinary_copy_after_an_unread_password_is_kept() {
        let now = Instant::now();
        let long_ago = now.checked_sub(COMES_BACK_WITHIN * 2).unwrap();
        let from_an_app: Copy = vec![(MIME_TEXT, b"next"), ("text/plain", b"next")];
        let screenshot: Copy = vec![("image/png", b"next")];
        for (next, at) in [
            (from_an_app, now),
            (screenshot, now),
            (kept(b"next"), long_ago),
        ] {
            let mut last = Seen {
                concealed: true,
                formats: Vec::new(),
                unread: Some(Marked {
                    types: names(&[(MIME_TEXT, GONE), HINT]),
                    at,
                }),
            };
            let read = read_board(&Copies::one(&next), &RandomState::new(), &mut last).unwrap();
            assert_eq!(read.items[0][0].bytes, b"next");
        }
    }

    #[test]
    fn the_leftover_of_a_closed_app_is_not_a_second_clip() {
        let (keys, mut last) = (RandomState::new(), Seen::default());
        let rich = Copies::one(&[("text/html", b"<b>x</b>"), ("text/plain", b"x")]);
        assert_eq!(
            read_board(&rich, &keys, &mut last).unwrap().items[0].len(),
            2
        );
        let left = Copies::one(&[("text/plain", b"x")]);
        assert_eq!(
            read_board(&left, &keys, &mut last).unwrap(),
            Read::default()
        );
        // Copying the same thing again in full is a copy.
        assert_eq!(read_board(&rich, &keys, &mut last).unwrap().items.len(), 1);
    }

    #[test]
    fn content_that_never_arrives_is_an_error_not_an_empty_clipboard() {
        struct Stuck;
        impl Board for Stuck {
            fn revision(&self) -> Option<u64> {
                None
            }
            fn marked(&self) -> Option<Marked> {
                None
            }
            fn arrived(&self) -> Instant {
                Instant::now()
            }
            fn types(&self) -> Vec<String> {
                vec!["image/png".to_owned()]
            }
            fn read(&self, _: &str) -> Option<Vec<u8>> {
                None
            }
        }
        assert!(read_board(&Stuck, &RandomState::new(), &mut Seen::default()).is_err());
    }

    #[test]
    fn three_files_in_are_three_files_out() {
        let board = Copies::one(&[
            (
                MIME_URI_LIST,
                b"file:///t/a%20b.txt\r\nfile:///t/b\r\nfile:///t/c\r\n",
            ),
            ("text/plain", b"/t/a b.txt\n/t/b\n/t/c"),
        ]);
        let items = read_board(&board, &RandomState::new(), &mut Seen::default())
            .unwrap()
            .items;
        assert_eq!(items.len(), 3);
        assert_eq!(
            written(&items, MIME_URI_LIST).unwrap(),
            "file:///t/a%20b.txt\r\nfile:///t/b\r\nfile:///t/c\r\n"
        );
        assert_eq!(
            written(&items, MIME_GNOME_FILES).unwrap(),
            "copy\nfile:///t/a%20b.txt\nfile:///t/b\nfile:///t/c"
        );
        assert_eq!(
            written(&items, MIME_TEXT).unwrap(),
            "/t/a b.txt\n/t/b\n/t/c"
        );
        // Without stored text the paths are used, so a terminal still gets something true.
        let bare = [vec![rep(UTI_FILE, b"file:///t/a%20b.txt")]];
        assert_eq!(written(&bare, MIME_TEXT).unwrap(), "/t/a b.txt");
    }

    #[test]
    fn a_rich_clip_offers_every_format_and_no_stand_ins() {
        let clip = [vec![
            rep("public.html", b"<b>x</b>"),
            rep("public.png", b"png"),
            rep("com.apple.webarchive", b"mac only"),
            rep(UTI_TEXT, b"x"),
        ]];
        let formats = formats_to_write(&clip, true).unwrap();
        let types: Vec<_> = formats.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            types,
            [
                "text/html",
                "image/png",
                MIME_TEXT,
                "text/plain",
                SHELF_INTERNAL_MIME
            ]
        );
        let mac_only = [vec![rep("com.apple.webarchive", b"mac only")]];
        assert!(formats_to_write(&mac_only, true).is_err());
        let huge = [vec![rep("public.png", &vec![1; MAX_FORMAT_BYTES + 1])]];
        assert!(formats_to_write(&huge, true).is_err());
    }
}
