//! The web page a clip was copied from: the site to name, the part of the address fit to show, and
//! the way back to the words that were copied.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::{Host, Url};

/// Longest address worth keeping beside a clip. A page can be a `data:` address of any size.
pub const MAX_ADDRESS_BYTES: usize = 16 * 1024;
/// A clip up to this many words is looked for on its page whole. For a longer one the page is asked
/// for the words it starts and ends with.
const WHOLE_WORDS: usize = 12;
const END_WORDS: usize = 6;
/// More than this in one unbroken run of characters is not worth looking for.
const MAX_RUN_BYTES: usize = 600;

/// An address any browser can open. Pages inside a browser, extensions, files, and servers on the
/// machine the clip came from are not pages in this sense.
///
/// The rest of an address can hold a password or a token. Show [`Self::site`] and [`Self::path`], and
/// use [`Self::link`] only to open it.
#[derive(Clone, PartialEq, Eq)]
pub struct Page {
    url: Url,
    site: String,
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Page")
            .field("site", &self.site)
            .finish_non_exhaustive()
    }
}

impl Page {
    #[must_use]
    pub fn parse(address: &str) -> Option<Self> {
        let url = Url::parse(address).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let is_reachable = match url.host()? {
            Host::Domain(name) => {
                let name = name.trim_end_matches('.');
                name != "localhost" && !name.ends_with(".localhost")
            }
            Host::Ipv4(ip) => !(ip.is_loopback() || ip.is_unspecified()),
            Host::Ipv6(ip) => {
                let ip = ip.to_canonical();
                !(ip.is_loopback() || ip.is_unspecified())
            }
        };
        let site = authority(&url)?;
        let site = without_www(&site).to_owned();
        is_reachable.then_some(Self { url, site })
    }

    /// The site by name: `github.com`, without `www.`, and with the port when it is not the usual one.
    #[must_use]
    pub fn site(&self) -> &str {
        &self.site
    }

    /// [`Self::site`] as people write it: `fáilte.ie`, not `xn--filte-xqa.ie`. To show and to say,
    /// never to compare. A name that could pass for another one stays in code.
    #[must_use]
    pub fn name(&self) -> String {
        let labels = self.site.split('.').map(readable_label);
        labels.collect::<Vec<_>>().join(".")
    }

    /// The path, readable, and empty for a site's front page. Never what follows a `?` or a `#`.
    #[must_use]
    pub fn path(&self) -> String {
        let path = self.url.path().trim_end_matches('/');
        let decoded = percent_decoded(path);
        decoded.unwrap_or_else(|| path.to_owned())
    }

    /// The site's front page over https, which is where its icon is looked for.
    #[must_use]
    pub fn front(&self) -> Option<String> {
        Some(format!("https://{}/", authority(&self.url)?))
    }

    /// Whether the name could be one that everyone can reach. The addresses it resolves to have the
    /// last word: see [`is_public_ip`].
    #[must_use]
    pub fn may_be_public(&self) -> bool {
        // The last two are not for name servers at all: Tor (RFC 7686) and I2P.
        const PRIVATE: [&str; 11] = [
            "local", "internal", "intranet", "lan", "home", "corp", "private", "test", "arpa",
            "onion", "i2p",
        ];
        match self.url.host() {
            Some(Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                name.rsplit_once('.')
                    .is_some_and(|(_, top)| !PRIVATE.contains(&top))
            }
            Some(Host::Ipv4(ip)) => is_public_ip(ip.into()),
            Some(Host::Ipv6(ip)) => is_public_ip(ip.into()),
            None => false,
        }
    }

    /// The address as it was given. With `words`, a browser scrolls to them and highlights them. If
    /// the page has changed it opens at the top.
    #[must_use]
    pub fn link(&self, words: Option<&str>) -> String {
        let mut url = self.url.clone();
        if let Some(words) = words.and_then(text_directive) {
            let fragment = url.fragment().unwrap_or_default();
            let fragment = fragment.split(":~:").next().unwrap_or_default();
            let fragment = format!("{fragment}:~:text={words}");
            url.set_fragment(Some(&fragment));
        }
        url.into()
    }

    /// Whether the app called `name` is this site in a window of its own, as Slack is
    /// `app.slack.com`. Then the app says more than the site.
    #[must_use]
    pub fn is_app(&self, name: &str) -> bool {
        let name = name.replace(char::is_whitespace, "").to_lowercase();
        self.site.split('.').any(|label| label == name)
    }
}

