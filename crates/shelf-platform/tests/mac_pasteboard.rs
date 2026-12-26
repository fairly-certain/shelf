//! Clipboard reads and writes against real private pasteboards, with the source app in another
//! process. Never touches the general pasteboard.

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
#[expect(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    reason = "home(time, process): a test that drives real source-app processes; it has no #[test]"
)]
mod mac {
    #![allow(unsafe_code)]

    use std::ffi::c_void;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::OnceLock;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rune_objc::app_kit::{NSPasteboard, NSPasteboardItem};
    use rune_objc::cf::NSString;
    use rune_objc::foundation::{NSData, NSMutableArray};
    use rune_objc::retained::{Retained, autoreleasepool};
    use rune_objc::runtime::{AnyObject, BOOL, Class, Imp, Sel, objc_getProtocol};
    use rune_objc::{class, msg_send, register_once, sel};
    use shelf_platform::{
        ActiveAppBackend, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot,
        FilePreviewBackend, MAX_REPRESENTATION_BYTES, MacClipboard, MacWorkspace, MissingReason,
        MissingRepresentation, SHELF_INTERNAL_UTI, SOURCE_URL_UTI,
    };

    const TEXT: &str = "public.utf8-plain-text";
    const HTML: &str = "public.html";
    const FILE: &str = "public.file-url";
    const CUSTOM: &str = "dev.fairlycertain.test.custom";
    const CONCEALED: &str = "org.nspasteboard.ConcealedType";
    const SOURCE_ARG: &str = "--source-app";

    pub(super) fn main() {
        shelf_platform::run_helper_if_requested();
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().is_some_and(|a| a == SOURCE_ARG) {
            return source_app(&args[1], &args[2]);
        }
        let filter = args.iter().find(|a| !a.starts_with('-'));
        let cases: &[(&str, fn())] = &[
            ("several_files_stay_several", several_files_stay_several),
            ("type_order_is_kept", type_order_is_kept),
            ("no_app_is_told_the_page", no_app_is_told_the_page),
            ("flattened_files_are_split", flattened_files_are_split),
            ("stuck_app_costs_one_type", stuck_app_costs_one_type),
            ("newer_copy_ends_a_stuck_read", newer_copy_ends_a_stuck_read),
            (
                "endless_stuck_copies_are_given_up",
                endless_stuck_copies_are_given_up,
            ),
            ("cleared_then_written_is_read", cleared_then_written_is_read),
            ("declared_then_filled_is_read", declared_then_filled_is_read),
            (
                "each_copy_gets_its_own_time_to_fill",
                each_copy_gets_its_own_time_to_fill,
            ),
            (
                "marked_copies_are_never_asked",
                marked_copies_are_never_asked,
            ),
            (
                "a_private_window_gives_nothing_away",
                a_private_window_gives_nothing_away,
            ),
            ("oversized_type_is_reported", oversized_type_is_reported),
            (
                "changing_board_is_never_mixed",
                changing_board_is_never_mixed,
            ),
            (
                "icons_are_small_and_drawn_once",
                icons_are_small_and_drawn_once,
            ),
            ("read_cost", read_cost),
        ];
        for (name, case) in cases {
            if filter.is_none_or(|f| name.contains(f.as_str())) {
                let started = Instant::now();
                autoreleasepool(case);
                eprintln!("ok {name} ({} ms)", started.elapsed().as_millis());
            }
        }
    }

    // --- Tests -----------------------------------------------------------------------------------

    fn several_files_stay_several() {
        let board = MacClipboard::unique().unwrap();
        let items: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|n| vec![rep(FILE, &format!("file:///tmp/{n}.txt")), rep(TEXT, n)])
            .collect();
        board.write_items(&items, false).unwrap();
        let snap = read_in_background(&board);
        assert_eq!(snap.items, items);
        assert!(snap.missing.is_empty() && !snap.is_internal);

