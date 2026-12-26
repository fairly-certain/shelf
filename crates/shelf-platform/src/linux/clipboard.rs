//! The Linux clipboard, read and written in process through Rune (Wayland data-control where the
//! compositor has it, X11 elsewhere, which on GNOME is Mutter's mirror of the same clipboard).
//!
//! No `wl-paste`, `wl-copy` or `xclip`: on GNOME `wl-paste` takes the keyboard focus on every call.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use blake3::Hash;
use rune_transfer::clipboard::watch::is_wayland_focused_active;
use rune_transfer::clipboard::{
    ClipboardOffer, ClipboardSubscription, MAX_FORMAT_BYTES, clipboard_available_formats,
    clipboard_read_format, clipboard_write_formats, on_changed, revision,
};

use crate::linux::holder;
use crate::linux::marks::{self, Arrival, Marks, Verdict};
use crate::linux::mime::{
    CONCEALED_UTI, KEPT_TEXT_BYTES, MIME_GNOME_FILES, MIME_TEXT, MIME_URI_LIST,
    SHELF_INTERNAL_MIME, UTI_FILE, UTI_TEXT, UTI_URL, decode_source_url, formats_to_read,
    is_concealed, is_internal, mime_for_uti, parse_uri_list, path_from_file_url, source_url_type,
};
use crate::linux::workspace::LinuxWorkspace;
use crate::{
    ActiveAppBackend, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot, PlatformError,
    SOURCE_URL_UTI,
};

/// How often a read is tried when nothing arrives.
const READ_ATTEMPTS: usize = 2;
/// How many times a read starts again because something else was copied. When it gives up, the last
/// of those copies has already asked for a read of its own.
const MAX_INTERRUPTIONS: usize = 5;
/// The system clipboard. Safe to call from any thread. A stuck source app holds a read for about
/// two seconds per format, twice over, so do not read on the UI thread.
#[derive(Clone)]
pub struct LinuxClipboard {
    /// The last copy that was no password, as keyed hashes. Never the content itself. Held for as
    /// long as a read takes, which nothing else may wait for.
    last: Arc<Mutex<Option<Copied>>>,
    /// Rune counts copies only while something is subscribed.
    watch: Arc<Mutex<Option<ClipboardSubscription>>>,
    outlives_process: bool,
}

/// One format of a copy, as hashes of its bytes.
#[derive(Debug)]
struct Format {
    uti: &'static str,
    whole: Hash,
    /// See [`marks::hash_of_start`].
    start: Hash,
}

/// A copy that Shelf has, or had until it was deleted.
#[derive(Debug)]
struct Copied {
    arrival: Arrival,
    types: Vec<String>,
    /// `None` for what Shelf put there itself, which is not read.
    formats: Option<Vec<Format>>,
}

impl Copied {
    /// Whether `arrival` is what GNOME kept of this copy when its app closed. It is no new copy, and
    /// storing it would bring back a clip that was just deleted.
    ///
    /// A Wayland app that copies the same words again, as a single type and with nothing else in
    /// between, cannot be told from that and is taken for it. Shelf had those words from the copy
    /// before.
    fn came_back_as(&self, arrival: Arrival, types: &[String], formats: &[Format]) -> bool {
        let is_kept = |left: &Format| {
            self.formats.as_ref().map_or(arrival.is_put_back, |had| {
                had.iter()
                    .any(|f| f.uti == left.uti && [f.whole, f.start].contains(&left.whole))
            })
        };
        arrival.is_left_of(self.arrival, types, &self.types) && formats.iter().all(is_kept)
    }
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
            last: Arc::default(),
            watch: Arc::default(),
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

    fn write_formats(&self, formats: Vec<(String, Vec<u8>)>) -> Result<i64, PlatformError> {
        if !has_display() {
            return Err(no_display());
        }
        if self.outlives_process {
            holder::spawn(&formats)?;
        } else {
            offer(formats, ClipboardOffer::new())?;
        }
        Ok(revision().map_or(0, as_count))
    }

    fn start_watching(&self) {
        let mut watch = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
        watch.get_or_insert_with(|| on_changed(|| {}));
        marks::watch();
    }
}