/// Turns what was typed after `site:` into the form [`Page::site`] has. A pasted address counts as
/// its site.
#[must_use]
pub fn site_filter(typed: &str) -> String {
    let typed = typed.trim().to_lowercase();
    let rest = typed.split_once("://").map_or(&*typed, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.trim_matches('.');
    let host = if host.is_ascii() {
        host.to_owned()
    } else {
        Url::parse(&format!("https://{host}"))
            .ok()
            .and_then(|url| authority(&url))
            .unwrap_or_else(|| host.to_owned())
    };
    without_www(&host).to_owned()
}

/// Whether everyone on the internet reaches the same machine at `ip`.
#[must_use]
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    let [.., high, low] = s;
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        // How an IPv6-only network reaches an IPv4 address.
        return is_public_v4(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)));
    }
    // Only this eighth of the space has been given out. Tunnels and examples are inside it.
    (0x2000..0x4000).contains(&s[0])
        && !(s[0] == 0x2001 && s[1] < 0x200)
        && !(s[0] == 0x2001 && s[1] == 0xdb8)
        && s[0] != 0x2002
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}

/// Host and any unusual port.
fn authority(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_end_matches('.');
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn without_www(host: &str) -> &str {
    host.strip_prefix("www.")
        .filter(|rest| rest.contains('.'))
        .unwrap_or(host)
}

/// One part of a site's name, out of code when no part of it can be taken for a plain Latin letter
/// that it is not.
fn readable_label(label: &str) -> String {
    // Each stands alone: the accented letters of European languages, and scripts that look nothing
    // like Latin. Cyrillic and Greek do, and so do the letters left out of the first.
    let scripts: [fn(char) -> bool; 6] = [
        |c| {
            let is_accented = matches!(c, 'ß'..='ö' | 'ø'..='ž');
            c.is_ascii_lowercase() || is_accented && !matches!(c, 'ı' | 'ĸ' | 'ŀ' | 'ŉ')
        },
        |c| matches!(c, '々' | 'ぁ'..='ゖ' | 'ァ'..='ヺ' | 'ー' | '一'..='鿿'),
        |c| matches!(c, '가'..='힣'),
        |c| matches!(c, 'ء'..='ي' | 'ٱ'..='ۓ'),
        |c| matches!(c, 'א'..='ת'),
        |c| matches!(c, '\u{900}'..='\u{963}' | '\u{966}'..='\u{96f}'),
    ];
    if !label.starts_with("xn--") {
        return label.to_owned();
    }
    let (plain, decoded) = idna::domain_to_unicode(label);
    let is_one_script = scripts.iter().any(|is_own| {
        let mut letters = plain.chars();
        letters.all(|c| is_own(c) || c.is_ascii_digit() || c == '-')
    });
    if decoded.is_ok() && is_one_script {
        plain
    } else {
        label.to_owned()
    }
}

/// `None` when the plain form is not text, or holds anything that would not show as itself.
fn percent_decoded(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let byte = (bytes[at] == b'%')
            .then(|| path.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(byte.unwrap_or(bytes[at]));
        at += if byte.is_some() { 3 } else { 1 };
    }
    let text = String::from_utf8(out).ok()?;
    let is_plain = |c: char| {
        !c.is_control()
            && (c == ' ' || !c.is_whitespace())
            && !matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    text.chars().all(is_plain).then_some(text)
}

/// What a text fragment says to look for (<https://wicg.github.io/scroll-to-text-fragment/>). Words
/// must be whole, and the start and the end must each lie within one paragraph or table cell.
fn text_directive(text: &str) -> Option<String> {
    let mut blocks = text
        .split(['\n', '\r', '\t'])
        .map(|block| block.split_whitespace().collect::<Vec<_>>())
        .filter(|words| !words.is_empty());
    let first = blocks.next()?;
    let last = blocks.next_back();
    let escaped = |words: &[&str]| -> Option<String> {
        let run = words.join(" ");
        (run.len() <= MAX_RUN_BYTES).then(|| escape(&run))
    };
    if last.is_none() && first.len() <= WHOLE_WORDS {
        return escaped(&first);
    }
    let last = last.as_ref().unwrap_or(&first);
    let start = escaped(&first[..first.len().min(END_WORDS)])?;
    let end = escaped(&last[last.len().saturating_sub(END_WORDS)..])?;
    Some(format!("{start},{end}"))
}

/// A dash and a comma mean something in a text fragment, so everything but letters and digits goes
/// in as a number.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_named_by_its_site_and_shows_no_more_than_its_path() {
        let shown = |address: &str| {
            let page = Page::parse(address)?;
            Some((page.site().to_owned(), page.path()))
        };
        let is = |site: &str, path: &str| Some((site.to_owned(), path.to_owned()));
        for (address, expected) in [
            ("https://www.github.com/", is("github.com", "")),
            (
                "https://user:pass@docs.rs/url/latest/?token=secret#frag",
                is("docs.rs", "/url/latest"),
            ),
            ("https://www.com/a", is("www.com", "/a")),
            ("http://192.168.1.5:8123/x", is("192.168.1.5:8123", "/x")),
            ("https://github.com.:443/a", is("github.com", "/a")),
            (
                "https://fr.wikipedia.org/wiki/Fran%C3%A7ais%20ancien",
                is("fr.wikipedia.org", "/wiki/Français ancien"),
            ),
            // Text that runs backwards, and bytes that are not text, stay as they were written.
            (
                "https://a.ie/%E2%80%AEfdp.exe",
                is("a.ie", "/%E2%80%AEfdp.exe"),
            ),
            ("https://a.ie/%FF", is("a.ie", "/%FF")),
        ] {
            assert_eq!(shown(address), expected, "{address}");
        }
    }

    #[test]
    fn a_site_is_named_as_people_write_it_unless_that_could_be_taken_for_another() {
        for (host, name) in [
            ("www.github.com:8443", "github.com:8443"),
            ("fáilte.ie", "fáilte.ie"),
            ("żółw.example.pl", "żółw.example.pl"),
            ("مثال.إختبار", "مثال.إختبار"),
            ("例え.テスト", "例え.テスト"),
            ("한국.com", "한국.com"),
            // All Cyrillic, one Cyrillic letter, a dotless i, a phonetic g, and two scripts in one.
            ("аррӏе.com", "xn--80ak6aa92e.com"),
            ("pаypal.com", "xn--pypal-4ve.com"),
            ("gıthub.com", "xn--gthub-n4a.com"),
            ("ɡoogle.com", "xn--oogle-qmc.com"),
            ("shop例え.com", "xn--shop-t63cv06p.com"),
        ] {
            let page = Page::parse(&format!("https://{host}/")).unwrap();
            assert!(page.site().is_ascii(), "{host}");
            assert_eq!(page.name(), name, "{host}");
        }
    }

    #[test]
    fn an_address_nobody_else_can_open_is_not_a_page() {
        for address in [
            "chrome://settings/passwords",
            "brave://newtab",
            "about:blank",
            "chrome-extension://abcdef/popup.html",
            "file:///Users/ana/report.pdf",
            "app://-/index.html",
            "blob:https://github.com/1-2-3",
            "http://localhost:3000/",
            "https://tauri.localhost/",
            "http://127.0.0.1:5733/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "not an address",
            "",
        ] {
            assert_eq!(Page::parse(address), None, "{address}");
        }
    }

    #[test]
    fn an_app_that_is_its_own_site_is_told_from_a_browser() {
        let slack = Page::parse("https://app.slack.com/client/T0/C0").unwrap();
        assert!(slack.is_app("Slack"));
        assert!(!slack.is_app("Brave Browser"));
        let brave = Page::parse("https://search.brave.com/search?q=x").unwrap();
        assert!(!brave.is_app("Brave Browser"));
    }

    #[test]
    fn only_addresses_everyone_can_reach_are_public() {
        for ip in [
            "1.1.1.1",
            "140.82.121.4",
            "2606:4700::1111",
            "64:ff9b::101:101",
        ] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.100.100.100",
            "127.0.0.1",
            "169.254.169.254",
            "172.20.0.1",
            "192.0.0.8",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2001::1",
            "2001:db8::1",
            "2002:a00:1::",
            "fc00::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        let public = |address: &str| Page::parse(address).unwrap().may_be_public();
        assert!(public("https://github.com/"));
        for address in [
            "https://wiki/",
            "https://jira.corp/",
            "https://nas.local./",
            "http://abcdefghijklmnop.onion/",
            "https://192.168.1.1/",
            "https://[fe80::1]/",
        ] {
            assert!(!public(address), "{address}");
        }
    }

    #[test]
    fn a_link_leads_to_the_copied_words() {
        let page = Page::parse("https://a.ie/p?q=1#top").unwrap();
        assert_eq!(page.link(None), "https://a.ie/p?q=1#top");
        let to = |words: &str| {
            let link = page.link(Some(words));
            link.strip_prefix("https://a.ie/p?q=1#top")
                .unwrap()
                .to_owned()
        };
        assert_eq!(to("well-known, yes"), ":~:text=well%2Dknown%2C%20yes");
        assert_eq!(
            to("One two three four five six seven\n\n  8 9 10 11 12 13 14 \n"),
            ":~:text=One%20two%20three%20four%20five%20six,9%2010%2011%2012%2013%2014"
        );
        assert_eq!(to("a cell\tanother"), ":~:text=a%20cell,another");
        assert_eq!(to("  \n"), "");
        assert_eq!(to(&"x".repeat(5_000)), "");
        let old = Page::parse("https://a.ie/#:~:text=before").unwrap();
        assert_eq!(old.link(Some("now")), "https://a.ie/#:~:text=now");
    }

    #[test]
    fn what_is_typed_after_site_means_a_site() {
        for (typed, meant) in [
            ("GitHub.com", "github.com"),
            ("https://www.github.com/a/b?c", "github.com"),
            ("github", "github"),
            (".github.com", "github.com"),
            ("münchen.de", "xn--mnchen-3ya.de"),
            ("/", ""),
        ] {
            assert_eq!(site_filter(typed), meant, "{typed}");
        }
    }
}