        // Marked: still three items, one marker, and it comes after the types that matter.
        board.write_items(&items, true).unwrap();
        let snap = read_in_background(&board);
        assert!(snap.is_internal);
        assert_eq!(
            names(&snap),
            [
                vec![FILE, TEXT, SHELF_INTERNAL_UTI],
                vec![FILE, TEXT],
                vec![FILE, TEXT]
            ]
        );
    }

    fn type_order_is_kept() {
        let board = MacClipboard::unique().unwrap();
        let mut item = vec![rep(CUSTOM, "native"), rep(HTML, "<b>x</b>"), rep(TEXT, "x")];
        for _ in 0..2 {
            board.write_representations(&item, false).unwrap();
            assert_eq!(read_in_background(&board).items, [item.clone()]);
            item.reverse();
        }
    }

    fn flattened_files_are_split() {
        let board = MacClipboard::unique().unwrap();
        let flat = [
            rep(FILE, "file:///a"),
            rep(FILE, "file:///b"),
            rep(FILE, "file:///c"),
        ];
        board.write_representations(&flat, false).unwrap();
        assert_eq!(
            read_in_background(&board).items,
            flat.map(|r| vec![r]).to_vec()
        );
    }

    /// The source app supplied two types but never answers for HTML.
    fn stuck_app_costs_one_type() {
        let board = MacClipboard::unique()
            .unwrap()
            .with_read_budget(Duration::from_millis(1500), Duration::from_secs(20));
        let _app = SourceApp::start(&board, "stuck");

        let started = Instant::now();
        let (snap, worst) = read_while_main_thread_works(&board);
        assert_eq!(
            snap.items,
            [vec![rep(TEXT, "ready"), rep(CUSTOM, "native")]]
        );
        assert_eq!(snap.missing, [missing(0, HTML, MissingReason::TimedOut)]);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        // The main thread could still poll and write other pasteboards throughout.
        assert!(
            worst < Duration::from_secs(1),
            "main thread stalled {worst:?}"
        );
        eprintln!(
            "   stuck app: read took {} ms, longest main-thread call {:.2} ms",
            started.elapsed().as_millis(),
            worst.as_secs_f64() * 1e3
        );
    }

    fn newer_copy_ends_a_stuck_read() {
        let board = MacClipboard::unique()
            .unwrap()
            .with_read_budget(Duration::from_secs(20), Duration::from_secs(20));
        let _app = SourceApp::start(&board, "stuck");
        let started = Instant::now();
        let snap = std::thread::scope(|s| {
            let read = s.spawn(|| board.read_snapshot().unwrap());
            // The board is shared state, so write through a second handle on this thread.
            std::thread::sleep(Duration::from_millis(300));
            open(&board).clear_contents();
            set_text(&board, "newer");
            read.join().unwrap()
        });
        assert_eq!(snap.items, [vec![rep(TEXT, "newer")]]);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
    }

    /// An app that copies again every 400 ms and never answers for any of it, for ten seconds.
    fn endless_stuck_copies_are_given_up() {
        let board = MacClipboard::unique().unwrap();
        let _app = SourceApp::start(&board, "stuck-churn");
        let started = Instant::now();
        assert!(read_result_in_background(&board).is_err());
        let took = started.elapsed();
        assert!(took < Duration::from_secs(6), "{took:?}");
    }

    /// Clearing moves the change count and writing does not, so nothing says to look again.
    fn cleared_then_written_is_read() {
        let board = MacClipboard::unique().unwrap();
        for _ in 0..5 {
            open(&board).clear_contents();
            let snap = read_then(&board, || set_text(&board, "late")).unwrap();
            assert_eq!(snap.items, [vec![rep(TEXT, "late")]]);
        }
        open(&board).clear_contents();
        assert!(read_in_background(&board).items.is_empty());
    }

    fn declared_then_filled_is_read() {
        let board = MacClipboard::unique().unwrap();
        declare(&board, &[TEXT]);
        let snap = read_then(&board, || set_text(&board, "late")).unwrap();
        assert_eq!(snap.items, [vec![rep(TEXT, "late")]]);

        declare(&board, &[TEXT, HTML]);
        set_text(&board, "only text");
        let snap = read_in_background(&board);
        assert_eq!(snap.items, [vec![rep(TEXT, "only text")]]);
        assert_eq!(snap.missing, [missing(0, HTML, MissingReason::NotProvided)]);
    }

    /// The first copy uses up the time a type is given to be filled, and the second starts afresh.
    fn each_copy_gets_its_own_time_to_fill() {
        let board = MacClipboard::unique().unwrap();
        declare(&board, &[TEXT]);
        let started = Instant::now();
        let snap = std::thread::scope(|s| {
            let read = s.spawn(|| board.read_snapshot());
            let mut later = [150, 400].into_iter().zip([None, Some("late")]).peekable();
            while !read.is_finished() {
                run_loop_for(0.001);
                if let Some((_, text)) =
                    later.next_if(|(at, _)| started.elapsed() > Duration::from_millis(*at))
                {
                    text.map_or_else(|| declare(&board, &[TEXT]), |text| set_text(&board, text));
                }
            }
            read.join().unwrap().unwrap()
        });
        assert_eq!(snap.items, [vec![rep(TEXT, "late")]]);
    }

    /// The address says where the person was, and can hold a token.
    fn no_app_is_told_the_page() {
        let board = MacClipboard::unique().unwrap();
        let page = rep(SOURCE_URL_UTI, "https://a.ie/?token=1");
        let items = [vec![rep(TEXT, "x"), page.clone()], vec![page.clone()]];
        board.write_items(&items, true).unwrap();
        let pb = open(&board);
        let written = pb.string_for_type(&NSString::from_str(SOURCE_URL_UTI));
        assert!(written.is_none());
        let text = pb.string_for_type(&NSString::from_str(TEXT));
        assert_eq!(text.unwrap().to_string(), "x");
        // Nothing but an address is nothing to write.
        assert!(board.write_items(&[vec![page]], true).is_err());
    }

    /// The source app reports every request for data. A marked copy must cause none.
    fn marked_copies_are_never_asked() {
        for (mode, concealed) in [("lazy-concealed", true), ("lazy-internal", false)] {
            let board = MacClipboard::unique().unwrap();
            let app = SourceApp::start(&board, mode);
            let snap = read_in_background(&board);
            assert_eq!(app.stop(), "", "{mode}: the source app was asked for data");
            assert_eq!(
                (snap.is_concealed, snap.is_internal),
                (concealed, !concealed)
            );
            assert!(snap.items.iter().flatten().all(|r| r.bytes.is_empty()));
        }
        // The same app without a marker is asked, so the check above can fail.
        let board = MacClipboard::unique().unwrap();
        let app = SourceApp::start(&board, "lazy");
        assert_eq!(read_in_background(&board).items, [vec![rep(TEXT, "lazy")]]);
        assert_eq!(app.stop(), format!("asked {TEXT}\n"));
    }

    /// What Chromium's `ClipboardMac` does for an Incognito window: no marker, only a time to live.
    fn a_private_window_gives_nothing_away() {
        const PAGE: &str = SOURCE_URL_UTI;
        for is_private in [false, true] {
            let board = MacClipboard::unique().unwrap();
            let pb = open(&board);
            pb.clear_contents();
            if is_private {
                // SAFETY: `+dateWithTimeIntervalSinceNow:` takes a double and returns a date.
                let date: *mut AnyObject =
                    unsafe { msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 300.0f64] };
                // SAFETY: Chromium and WebKit pass this private setter a date in the same way.
                let _: () = unsafe { msg_send![pb.as_objc_ptr(), _setExpirationDate: date] };
            }
            for (uti, content) in [(TEXT, "x"), (PAGE, "https://a.ie/?token=1")] {
                let (content, uti) = (NSString::from_str(content), NSString::from_str(uti));
                assert!(pb.set_string_for_type(&content, &uti));
            }
            let snap = read_in_background(&board);
            assert_eq!(snap.is_concealed, is_private);
            let bytes = snap.items.iter().flatten().map(|rep| rep.bytes.len());
            assert_eq!(bytes.sum::<usize>() > 0, !is_private);
        }
    }

    fn oversized_type_is_reported() {
        let board = MacClipboard::unique().unwrap();
        let size = MAX_REPRESENTATION_BYTES + 1;
        let item = [
            ClipboardRepresentation {
                uti: "public.tiff".into(),
                bytes: vec![7; size],
            },
            rep(TEXT, "caption"),
        ];
        board.write_representations(&item, false).unwrap();
        let snap = read_in_background(&board);
        assert_eq!(snap.items, [vec![rep(TEXT, "caption")]]);
        let reason = MissingReason::TooLarge {
            byte_size: u64::try_from(size).ok(),
        };
        assert_eq!(snap.missing, [missing(0, "public.tiff", reason)]);
    }

    /// Another app keeps replacing a pair of matching types. A read may fail, but may never pair
    /// one copy's text with another's HTML.
    fn changing_board_is_never_mixed() {
        let board = MacClipboard::unique().unwrap();
        let _app = SourceApp::start(&board, "churn");
        let mut good = 0;
        for _ in 0..60 {
            let Ok(snap) = read_result_in_background(&board) else {
                continue;
            };
            if let [item] = snap.items.as_slice()
                && let [a, b] = item.as_slice()
            {
                assert_eq!(a.bytes, b.bytes);
                good += 1;
            }
        }
        assert!(good > 10, "only {good} complete reads of 60");
    }

    /// Several threads ask at once while this one runs its run loop, as clipboard reads do.
    fn icons_are_small_and_drawn_once() {
        /// A PNG's `IHDR` holds width and height as big-endian `u32` at bytes 16 and 20.
        fn assert_small(png: Option<Vec<u8>>) {
            let png = png.expect("no icon");
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n") && png.len() < 32 * 1024);
            assert_eq!(png[16..24], [0, 0, 0, 64, 0, 0, 0, 64]);
        }
        let in_ci = std::env::var_os("CI").is_some();
        if in_ci
            && MacWorkspace
                .frontmost_app()
                .and_then(|app| app.icon_png)
                .is_none()
        {
            eprintln!("skipping icons_are_small_and_drawn_once on headless CI runner");
            return;
        }
        std::thread::scope(|s| {
            let threads = [(); 4].map(|()| {
                s.spawn(|| {
                    let front = MacWorkspace.frontmost_app().expect("no app is in front");
                    assert_small(front.icon_png);
                    let file = MacWorkspace.inspect_file(&std::env::current_exe().unwrap());
                    assert_small(file.thumb_png);
                })
            });
            while threads.iter().any(|t| !t.is_finished()) {
                run_loop_for(0.001);
            }
        });

        // The person using this Mac may switch apps meanwhile, so allow a few tries.
        let agreed = (0..5).any(|_| {
            run_loop_for(0.001);
            MacWorkspace.frontmost_app().map(|app| app.pid) == MacWorkspace.frontmost_pid()
        });
        assert!(agreed);
        let quickest = (0..20)
            .map(|_| {
                let started = Instant::now();
                assert_small(MacWorkspace.frontmost_app().and_then(|app| app.icon_png));
                started.elapsed()
            })
            .min();
        // Starting a helper takes over ten milliseconds; headless CI VMs have higher jitter.
        let ceiling = if in_ci {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(3)
        };
        assert!(quickest < Some(ceiling), "{quickest:?}");
    }

    /// Prints what the helper process adds to an ordinary copy.
    fn read_cost() {
        let board = MacClipboard::unique().unwrap();
        for (label, bytes) in [("text", 200), ("20 MB", 20 << 20)] {
            let item = [ClipboardRepresentation {
                uti: TEXT.into(),
                bytes: vec![b'x'; bytes],
            }];
            board.write_representations(&item, false).unwrap();
            let mut times: Vec<Duration> = (0..20)
                .map(|_| {
                    let started = Instant::now();
                    assert_eq!(read_in_background(&board).items[0][0].bytes.len(), bytes);
                    started.elapsed()
                })
                .collect();
            times.sort();
            eprintln!(
                "   {label}: median {:.1} ms, worst {:.1} ms",
                times[10].as_secs_f64() * 1e3,
                times[19].as_secs_f64() * 1e3
            );
        }
    }

    // --- Helpers ---------------------------------------------------------------------------------

    fn rep(uti: &str, bytes: &str) -> ClipboardRepresentation {
        ClipboardRepresentation {
            uti: uti.into(),
            bytes: bytes.into(),
        }
    }

    fn missing(item_index: usize, uti: &str, reason: MissingReason) -> MissingRepresentation {
        MissingRepresentation {
            item_index,
            uti: uti.into(),
            reason,
        }
    }

    fn names(snap: &ClipboardSnapshot) -> Vec<Vec<&str>> {
        snap.items
            .iter()
            .map(|item| item.iter().map(|r| r.uti.as_str()).collect())
            .collect()
    }

    fn read_result_in_background(
        board: &MacClipboard,
    ) -> Result<ClipboardSnapshot, shelf_platform::PlatformError> {
        read_then(board, || {})
    }

    fn read_in_background(board: &MacClipboard) -> ClipboardSnapshot {
        read_result_in_background(board).unwrap()
    }

    /// Reads on another thread, and runs `after` on this one 40 ms in.
    ///
    /// This thread runs its run loop meanwhile, as an app does. macOS relies on that: it asks the
    /// writing app for types with no data yet, and for conversions such as RTF to plain text.
    fn read_then(
        board: &MacClipboard,
        after: impl FnOnce(),
    ) -> Result<ClipboardSnapshot, shelf_platform::PlatformError> {
        let mut after = Some(after);
        let started = Instant::now();
        std::thread::scope(|s| {
            let read = s.spawn(|| board.read_snapshot());
            while !read.is_finished() {
                run_loop_for(0.001);
                if started.elapsed() > Duration::from_millis(40)
                    && let Some(after) = after.take()
                {
                    after();
                }
            }
            read.join().unwrap()
        })
    }

    /// Reads on another thread while this one polls and writes, and reports the longest call.
    fn read_while_main_thread_works(board: &MacClipboard) -> (ClipboardSnapshot, Duration) {
        let other = MacClipboard::unique().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(move || tx.send(board.read_snapshot().unwrap()).unwrap());
            let mut worst = Duration::ZERO;
            loop {
                let started = Instant::now();
                board.change_count().unwrap();
                other.write_plain_text("busy", true).unwrap();
                worst = worst.max(started.elapsed());
                if let Ok(snap) = rx.recv_timeout(Duration::from_millis(5)) {
                    return (snap, worst);
                }
            }
        })
    }

    fn open(board: &MacClipboard) -> Retained<NSPasteboard> {
        open_named(&board.name().unwrap())
    }

    fn open_named(name: &str) -> Retained<NSPasteboard> {
        assert!(name != "Apple CFPasteboard general");
        let name = NSString::from_str(name);
        // SAFETY: `+[NSPasteboard pasteboardWithName:]` returns an autoreleased pasteboard.
        let raw: *mut NSPasteboard =
            unsafe { msg_send![class!(NSPasteboard), pasteboardWithName: name.as_objc_ptr()] };
        // SAFETY: Retains `raw` if non-null.
        unsafe { Retained::retain_raw(raw) }.unwrap()
    }

    fn set_text(board: &MacClipboard, text: &str) {
        let (text, uti) = (NSString::from_str(text), NSString::from_str(TEXT));
        assert!(open(board).set_string_for_type(&text, &uti));
    }

    /// `declareTypes:owner:` with no owner: the types appear at once, their data later.
    fn declare(board: &MacClipboard, types: &[&str]) {
        let names = NSMutableArray::with_capacity(types.len());
        for uti in types {
            // SAFETY: A live `NSString`, retained by the array.
            names.add_object(unsafe { &*NSString::from_str(uti).as_objc_ptr() });
        }
        let no_owner: *const AnyObject = std::ptr::null();
        // SAFETY: `names` is an array of strings and a nil owner is allowed.
        let _: isize = unsafe {
            msg_send![open(board).as_objc_ptr(), declareTypes: names.as_ptr(), owner: no_owner]
        };
    }

    // --- The app that copied, in its own process -------------------------------------------------

    struct SourceApp(Child);

    impl SourceApp {
        fn start(board: &MacClipboard, mode: &str) -> Self {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([SOURCE_ARG, &board.name().unwrap(), mode])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = [0u8; 6];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut line)
                .unwrap();
            assert_eq!(&line, b"ready\n");
            Self(child)
        }

        /// Stops the app and returns what it printed since it was ready.
        fn stop(mut self) -> String {
            self.0.kill().unwrap();
            let mut log = String::new();
            for line in BufReader::new(self.0.stdout.take().unwrap()).lines() {
                log.push_str(&line.unwrap());
                log.push('\n');
            }
            log
        }
    }

    impl Drop for SourceApp {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRun();
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_early: u8) -> i32;
    }

    fn run_loop_for(seconds: f64) {
        // SAFETY: The default mode is a constant, and this runs the calling thread's own run loop.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, 1) };
    }

    fn say(line: &str) {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}").unwrap();
        out.flush().unwrap();
    }

    fn source_app(name: &str, mode: &str) {
        // Leave when the test process goes away, however it ends.
        std::thread::spawn(|| {
            drop(std::io::stdin().read_to_end(&mut Vec::new()));
            std::process::exit(0);
        });
        let pb = open_named(name);
        if mode == "churn" {
            for n in 0u64..=u64::MAX {
                autoreleasepool(|| {
                    let item = new_item();
                    for uti in [TEXT, HTML] {
                        let data = NSData::with_bytes(n.to_string().as_bytes());
                        assert!(item.set_data_for_type(&data, &NSString::from_str(uti)));
                    }
                    publish(&pb, &item);
                });
                if n == 0 {
                    say("ready");
                }
                // Gaps from none to 28 ms, either side of how long one read takes.
                std::thread::sleep(Duration::from_millis(n % 8 * 4));
            }
        }

        if mode == "stuck-churn" {
            // Never runs its run loop, so nothing it promises arrives.
            for n in 0..25 {
                autoreleasepool(|| {
                    let item = new_item();
                    promise(&item, TEXT);
                    publish(&pb, &item);
                });
                if n == 0 {
                    say("ready");
                }
                std::thread::sleep(Duration::from_millis(400));
            }
            return;
        }

        let item = new_item();
        let set = |uti: &str, text: &str| {
            let data = NSData::with_bytes(text.as_bytes());
            assert!(item.set_data_for_type(&data, &NSString::from_str(uti)));
        };
        match mode {
            "stuck" => {
                set(TEXT, "ready");
                promise(&item, HTML);
                set(CUSTOM, "native");
            }
            "lazy" => promise(&item, TEXT),
            "lazy-concealed" | "lazy-internal" => {
                promise(&item, TEXT);
                let marker = if mode == "lazy-internal" {
                    SHELF_INTERNAL_UTI
                } else {
                    CONCEALED
                };
                set(marker, "");
            }
            other => panic!("unknown source app mode {other}"),
        }
        publish(&pb, &item);
        say("ready");
        // SAFETY: Runs this thread's run loop, which delivers the data requests.
        unsafe { CFRunLoopRun() };
    }

    /// Leaves `uti` to be supplied by [`provide`] when some app asks for it.
    fn promise(item: &NSPasteboardItem, uti: &str) {
        static CLASS: OnceLock<&'static Class> = OnceLock::new();
        let class = register_once(&CLASS, class!(NSObject), c"ShelfTestProvider", |builder| {
            let imp: unsafe extern "C-unwind" fn(
                *mut AnyObject,
                Sel,
                *mut AnyObject,
                *mut NSPasteboardItem,
                *const AnyObject,
            ) = provide;
            // SAFETY: Both are plain function pointers of the same size, and `v@:@@@` describes
            // `provide`: void, self, selector and three objects.
            let added = unsafe {
                let imp = std::mem::transmute::<
                    unsafe extern "C-unwind" fn(
                        *mut AnyObject,
                        Sel,
                        *mut AnyObject,
                        *mut NSPasteboardItem,
                        *const AnyObject,
                    ),
                    Imp,
                >(imp);
                builder.add_method(sel!(pasteboard:item:provideDataForType:), imp, c"v@:@@@")
            };
            assert!(added);
            // SAFETY: Looks up a protocol by name; AppKit is linked, so it is registered.
            let protocol =
                unsafe { objc_getProtocol(c"NSPasteboardItemDataProvider".as_ptr()).as_ref() };
            assert!(builder.add_protocol(protocol.unwrap()));
        });
        // SAFETY: `+new` returns an owned (+1) instance.
        let provider = unsafe {
            let raw: *mut AnyObject = msg_send![class, new];
            Retained::from_retained(raw)
        }
        .unwrap();
        let types = NSMutableArray::with_capacity(1);
        // SAFETY: A live `NSString`, retained by the array.
        types.add_object(unsafe { &*NSString::from_str(uti).as_objc_ptr() });
        // SAFETY: `provider` implements the one required `NSPasteboardItemDataProvider` method, and
        // the item retains it.
        let _: BOOL = unsafe {
            msg_send![
                item.as_objc_ptr(),
                setDataProvider: provider.as_ptr(),
                forTypes: types.as_ptr()
            ]
        };
    }

    unsafe extern "C-unwind" fn provide(
        _this: *mut AnyObject,
        _cmd: Sel,
        _pasteboard: *mut AnyObject,
        item: *mut NSPasteboardItem,
        uti: *const AnyObject,
    ) {
        // SAFETY: AppKit passes a live `NSString`.
        let uti = unsafe { NSString::retain_ptr(uti) }.unwrap();
        if uti.to_string_utf8() == HTML {
            // Stuck: macOS itself gives up after two minutes.
            std::thread::sleep(Duration::from_secs(600));
        }
        say(&format!("asked {}", uti.to_string_utf8()));
        // SAFETY: AppKit passes the live item it wants filled.
        let item = unsafe { Retained::retain_raw(item) }.unwrap();
        assert!(item.set_data_for_type(&NSData::with_bytes(b"lazy"), &uti));
    }

    fn new_item() -> Retained<NSPasteboardItem> {
        // SAFETY: `+new` returns an owned (+1) instance.
        let raw: *mut NSPasteboardItem = unsafe { msg_send![class!(NSPasteboardItem), new] };
        // SAFETY: Takes over that +1.
        unsafe { Retained::from_retained(raw) }.unwrap()
    }

    fn publish(pb: &NSPasteboard, item: &NSPasteboardItem) {
        let items = NSMutableArray::with_capacity(1);
        // SAFETY: `item` is live, and the array retains it.
        items.add_object(unsafe { &*item.as_objc_ptr() });
        pb.clear_contents();
        // SAFETY: The only element is an `NSPasteboardItem`.
        assert!(unsafe { pb.write_objects(&items) });
    }
}