impl ClipboardBackend for LinuxClipboard {
    /// Counts copies seen since the first call, from the display server's own events.
    fn change_count(&self) -> Result<i64, PlatformError> {
        self.start_watching();
        if is_wayland_focused_active() {
            return Err(PlatformError::Unavailable(
                "this compositor hides other apps' copies from Wayland programs, and there is no \
                 X11 display to watch instead"
                    .into(),
            ));
        }
        revision().map(as_count).ok_or_else(no_display)
    }

    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        if !has_display() {
            return Err(no_display());
        }
        self.start_watching();
        // Before the content, because an app may be slow with that and no longer be in front, or
        // even running, once it has arrived.
        let source_app = LinuxWorkspace.frontmost_app();
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let (read, revision) = read_board(&System, &mut last)?;
        Ok(ClipboardSnapshot {
            change_count: revision.map_or(0, as_count),
            items: read.items,
            source_app,
            window_context: None,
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
        let formats = formats_to_write(&[reps], mark_internal)?;
        self.write_formats(formats)
    }

    /// Offers every format at once. Linux clipboards have no items, so files go in one list and
    /// plain text is joined by line, as pasting several items on macOS does.
    fn write_items(
        &self,
        items: &[Vec<ClipboardRepresentation>],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        let formats = formats_to_write(items, mark_internal)?;
        self.write_formats(formats)
    }
}

fn as_count(revision: u64) -> i64 {
    i64::try_from(revision).unwrap_or(i64::MAX)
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

/// The clipboard as a list of types and their bytes, and what is known about passwords on it.
trait Board {
    /// Changes with every copy. `None` when nothing is counting.
    fn revision(&self) -> Option<u64>;
    /// The copy that is there now, once every copy before this call has been noted in `marks`.
    fn latest(&self) -> Arrival;
    fn marks(&self) -> MutexGuard<'_, Marks>;
    fn types(&self) -> Vec<String>;
    fn read(&self, mime: &str) -> Option<Vec<u8>>;
}

struct System;

impl Board for System {
    fn revision(&self) -> Option<u64> {
        revision()
    }

    fn latest(&self) -> Arrival {
        marks::latest()
    }

    fn marks(&self) -> MutexGuard<'_, Marks> {
        marks::marks()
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

/// Hashes both the whole payload and its [`KEPT_TEXT_BYTES`] prefix in a single pass.
fn hash_format(key: &[u8; 32], bytes: &[u8]) -> (Hash, Hash) {
    if bytes.len() <= KEPT_TEXT_BYTES {
        let whole = marks::hash_of_start(key, bytes);
        (whole, whole)
    } else {
        let mut hasher = blake3::Hasher::new_keyed(key);
        hasher.update(&bytes[..KEPT_TEXT_BYTES]);
        let start = hasher.finalize();
        hasher.update(&bytes[KEPT_TEXT_BYTES..]);
        let whole = hasher.finalize();
        (whole, start)
    }
}

fn check_format_size(mime: &str, len: usize) -> Result<(), PlatformError> {
    if len > MAX_FORMAT_BYTES {
        return Err(PlatformError::InvalidData(format!(
            "{mime} is {} MB and the Linux clipboard takes {} MB",
            len.div_ceil(1024 * 1024),
            MAX_FORMAT_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

/// What is on the clipboard, and its revision. `last` is what an earlier call saw.
fn read_board(
    board: &dyn Board,
    last: &mut Option<Copied>,
) -> Result<(Read, Option<u64>), PlatformError> {
    let mut unanswered = 0;
    for _ in 0..MAX_INTERRUPTIONS {
        let (arrival, revision) = (board.latest(), board.revision());
        let types = board.types();
        if types.is_empty() {
            return Ok((Read::default(), revision));
        }
        if types.iter().any(|t| is_concealed(t)) {
            // Its content is never asked for here. Its app may be stuck, and `marks` is waiting for
            // it already.
            board.marks().offered(arrival, types);
            *last = None;
            return Ok((Read::concealed(), revision));
        }
        if types.iter().any(|t| is_internal(t)) {
            board.marks().judge(arrival, &types, []);
            *last = Some(Copied {
                arrival,
                types,
                formats: None,
            });
            let read = Read {
                is_internal: true,
                ..Read::default()
            };
            return Ok((read, revision));
        }

        let wanted = formats_to_read(&types);
        let mut read: Vec<(&'static str, Vec<u8>)> = wanted
            .iter()
            .filter_map(|(mime, uti)| Some((*uti, board.read(mime)?)))
            .filter(|(_, bytes)| !bytes.is_empty())
            .collect();
        // Where it was copied from is worth nothing without what was copied.
        let page = source_url_type(&types)
            .filter(|_| !read.is_empty())
            .and_then(|mime| board.read(mime))
            .map(|bytes| decode_source_url(&bytes));
        // Another app may have copied since the types were listed, and its password would be stored
        // under the previous copy's types. Listing them again takes a round trip to the display
        // server, by which time a copy made before it has been counted.
        if board.types() != types || board.revision() != revision || board.latest() != arrival {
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

        let key = board.marks().key;
        let formats: Vec<Format> = read
            .iter()
            .map(|(uti, bytes)| {
                let (whole, start) = hash_format(&key, bytes);
                Format { uti, whole, start }
            })
            .collect();
        let starts = formats.iter().map(|format| format.start);
        let verdict = board.marks().judge(arrival, &types, starts);
        match verdict {
            Verdict::Ordinary => {}
            Verdict::Secret => {
                *last = None;
                return Ok((Read::concealed(), revision));
            }
            Verdict::CannotTell => {
                return Err(PlatformError::Unavailable(
                    "Shelf cannot tell whether this was marked as a password. Copy it again while \
                     Shelf is running"
                        .into(),
                ));
            }
        }
        if last
            .as_ref()
            .is_some_and(|last| last.came_back_as(arrival, &types, &formats))
        {
            return Ok((Read::default(), revision));
        }
        read.extend(page.map(|page| (SOURCE_URL_UTI, page.into_bytes())));
        *last = Some(Copied {
            arrival,
            types,
            formats: Some(formats),
        });
        let read = Read {
            items: into_items(read),
            ..Read::default()
        };
        return Ok((read, revision));
    }
    Err(PlatformError::Unavailable(
        "the clipboard kept changing while it was read".into(),
    ))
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

fn formats_to_write<T: AsRef<[ClipboardRepresentation]>>(
    items: &[T],
    mark_internal: bool,
) -> Result<Vec<(String, Vec<u8>)>, PlatformError> {
    let mut files: Vec<String> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut link: Option<String> = None;
    let mut formats: Vec<(String, Vec<u8>)> = Vec::new();
    for rep in items
        .iter()
        .flat_map(AsRef::as_ref)
        .filter(|rep| !rep.bytes.is_empty() || rep.uti.eq_ignore_ascii_case(CONCEALED_UTI))
    {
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
                    let bytes = if uti.eq_ignore_ascii_case(CONCEALED_UTI) && rep.bytes.is_empty() {
                        b"secret".to_vec()
                    } else {
                        check_format_size(mime, rep.bytes.len())?;
                        rep.bytes.clone()
                    };
                    formats.push((mime.to_owned(), bytes));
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
        check_format_size(MIME_URI_LIST, list.len())?;
        let copied = format!("copy\n{}", files.join("\n"));
        check_format_size(MIME_GNOME_FILES, copied.len())?;
        formats.insert(0, (MIME_URI_LIST.to_owned(), list.into_bytes()));
        formats.insert(1, (MIME_GNOME_FILES.to_owned(), copied.into_bytes()));
    }
    if !texts.is_empty() {
        let text = texts.join("\n").into_bytes();
        check_format_size(MIME_TEXT, text.len())?;
        formats.push((MIME_TEXT.to_owned(), text.clone()));
        formats.push(("text/plain".to_owned(), text));
    }
    if formats.is_empty() {
        return Err(PlatformError::InvalidData(
            "this clip has no format that Linux apps can paste".into(),
        ));
    }
    if mark_internal {
        formats.push((SHELF_INTERNAL_MIME.to_owned(), b"1".to_vec()));
    }
    Ok(formats)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::linux::marks::Holder::{self, Gnome, GnomeAfterX11App, X11App};
    use crate::linux::mime::kept_type;

    type Copy = &'static [(&'static str, &'static [u8])];

    /// A clipboard, with the notes the watching thread makes of every copy.
    struct Desk {
        marks: Mutex<Marks>,
        copy: Cell<Copy>,
        reads: Cell<usize>,
        /// What is copied while this many reads have been asked for.
        interrupted_read: Cell<usize>,
        during: RefCell<Vec<(Holder, Copy)>>,
    }

    impl Desk {
        fn new() -> Self {
            Self::showing(Some(&[]))
        }

        /// A Shelf that starts when another one has `shown` this, or when there is no other.
        fn showing(shown: Option<&[u8]>) -> Self {
            Self {
                marks: Mutex::new(Marks::starting([7; 32], shown)),
                copy: Cell::new(&[]),
                reads: Cell::new(0),
                interrupted_read: Cell::default(),
                during: RefCell::default(),
            }
        }

        fn copy(&self, holder: Holder, copy: Copy) {
            self.copy.set(copy);
            // The watching thread asks for text if there is any, whoever else is refused it.
            let content = kept_type(&names(copy))
                .and_then(|kept| copy.iter().find(|(name, _)| name == kept))
                .map(|&(_, content)| content)
                .filter(|&content| content != GONE);
            let types = Some(names(copy));
            self.marks().copied(holder, types, content);
        }

        /// A copy whose app closed before it said what it was.
        fn copy_unanswered(&self, holder: Holder) {
            self.marks().copied(holder, None, None);
        }

        fn interrupt(&self, read: usize, copies: &[(Holder, Copy)]) {
            self.interrupted_read.set(read);
            self.during.replace(copies.to_vec());
        }

        fn read_with(&self, last: &mut Option<Copied>) -> Read {
            read_board(self, last).unwrap().0
        }

        fn read_now(&self) -> Read {
            self.read_with(&mut None)
        }

        fn texts(&self) -> Vec<Vec<u8>> {
            let items = self.read_now().items;
            items.concat().into_iter().map(|rep| rep.bytes).collect()
        }
    }

    impl Board for Desk {
        fn revision(&self) -> Option<u64> {
            Some(self.latest().serial)
        }

        fn latest(&self) -> Arrival {
            self.marks().now
        }

        fn marks(&self) -> MutexGuard<'_, Marks> {
            self.marks.lock().unwrap()
        }

        fn types(&self) -> Vec<String> {
            names(self.copy.get())
        }

        fn read(&self, mime: &str) -> Option<Vec<u8>> {
            let plain = |m: &str| m.starts_with("text/plain") || m == "UTF8_STRING";
            self.reads.set(self.reads.get() + 1);
            if self.reads.get() == self.interrupted_read.get() {
                for (holder, copy) in self.during.take() {
                    self.copy(holder, copy);
                }
            }
            let copy = self.copy.get();
            copy.iter()
                .find(|(m, _)| *m == mime || (plain(mime) && plain(m)))
                .filter(|(_, bytes)| *bytes != GONE)
                .map(|(_, bytes)| bytes.to_vec())
        }
    }

    fn names(copy: Copy) -> Vec<String> {
        copy.iter().map(|(m, _)| (*m).to_owned()).collect()
    }

    /// Content an app offers but does not hand over.
    const GONE: &[u8] = b"<gone>";
    const HINT: (&str, &[u8]) = ("x-kde-passwordManagerHint", b"secret");
    const PASSWORD: Copy = &[(MIME_TEXT, b"hunter2"), HINT];
    const UNREADABLE: Copy = &[(MIME_TEXT, GONE), ("text/html", b"<b>hunter2</b>"), HINT];
    /// Its app gives nothing to anyone it does not know.
    const EVASIVE: Copy = &[(MIME_TEXT, b""), ("text/html", b"<b>hunter2</b>"), HINT];
    /// As GNOME keeps them for an app that has closed, or as a small Wayland app offers them.
    const PASSWORD_LEFT: Copy = &[(MIME_TEXT, b"hunter2"), ("UTF8_STRING", b"hunter2")];
    const ORDINARY: Copy = &[(MIME_TEXT, b"ordinary"), ("UTF8_STRING", b"ordinary")];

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

    /// Read in time or not, handed over or not, from either kind of app.
    #[test]
    fn a_password_stays_concealed_when_gnome_drops_its_marker() {
        for secret in [PASSWORD, UNREADABLE, EVASIVE] {
            for (app, left_by) in [(X11App, GnomeAfterX11App), (Gnome, Gnome)] {
                for is_read_in_time in [true, false] {
                    let desk = Desk::new();
                    desk.copy(app, secret);
                    if is_read_in_time {
                        assert_eq!(desk.read_now(), Read::concealed());
                    }
                    desk.copy(left_by, PASSWORD_LEFT);
                    for _ in 0..2 {
                        assert_eq!(desk.read_now(), Read::concealed());
                    }
                    desk.copy(Gnome, ORDINARY);
                    assert_eq!(desk.texts(), [b"ordinary"]);
                    // It is over. The same text from anywhere else is a copy like any other.
                    desk.copy(X11App, PASSWORD_LEFT);
                    assert_eq!(desk.texts(), [b"hunter2"]);
                }
            }
        }
    }

    #[test]
    fn a_marked_copy_is_never_asked_for_its_content() {
        let desk = Desk::new();
        desk.copy(X11App, UNREADABLE);
        assert_eq!(desk.read_now(), Read::concealed());
        assert_eq!(desk.reads.get(), 0);
    }

    #[test]
    fn a_password_copied_during_a_read_is_never_stored() {
        let desk = Desk::new();
        desk.copy(X11App, ORDINARY);
        desk.interrupt(1, &[(X11App, PASSWORD)]);
        assert_eq!(desk.read_now(), Read::concealed());

        // Its app closes during the same read, so only the watching thread saw the marker.
        let desk = Desk::new();
        desk.copy(X11App, ORDINARY);
        desk.interrupt(1, &[(X11App, PASSWORD), (GnomeAfterX11App, PASSWORD_LEFT)]);
        for _ in 0..2 {
            assert_eq!(desk.read_now(), Read::concealed());
        }
    }

    /// The same, but the marker comes when the ordinary copy has been read and checked.
    #[test]
    fn a_marker_that_comes_after_the_last_check_is_not_forgotten() {
        let desk = Desk::new();
        desk.copy(X11App, ORDINARY);
        let checked = desk.latest();
        desk.copy(X11App, PASSWORD);
        let verdict = desk.marks().judge(checked, &names(ORDINARY), []);
        assert_eq!(verdict, Verdict::Ordinary);
        desk.copy(GnomeAfterX11App, PASSWORD_LEFT);
        assert_eq!(desk.read_now(), Read::concealed());
    }

    #[test]
    fn a_password_copied_twice_is_known_when_its_app_closes_before_the_second_answer() {
        let desk = Desk::new();
        desk.copy(X11App, PASSWORD);
        desk.copy_unanswered(X11App);
        desk.copy(GnomeAfterX11App, PASSWORD_LEFT);
        assert_eq!(desk.read_now(), Read::concealed());
    }

    /// Even when the password itself could not be read, and nobody looked at it in between. A small
    /// Wayland app after a Wayland password that could not be read is the one case left out: GNOME
    /// makes it look just like that password coming back.
    #[test]
    fn an_ordinary_copy_right_after_a_password_is_kept() {
        for (secret, app, next) in [
            (PASSWORD, X11App, X11App),
            (PASSWORD, X11App, Gnome),
            (PASSWORD, Gnome, Gnome),
            (UNREADABLE, X11App, X11App),
            (UNREADABLE, X11App, Gnome),
            (UNREADABLE, Gnome, X11App),
        ] {
            let desk = Desk::new();
            desk.copy(app, secret);
            desk.copy(next, ORDINARY);
            assert_eq!(desk.texts(), [b"ordinary"], "{app:?} {next:?}");
            // Also as GNOME keeps it, when that is the first time anyone reads it.
            let desk = Desk::new();
            desk.copy(app, secret);
            desk.copy(X11App, ORDINARY);
            desk.copy(GnomeAfterX11App, ORDINARY);
            assert_eq!(desk.texts(), [b"ordinary"], "{app:?} {next:?}, kept");
        }
        let desk = Desk::new();
        desk.copy(Gnome, UNREADABLE);
        desk.copy(Gnome, &[("image/png", b"screenshot")]);
        assert_eq!(desk.texts(), [b"screenshot"]);
    }

    /// Clipboard managers on other desktops offer text under several names.
    #[test]
    fn a_password_is_known_by_its_content_whoever_offers_it() {
        let desk = Desk::new();
        desk.copy(X11App, PASSWORD);
        desk.copy(
            X11App,
            &[("text/plain", b"hunter2"), (MIME_TEXT, b"hunter2")],
        );
        assert_eq!(desk.read_now(), Read::concealed());
    }

    /// `shelf latest --live` starts after the marker has gone.
    #[test]
    fn a_shelf_that_starts_later_learns_what_another_one_knows() {
        for (secret, is_known) in [(PASSWORD, true), (UNREADABLE, false), (EVASIVE, false)] {
            let desktop = Desk::new();
            desktop.copy(X11App, secret);
            desktop.copy(GnomeAfterX11App, PASSWORD_LEFT);
            let shown = desktop.marks().shown();
            assert!(!shown.windows(7).any(|bytes| bytes == b"hunter2"));

            let command = Desk::showing(Some(&shown));
            command.copy(Gnome, PASSWORD_LEFT);
            let read = read_board(&command, &mut None);
            assert_eq!(
                read.ok().map(|(read, _)| read.is_concealed),
                is_known.then_some(true)
            );
            command.copy(Gnome, ORDINARY);
            assert_eq!(command.texts(), [b"ordinary"]);

            desktop.copy(Gnome, ORDINARY);
            assert_eq!(desktop.texts(), [b"ordinary"]);
            assert_eq!(desktop.marks().shown(), b"");
        }
        // With no other Shelf, text that GNOME may have kept is refused and nothing else is.
        let alone = Desk::showing(None);
        alone.copy(Gnome, PASSWORD_LEFT);
        assert!(read_board(&alone, &mut None).is_err());
        for (holder, copy) in [
            (X11App, ORDINARY),
            (
                Gnome,
                &[(MIME_TEXT, b"ordinary"), ("text/plain", b"ordinary")],
            ),
        ] {
            let alone = Desk::showing(None);
            alone.copy(holder, copy);
            assert_eq!(alone.texts(), [b"ordinary"]);
        }
    }

    #[test]
    fn a_copy_of_the_same_types_during_a_read_is_not_mixed_with_the_one_before() {
        let desk = Desk::new();
        desk.copy(X11App, &[("text/html", b"first"), ("text/plain", b"first")]);
        let second: Copy = &[("text/html", b"second"), ("text/plain", b"second")];
        desk.interrupt(2, &[(X11App, second)]);
        let (read, revision) = read_board(&desk, &mut None).unwrap();
        assert_eq!(
            read.items,
            [[rep("public.html", b"second"), rep(UTI_TEXT, b"second")]]
        );
        assert_eq!(revision, desk.revision());
    }

    /// Not even when the clip was deleted in the meantime.
    #[test]
    fn the_leftover_of_a_closed_app_is_not_a_second_clip() {
        let rich: Copy = &[("text/html", b"<b>x</b>"), ("text/plain", b"x")];
        let plain: Copy = &[(MIME_TEXT, b"x"), ("text/plain", b"x")];
        let one_name: Copy = &[("UTF8_STRING", b"x")];
        for (copy, app, left_by) in [
            (rich, X11App, GnomeAfterX11App),
            (plain, X11App, GnomeAfterX11App),
            (one_name, X11App, GnomeAfterX11App),
            (rich, Gnome, Gnome),
            (plain, Gnome, Gnome),
        ] {
            let (desk, mut last) = (Desk::new(), None);
            desk.copy(app, copy);
            let first = desk.read_with(&mut last);
            assert_eq!(first.items.len(), 1);
            desk.copy(left_by, &[(MIME_TEXT, b"x"), ("UTF8_STRING", b"x")]);
            // The desktop looks again when it finds nothing.
            for _ in 0..3 {
                assert_eq!(
                    desk.read_with(&mut last),
                    Read::default(),
                    "{app:?} {copy:?}"
                );
            }
            // Copying the same thing again is a copy.
            desk.copy(app, copy);
            assert_eq!(desk.read_with(&mut last), first);
        }
    }

    /// GNOME keeps the first 4 MiB of a text.
    #[test]
    fn the_leftover_of_a_long_copy_is_its_beginning() {
        static LONG: [u8; 6 << 20] = [b'x'; 6 << 20];
        static COPIED: Copy = &[
            ("text/html", b"<b>x</b>"),
            (MIME_TEXT, LONG.split_at(5 << 20).0),
        ];
        static LEFT: Copy = &[(MIME_TEXT, LONG.split_at(4 << 20).0)];
        static LONGER: Copy = &[(MIME_TEXT, &LONG)];
        static MARKED: Copy = &[(MIME_TEXT, LONG.split_at(5 << 20).0), HINT];
        for (app, left_by) in [(X11App, GnomeAfterX11App), (Gnome, Gnome)] {
            let (desk, mut last) = (Desk::new(), None);
            desk.copy(app, COPIED);
            desk.read_with(&mut last);
            desk.copy(left_by, LEFT);
            assert_eq!(desk.read_with(&mut last), Read::default(), "{app:?}");

            let desk = Desk::new();
            desk.copy(app, MARKED);
            desk.copy(left_by, LEFT);
            assert_eq!(desk.read_now(), Read::concealed(), "{app:?}");
        }
        // One that begins the same and goes on is another text.
        let (desk, mut last) = (Desk::new(), None);
        desk.copy(Gnome, COPIED);
        desk.read_with(&mut last);
        desk.copy(Gnome, LONGER);
        assert_eq!(desk.read_with(&mut last).items[0][0].bytes, LONG);
    }

    /// What Shelf put on the clipboard is one of its clips, or was until that was deleted.
    #[test]
    fn the_leftover_of_shelfs_own_copy_is_not_a_clip() {
        let own: Copy = &[
            ("text/html", b"<b>x</b>"),
            (MIME_TEXT, b"x"),
            (SHELF_INTERNAL_MIME, b"1"),
        ];
        let (desk, mut last) = (Desk::new(), None);
        desk.copy(X11App, own);
        assert!(desk.read_with(&mut last).is_internal);
        assert_eq!(desk.reads.get(), 0);
        desk.copy(GnomeAfterX11App, &[(MIME_TEXT, b"x")]);
        for _ in 0..3 {
            assert_eq!(desk.read_with(&mut last), Read::default());
        }
        desk.copy(X11App, &[(MIME_TEXT, b"x")]);
        assert_eq!(desk.read_with(&mut last).items, [[rep(UTI_TEXT, b"x")]]);
        // A small Wayland app straight after it copied something.
        desk.copy(Gnome, own);
        desk.read_with(&mut last);
        desk.copy(Gnome, ORDINARY);
        assert_eq!(desk.read_with(&mut last).items.len(), 1);
    }

    /// Chromium's and Firefox's own names and encodings for the page something was copied from.
    #[test]
    fn a_copy_from_a_browser_says_which_page() {
        const PAGE: &str = "https://a.ie/p?q";
        const CHROMIUM: Copy = &[
            ("chromium/x-source-url", PAGE.as_bytes()),
            ("text/plain", b"x"),
        ];
        const FIREFOX: Copy = &[
            ("text/plain", b"x"),
            ("text/x-moz-url-priv", b"h\0t\0t\0p\0:\0/\0/\0a\0"),
        ];
        for (copy, page) in [(CHROMIUM, PAGE), (FIREFOX, "http://a")] {
            let (desk, mut last) = (Desk::new(), None);
            desk.copy(X11App, copy);
            let items = desk.read_with(&mut last).items;
            assert_eq!(
                items,
                [[rep(UTI_TEXT, b"x"), rep(SOURCE_URL_UTI, page.as_bytes())]]
            );
            // Another app is not told where its user has been.
            assert!(written(&items, "chromium/x-source-url").is_none());
            assert!(written(&items, SOURCE_URL_UTI).is_none());
            // Closing the browser leaves the words behind, which is not another copy.
            desk.copy(GnomeAfterX11App, &[("text/plain", b"x")]);
            assert_eq!(desk.read_with(&mut last), Read::default());
        }
        // An address on its own is not a clip.
        let desk = Desk::new();
        const LEFT: Copy = &[
            ("text/plain", GONE),
            ("chromium/x-source-url", b"https://a.ie/"),
        ];
        desk.copy(X11App, LEFT);
        assert!(read_board(&desk, &mut None).is_err());
    }

    /// Chromium marks what is copied in an Incognito window as a password.
    #[test]
    fn a_private_window_gives_nothing_away() {
        let desk = Desk::new();
        const PRIVATE: Copy = &[
            (MIME_TEXT, b"x"),
            ("chromium/x-source-url", b"https://a.ie/"),
            HINT,
        ];
        desk.copy(X11App, PRIVATE);
        assert_eq!(desk.read_now(), Read::concealed());
        assert_eq!(desk.reads.get(), 0);
    }

    /// Only GNOME brings a closed app's copy back, and only as one format. All else was copied by
    /// someone, even when it says what the copy before it said.
    #[test]
    fn copying_the_text_of_a_rich_copy_is_a_copy() {
        let rich: Copy = &[("text/html", b"<b>x</b>"), ("text/plain", b"x")];
        let plain: Copy = &[("text/plain", b"x")];
        let editor: Copy = &[(MIME_TEXT, b"x"), ("text/plain", b"x")];
        for (app, next, copy) in [
            (X11App, X11App, plain),
            (X11App, Gnome, plain),
            (Gnome, X11App, plain),
            (Gnome, Gnome, editor),
        ] {
            let (desk, mut last) = (Desk::new(), None);
            desk.copy(app, rich);
            desk.read_with(&mut last);
            desk.copy(next, copy);
            let read = desk.read_with(&mut last);
            assert_eq!(read.items, [[rep(UTI_TEXT, b"x")]], "{app:?} {next:?}");
        }
    }

    /// Its app answered GNOME and closed before it answered Shelf. All that is left looks ordinary.
    #[test]
    fn what_is_left_of_a_copy_nobody_could_ask_about_is_not_stored() {
        for (app, left_by) in [(X11App, GnomeAfterX11App), (Gnome, Gnome)] {
            let desk = Desk::new();
            desk.copy_unanswered(app);
            desk.copy(left_by, PASSWORD_LEFT);
            for _ in 0..2 {
                assert!(read_board(&desk, &mut None).is_err());
            }
            let later = Desk::showing(Some(&desk.marks().shown()));
            later.copy(Gnome, PASSWORD_LEFT);
            assert!(read_board(&later, &mut None).is_err());
            desk.copy(X11App, ORDINARY);
            assert_eq!(desk.texts(), [b"ordinary"]);
            assert_eq!(desk.marks().shown(), b"");
        }
        // A copy made straight after it, by an app that is still there.
        for (app, next) in [(X11App, X11App), (X11App, Gnome), (Gnome, X11App)] {
            let desk = Desk::new();
            desk.copy_unanswered(app);
            desk.copy(next, ORDINARY);
            assert_eq!(desk.texts(), [b"ordinary"], "{app:?} {next:?}");
        }
    }

    #[test]
    fn content_that_never_arrives_is_an_error_not_an_empty_clipboard() {
        let desk = Desk::new();
        desk.copy(X11App, &[("image/png", GONE)]);
        assert!(read_board(&desk, &mut None).is_err());
    }

    #[test]
    fn three_files_in_are_three_files_out() {
        let desk = Desk::new();
        desk.copy(
            X11App,
            &[
                (
                    MIME_URI_LIST,
                    b"file:///t/a%20b.txt\r\nfile:///t/b\r\nfile:///t/c\r\n",
                ),
                ("text/plain", b"/t/a b.txt\n/t/b\n/t/c"),
            ],
        );
        let items = desk.read_now().items;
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

    #[test]
    fn hash_format_matches_whole_and_start_across_boundary() {
        let key = [42u8; 32];
        for len in [0, 128, KEPT_TEXT_BYTES, KEPT_TEXT_BYTES + 257] {
            let bytes: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
            let expected = (
                blake3::keyed_hash(&key, &bytes),
                marks::hash_of_start(&key, &bytes),
            );
            assert_eq!(hash_format(&key, &bytes), expected, "len={len}");
        }
    }

    #[test]
    fn formats_to_write_rejects_oversized_and_preserves_multi_item() {
        let expected_mb = (MAX_FORMAT_BYTES + 1).div_ceil(1024 * 1024);
        let max_mb = MAX_FORMAT_BYTES / (1024 * 1024);

        let oversized_png = [vec![rep("public.png", &vec![1; MAX_FORMAT_BYTES + 1])]];
        let Err(PlatformError::InvalidData(msg)) = formats_to_write(&oversized_png, false) else {
            panic!("expected InvalidData for oversized PNG");
        };
        assert_eq!(
            msg,
            format!("image/png is {expected_mb} MB and the Linux clipboard takes {max_mb} MB")
        );

        let oversized_text = [vec![rep(UTI_TEXT, &vec![b'x'; MAX_FORMAT_BYTES + 1])]];
        let Err(PlatformError::InvalidData(msg)) = formats_to_write(&oversized_text, false) else {
            panic!("expected InvalidData for oversized text");
        };
        assert_eq!(
            msg,
            format!("{MIME_TEXT} is {expected_mb} MB and the Linux clipboard takes {max_mb} MB")
        );

        let single = [rep("public.html", b"<b>hi</b>"), rep(UTI_TEXT, b"hi")];
        let formats = formats_to_write(&[single.as_slice()], true).unwrap();
        let types: Vec<_> = formats.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            types,
            ["text/html", MIME_TEXT, "text/plain", SHELF_INTERNAL_MIME]
        );

        let multi = [
            vec![rep(UTI_FILE, b"file:///tmp/a"), rep(UTI_TEXT, b"first")],
            vec![rep(UTI_FILE, b"file:///tmp/b"), rep(UTI_TEXT, b"second")],
        ];
        let formats = formats_to_write(&multi, false).unwrap();
        let find = |mime: &str| {
            formats
                .iter()
                .find(|(m, _)| m == mime)
                .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
        };
        assert_eq!(
            find(MIME_URI_LIST).as_deref(),
            Some("file:///tmp/a\r\nfile:///tmp/b\r\n")
        );
        assert_eq!(
            find(MIME_GNOME_FILES).as_deref(),
            Some("copy\nfile:///tmp/a\nfile:///tmp/b")
        );
        assert_eq!(find(MIME_TEXT).as_deref(), Some("first\nsecond"));
    }

    #[test]
    fn concealed_plain_text_writes_kde_password_manager_hint() {
        let items = [vec![
            rep(UTI_TEXT, b"https://shelf-host.example.ts.net/#token=demo"),
            rep(CONCEALED_UTI, b""),
        ]];
        let formats = formats_to_write(&items, true).unwrap();
        let find = |mime: &str| {
            formats
                .iter()
                .find(|(m, _)| m == mime)
                .map(|(_, b)| b.as_slice())
        };
        assert_eq!(
            find("x-kde-passwordManagerHint"),
            Some(b"secret".as_slice())
        );
        assert_eq!(
            find(MIME_TEXT),
            Some(b"https://shelf-host.example.ts.net/#token=demo".as_slice())
        );
        assert_eq!(find(SHELF_INTERNAL_MIME), Some(b"1".as_slice()));
    }
}
