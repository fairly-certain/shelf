//! Which page a clip came from: found in what each browser writes, searched by, and forgotten.

use crate::IngestSourceApp;

use super::{capture, erase, files_containing, files_under, open, png, rep, send, text};
use crate::{ShelfStore, SiteIcon, Wait, clean_icon};
use shelf_core::{Clock, FakeClock, ParsedQuery};
use shelf_protocol::{ClipItem, ContentKind};

const SOURCE_URL: &str = "org.chromium.source-url";
/// What WebKit made of `<p>Fish &amp; chips</p>` at `https://news.example/story?id=1`, by
/// `-[WKWebView createWebArchiveDataWithCompletionHandler:]` on macOS 27.3. Safari adds one of these
/// to every selection copied from a page.
const SAFARI_ARCHIVE: &[u8] =
    b"bplist00\xD1\x01\x02_\x10\x0FWebMainResource\xD5\x03\x04\x05\x06\x07\x08\x09\x0A\x0B\x0C\
    ^WebResourceURL_\x10\x1BWebResourceTextEncodingName_\x10\x0FWebResourceData_\x10\x13WebR\
    esourceMIMEType_\x10\x14WebResourceFrameName_\x10\x1Fhttps://news.example/story?id=1UUTF\
    -8O\x10><html><head></head><body><p>Fish &amp; chips</p></body></html>Ytext/htmlP\x00\
    \x08\x00\x0B\x00\x1D\x00(\x007\x00U\x00g\x00}\x00\x94\x00\xB6\x00\xBC\x00\xFD\x01\x07\
    \x00\x00\x00\x00\x00\x00\x02\x01\x00\x00\x00\x00\x00\x00\x00\x0D\x00\x00\x00\x00\x00\x00\
    \x00\x00\x00\x00\x00\x00\x00\x00\x01\x08";

fn from_page(store: &mut ShelfStore, clock: &FakeClock, words: &str, page: &str) -> ClipItem {
    clock.advance(1_000);
    capture(
        store,
        &[vec![text(words), rep(SOURCE_URL, page)]],
        None,
        clock,
    )
}

fn at(site: &str) -> ParsedQuery {
    ParsedQuery::parse(&format!("site:{site}"))
}

#[test]
fn safari_says_which_page_inside_its_web_archive() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let archive = rep("com.apple.webarchive", SAFARI_ARCHIVE);
    let item = capture(&mut store, &[vec![text("Fish"), archive]], None, &clock);
    assert_eq!(item.kind, ContentKind::Text);
    let page = "https://news.example/story?id=1";
    assert_eq!(item.source_url.as_deref(), Some(page));

    // Damaged anywhere, it is still a clip, and never the end of Shelf.
    for cut in 0..SAFARI_ARCHIVE.len() {
        let mut damaged = SAFARI_ARCHIVE.to_vec();
        damaged[cut] = !damaged[cut];
        let archive = rep("com.apple.webarchive", &damaged);
        capture(&mut store, &[vec![text("Fish"), archive]], None, &clock);
        let archive = rep("com.apple.webarchive", &SAFARI_ARCHIVE[..=cut]);
        capture(&mut store, &[vec![text("Fish"), archive]], None, &clock);
    }
}

#[test]
fn clips_are_found_by_site_here_and_on_the_other_device() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dirs[0].path(), "mac");
    let hub = from_page(
        &mut store,
        &clock,
        "one",
        "https://www.github.com/a?token=1",
    );
    let gist = from_page(&mut store, &clock, "two", "https://gist.github.com/b");
    let lure = from_page(
        &mut store,
        &clock,
        "three",
        "https://notgithub.com/github.com",
    );
    let internal = from_page(&mut store, &clock, "four", "chrome://settings/github.com");
    let film = from_page(&mut store, &clock, "five", "https://netflix.com/");
    capture(&mut store, &[vec![text("github.com")]], None, &clock);
    // Kept as given, whatever is shown of it.
    let kept = internal.source_url.as_deref();
    assert_eq!(kept, Some("chrome://settings/github.com"));

    let mut other = open(dirs[1].path(), "linux");
    send(&store, &mut other, &mut 0, &clock);
    for store in [&store, &other] {
        let found = |query: &ParsedQuery| -> Vec<_> {
            let page = store.search(query, 10, 0).unwrap();
            page.items.iter().map(|item| item.id).collect()
        };
        assert_eq!(found(&at("github.com")), [gist.id, hub.id]);
        assert_eq!(
            found(&at("https://www.GitHub.com/anything")),
            [gist.id, hub.id]
        );
        assert_eq!(found(&at("gith")), [gist.id, hub.id]);
        assert_eq!(found(&at("notgithub.com")), [lure.id]);
        assert_eq!(found(&at("x.com")), []);
        assert_eq!(found(&at("netflix.com")), [film.id]);
        assert_eq!(found(&ParsedQuery::parse("site:github.com one")), [hub.id]);
    }
}

#[test]
fn the_same_thing_copied_on_another_page_is_one_clip_from_the_page_copied_last() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "linux");
    let copy = |store: &mut ShelfStore, page: Option<&str>, app: &str| {
        clock.advance(1_000);
        let html = rep("public.html", "<b>npm install</b>");
        let mut formats = vec![text("npm install"), html];
        formats.extend(page.map(|page| rep(SOURCE_URL, page)));
        let app = IngestSourceApp {
            bundle_id: app.into(),
            name: app.into(),
            accent_argb: None,
            icon_png: None,
        };
        capture(store, &[formats], Some(&app), &clock)
    };
    let first = copy(&mut store, Some("https://zebrafinch.example/one"), "chrome");
    let utis: Vec<_> = first.representations.iter().map(|r| &r.uti).collect();
    assert_eq!(utis, ["public.utf8-plain-text", "public.html"]);
    let wait = Wait {
        until_ms: 77,
        is_private: false,
    };
    store
        .save_site_icon("zebrafinch.example", Err(wait))
        .unwrap();

    let page = "https://docs.example/two";
    let again = copy(&mut store, Some(page), "firefox");
    assert_eq!(again.id, first.id);
    assert_eq!(again.source_url.as_deref(), Some(page));
    assert_eq!(again.source_app.unwrap().name, "firefox");
    let found = |query| store.search(&at(query), 10, 0).unwrap().items.len();
    assert_eq!((found("docs.example"), found("zebrafinch.example")), (1, 0));
    let icon = store.site_icon("zebrafinch.example").unwrap();
    assert_eq!(icon, SiteIcon::Unknown);

    // Copied somewhere that has no address, it still came from the last page known.
    let elsewhere = copy(&mut store, None, "zed");
    assert_eq!(elsewhere.id, first.id);
    assert_eq!(elsewhere.source_url.as_deref(), Some(page));
}

#[test]
fn an_icon_is_kept_once_per_site_and_goes_with_its_last_clip() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let first = from_page(&mut store, &clock, "one", "https://zebrafinch.example/a");
    let second = from_page(
        &mut store,
        &clock,
        "two",
        "https://www.zebrafinch.example/b",
    );
    from_page(&mut store, &clock, "three", "https://other.example/");
    let site = "zebrafinch.example";
    assert_eq!(store.site_icon(site).unwrap(), SiteIcon::Unknown);

    for is_private in [true, false] {
        let until_ms = 77;
        let wait = Wait {
            until_ms,
            is_private,
        };
        assert_eq!(store.save_site_icon(site, Err(wait)).unwrap(), None);
        assert_eq!(store.site_icon(site).unwrap(), SiteIcon::NotUntil(wait));
    }

    let icon = clean_icon(&png(3)).unwrap();
    let hash = store
        .save_site_icon(site, Ok(icon.clone()))
        .unwrap()
        .unwrap();
    store
        .save_site_icon("other.example", Ok(icon.clone()))
        .unwrap();
    assert_eq!(store.site_icon(site).unwrap(), SiteIcon::Here(hash));
    assert_eq!(store.blobs().get_thumb(hash).unwrap(), Some(icon.clone()));
    assert_eq!(files_under(&dir.path().join("thumbs")).len(), 1);

    erase(&mut store, first.id, &clock);
    assert_eq!(store.site_icon(site).unwrap(), SiteIcon::Here(hash));
    erase(&mut store, second.id, &clock);
    assert_eq!(store.site_icon(site).unwrap(), SiteIcon::Unknown);
    // Nothing says that anyone was there, and the picture stays for the site that shares it.
    let left = files_containing(dir.path(), &[b"zebrafinch".to_vec()]);
    assert!(left.is_empty(), "{left:?}");
    assert!(store.blobs().get_thumb(hash).unwrap().is_some());

    // An answer that comes after the last clip has gone.
    assert_eq!(store.save_site_icon(site, Ok(icon)).unwrap(), None);
    assert_eq!(store.site_icon(site).unwrap(), SiteIcon::Unknown);
    let newest = store.latest_item(None, None).unwrap().unwrap();
    erase(&mut store, newest.id, &clock);
    assert!(store.blobs().get_thumb(hash).unwrap().is_none());
    assert_eq!(clock.now_unix_ms(), 1_766_586_003_000);
}

#[test]
fn only_a_plain_picture_of_a_sensible_size_is_an_icon() {
    let picture = |width, height, format| {
        let picture = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([200, 30, 30, 255]),
        ));
        let mut out = std::io::Cursor::new(Vec::new());
        let picture = match format {
            image::ImageFormat::Jpeg => picture.to_rgb8().into(),
            _ => picture,
        };
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    };
    use image::ImageFormat::{Bmp, Gif, Ico, Jpeg, Png, Tiff, WebP};
    for format in [Png, Ico, Jpeg, Gif, WebP] {
        let icon = clean_icon(&picture(200, 100, format)).unwrap();
        let icon = image::load_from_memory_with_format(&icon, WebP).unwrap();
        assert_eq!((icon.width(), icon.height()), (64, 32), "{format:?}");
    }
    let vector = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#;
    let empty = image::RgbaImage::new(16, 16);
    let mut clear = std::io::Cursor::new(Vec::new());
    empty.write_to(&mut clear, Png).unwrap();
    for refused in [
        vector.to_vec(),
        b"<!doctype html><title>Not found</title>".to_vec(),
        picture(16, 16, Bmp),
        picture(16, 16, Tiff),
        picture(1025, 2, Png),
        clear.into_inner(),
        Vec::new(),
    ] {
        assert_eq!(clean_icon(&refused), None);
    }
}
