//! Asks websites for their icons, on a thread of its own.
//!
//! A site is asked for `/favicon.ico`. If it has none, its front page is read for the icon it names.
//! Nobody else is asked, and nothing is said about the person or the page they were on: no cookies,
//! no referrer, no path. What comes back is not trusted. It is read up to a limit, may not lead to a
//! machine on the person's own network, and is kept only if it is a plain picture.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use reqwest::dns::{Name, Resolve, Resolving};
use reqwest::{Client, StatusCode, Url, header, redirect};
use shelf_core::Page;
use shelf_core::page::is_public_ip;
use shelf_store::{MAX_SITE_ICON_BYTES, clean_icon};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;

/// Sites asked at the same time.
const AT_ONCE: usize = 4;
/// The thread leaves when it has had nothing to do for this long.
const IDLE: Duration = Duration::from_secs(20);
/// How long one request may take, from looking the name up to the last byte.
const PATIENCE: Duration = Duration::from_secs(8);
const MAX_REDIRECTS: usize = 3;
/// How much of a front page to read. Icons are named near its start.
const MAX_FRONT_PAGE_BYTES: usize = 256 * 1024;
/// Icons to try when a front page names several.
const MAX_NAMED: usize = 2;
/// Said by every browser, and it is all that is said.
const USER_AGENT: &str = "Mozilla/5.0";

/// A site to ask for its icon.
#[derive(Debug)]
pub(crate) struct Ask {
    pub(crate) page: Page,
    /// The person has just copied something there, on this machine. Only then may the site be on a
    /// private network.
    pub(crate) was_just_there: bool,
}

/// What came of asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    /// A small WebP picture.
    Icon(Vec<u8>),
    /// The site has none that Shelf can use.
    Nothing,
    /// The site did not answer, or this machine is offline.
    Unreachable,
    /// The site is on a private network, so it was not asked.
    Private,
}

type OnAnswer = dyn Fn(String, Answer) + Send + Sync;

/// The way to ask. Starts its thread when there is something to ask, and never waits for it.
pub(crate) struct SiteIcons {
    net: Net,
    on_answer: Arc<OnAnswer>,
    thread: Option<(UnboundedSender<Ask>, JoinHandle<()>)>,
    /// Asked and not answered yet.
    asked: HashSet<String>,
    /// Found to be private. Asking again would only tell a name server about them once more.
    private: HashSet<String>,
}

impl fmt::Debug for SiteIcons {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiteIcons")
            .field("asked", &self.asked.len())
            .finish_non_exhaustive()
    }
}

impl SiteIcons {
    /// `on_answer` is called on the asking thread with the site and what came of it. Pass the answer
    /// on to [`Self::answered`].
    pub(crate) fn new(
        net: Net,
        on_answer: impl Fn(String, Answer) + Send + Sync + 'static,
    ) -> Self {
        Self {
            net,
            on_answer: Arc::new(on_answer),
            thread: None,
            asked: HashSet::new(),
            private: HashSet::new(),
        }
    }

    pub(crate) fn ask(&mut self, ask: Ask) {
        if self
            .thread
            .as_ref()
            .is_some_and(|(asks, _)| asks.is_closed())
        {
            // It had nothing to do and left.
            self.stop();
        }
        let site = ask.page.site();
        let is_known_private = !ask.was_just_there && self.private.contains(site);
        if is_known_private || !self.asked.insert(site.to_owned()) {
            return;
        }
        if let Some((asks, _)) = &self.thread {
            // Should it leave this very moment, the next ask starts afresh.
            drop(asks.send(ask));
            return;
        }
        let (asks, waiting) = mpsc::unbounded_channel();
        drop(asks.send(ask));
        match start(self.net.clone(), waiting, Arc::clone(&self.on_answer)) {
            Ok(thread) => self.thread = Some((asks, thread)),
            Err(err) => eprintln!("shelf-desktop: could not start asking for icons ({err})"),
        }
    }

    pub(crate) fn answered(&mut self, site: &str, answer: &Answer) {
        self.asked.remove(site);
        if *answer == Answer::Private {
            self.private.insert(site.to_owned());
        }
    }

    /// Drops whatever is being asked, so it can be asked again. Takes no longer than looking at one
    /// picture.
    pub(crate) fn stop(&mut self) {
        self.asked.clear();
        if let Some((asks, thread)) = self.thread.take() {
            drop(asks);
            drop(thread.join());
        }
    }
}

impl Drop for SiteIcons {
    fn drop(&mut self) {
        self.stop();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(spawn): SiteIcons owns this thread and joins it once its sender is dropped"
)]
fn start(
    net: Net,
    mut asks: UnboundedReceiver<Ask>,
    on_answer: Arc<OnAnswer>,
) -> io::Result<JoinHandle<()>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("shelf-site-icons".into())
        .spawn(move || {
            runtime.block_on(serve(&net, &mut asks, &on_answer));
            // A name server that does not answer must not keep anyone waiting.
            runtime.shutdown_background();
        })
}

async fn serve(net: &Net, asks: &mut UnboundedReceiver<Ask>, on_answer: &Arc<OnAnswer>) {
    let Some(client) = net.client(Reach::Public) else {
        return;
    };
    // Newest first: it is the one being looked at.
    let mut waiting: Vec<Ask> = Vec::new();
    let mut running = JoinSet::new();
    loop {
        tokio::select! {
            ask = asks.recv() => match ask {
                Some(ask) => waiting.push(ask),
                None => return,
            },
            Some(_) = running.join_next() => {}
            () = tokio::time::sleep(IDLE), if running.is_empty() && waiting.is_empty() => {
                asks.close();
            }
        }
        while running.len() < AT_ONCE
            && let Some(ask) = waiting.pop()
        {
            let (net, client, on_answer) = (net.clone(), client.clone(), Arc::clone(on_answer));
            running.spawn(async move {
                let answer = net.find_icon(&client, &ask).await;
                on_answer(ask.page.site().to_owned(), answer);
            });
        }
    }
}

/// How names are looked up and which machines may be reached. Tests put their own server here.
#[derive(Clone)]
pub(crate) struct Net {
    pub(crate) lookup: Lookup,
    pub(crate) place: fn(IpAddr) -> Place,
    /// Trusted instead of what the system trusts.
    pub(crate) authority: Option<reqwest::Certificate>,
    pub(crate) patience: Duration,
}

#[derive(Clone)]
pub(crate) enum Lookup {
    System,
    #[cfg(test)]
    Fixed(FixedNames),
}

#[cfg(test)]
type FixedNames = Arc<dyn Fn(&str) -> Option<SocketAddr> + Send + Sync>;

/// Who can reach an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Everyone,
    /// Whoever is on the same network.
    Private,
    /// Only this machine.
    Here,
}

fn place(ip: IpAddr) -> Place {
    if is_public_ip(ip) {
        Place::Everyone
    } else if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        Place::Here
    } else {
        Place::Private
    }
}

impl Net {
    pub(crate) const fn real() -> Self {
        Self {
            lookup: Lookup::System,
            place,
            authority: None,
            patience: PATIENCE,
        }
    }
}

/// Why there was no answer.
enum Trouble {
    Private,
    Unreachable,
}

impl From<reqwest::Error> for Trouble {
    fn from(err: reqwest::Error) -> Self {
        let mut cause: Option<&(dyn Error + 'static)> = Some(&err);
        while let Some(err) = cause {
            if err.is::<IsPrivate>() {
                return Self::Private;
            }
            cause = err.source();
        }
        Self::Unreachable
    }
}

impl Net {
    async fn find_icon(&self, client: &Client, ask: &Ask) -> Answer {
        let Some(front) = ask.page.front().and_then(|front| Url::parse(&front).ok()) else {
            return Answer::Nothing;
        };
        let mut found = if ask.page.may_be_public() {
            look(client, &front).await
        } else {
            Err(Trouble::Private)
        };
        if matches!(found, Err(Trouble::Private))
            && ask.was_just_there
            && let Some(host) = front.host_str()
            && let Some(client) = self.client(Reach::Only(host.to_owned()))
        {
            found = look(&client, &front).await;
        }
        match found {
            Ok(Some(icon)) => Answer::Icon(icon),
            Ok(None) => Answer::Nothing,
            Err(Trouble::Unreachable) => Answer::Unreachable,
            Err(Trouble::Private) => Answer::Private,
        }
    }

    fn client(&self, reach: Reach) -> Option<Client> {
        let names = Names {
            net: self.clone(),
            reach: reach.clone(),
        };
        let place = self.place;
        let redirects = redirect::Policy::custom(move |attempt| {
            let next = attempt.url();
            let is_fine = match (&reach, next.host()) {
                (Reach::Only(host), Some(_)) => next.host_str() == Some(host),
                (Reach::Public, Some(url::Host::Ipv4(ip))) => place(ip.into()) == Place::Everyone,
                (Reach::Public, Some(url::Host::Ipv6(ip))) => place(ip.into()) == Place::Everyone,
                (Reach::Public, Some(url::Host::Domain(_))) => true,
                (_, None) => false,
            };
            let is_fine = is_fine && next.scheme() == "https";
            if is_fine && attempt.previous().len() <= MAX_REDIRECTS {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });
        let mut client = Client::builder()
            .https_only(true)
            .redirect(redirects)
            .referer(false)
            .no_proxy()
            .user_agent(USER_AGENT)
            .timeout(self.patience)
            .pool_max_idle_per_host(1)
            .dns_resolver(Arc::new(names));
        if let Some(authority) = &self.authority {
            client = client.tls_certs_only([authority.clone()]);
        }
        client.build().ok()
    }
}

/// Which machines a request may end up at.
#[derive(Debug, Clone)]
enum Reach {
    Public,
    /// The one host the person was just at, wherever it is, and nowhere it sends us.
    Only(String),
}

/// A name that leads to a machine on a private network.
#[derive(Debug)]
struct IsPrivate;

impl fmt::Display for IsPrivate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the site is on a private network")
    }
}

impl Error for IsPrivate {}

/// Looks names up and leaves out the addresses that may not be reached. The connection goes to one of
/// these addresses and no other, so a name cannot change its mind in between.
struct Names {
    net: Net,
    reach: Reach,
}

impl Resolve for Names {
    fn resolve(&self, name: Name) -> Resolving {
        let (lookup, place) = (self.net.lookup.clone(), self.net.place);
        let anywhere = matches!(&self.reach, Reach::Only(host) if host == name.as_str());
        Box::pin(async move {
            let found: Vec<SocketAddr> = match lookup {
                Lookup::System => tokio::net::lookup_host((name.as_str(), 0)).await?.collect(),
                #[cfg(test)]
                Lookup::Fixed(find) => find(name.as_str()).into_iter().collect(),
            };
            let is_fine = |at: &SocketAddr| match place(at.ip().to_canonical()) {
                Place::Everyone => true,
                Place::Private => anywhere,
                Place::Here => false,
            };
            let is_known = !found.is_empty();
            let fine: Vec<SocketAddr> = found.into_iter().filter(is_fine).collect();
            if is_known && fine.is_empty() {
                return Err(IsPrivate.into());
            }
            Ok(Box::new(fine.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The icon of the site whose front page is at `front`, over https.
async fn look(client: &Client, front: &Url) -> Result<Option<Vec<u8>>, Trouble> {
    let Ok(usual) = front.join("favicon.ico") else {
        return Ok(None);
    };
    let (_, sent) = get(client, usual, MAX_SITE_ICON_BYTES).await?;
    if let Some(icon) = clean_icon(&sent) {
        return Ok(Some(icon));
    }
    let (at, page) = get(client, front.clone(), MAX_FRONT_PAGE_BYTES).await?;
    for icon in icons_named(&String::from_utf8_lossy(&page), &at) {
        // One that cannot be had is no reason to give up on the next.
        if let Ok((_, sent)) = get(client, icon, MAX_SITE_ICON_BYTES).await
            && let Some(icon) = clean_icon(&sent)
        {
            return Ok(Some(icon));
        }
    }
    Ok(None)
}

/// Up to `limit` bytes from `url`, and where they came from in the end. Nothing when the site says
/// there is nothing.
async fn get(client: &Client, url: Url, limit: usize) -> Result<(Url, Vec<u8>), Trouble> {
    let request = client.get(url).header(header::ACCEPT, "*/*");
    let mut response = request.send().await?;
    let status = response.status();
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Trouble::Unreachable);
    }
    let mut body = Vec::new();
    if status.is_success() {
        while body.len() < limit
            && let Some(chunk) = response.chunk().await?
        {
            body.extend_from_slice(&chunk[..chunk.len().min(limit - body.len())]);
        }
    }
    Ok((response.url().clone(), body))
}

/// The icons an HTML page names, the most fitting size first.
fn icons_named(html: &str, at: &Url) -> Vec<Url> {
    /// Sharp at any scale a card is drawn at, and still small to fetch.
    const WANTED_PX: u32 = 48;
    let mut found: Vec<(u32, Url)> = Vec::new();
    // Lowercasing ASCII only keeps every byte offset, so one position indexes both.
    let lower = html.to_ascii_lowercase();
    for (start, _) in lower.match_indices("<link") {
        let tag = &html[start + "<link".len()..];
        let attributes = attributes(&tag[..end_of_tag(tag)]);
        let value = |name: &str| {
            let mut all = attributes.iter();
            all.find(|(key, _)| key == name).map(|(_, value)| &**value)
        };
        let rel = value("rel").unwrap_or_default().to_ascii_lowercase();
        let is_for_phones = rel.starts_with("apple-touch-icon");
        let href = value("href").unwrap_or_default().replace("&amp;", "&");
        let is_vector = value("type").is_some_and(|kind| kind.contains("svg"))
            || href
                .split(['?', '#'])
                .next()
                .is_some_and(|path| path.ends_with(".svg"));
        if !(is_for_phones || rel.split_whitespace().any(|word| word == "icon"))
            || is_vector
            || href.is_empty()
        {
            continue;
        }
        let edge = value("sizes")
            .and_then(|sizes| sizes.split(['x', 'X']).next()?.trim().parse().ok())
            .unwrap_or(if is_for_phones { 180 } else { 32 });
        if let Ok(url) = at.join(&href)
            && url.scheme() == "https"
        {
            found.push((edge, url));
        }
    }
    // Too small is worse than too large.
    found.sort_by_key(|(edge, _)| (*edge < WANTED_PX, edge.abs_diff(WANTED_PX)));
    found
        .into_iter()
        .map(|(_, url)| url)
        .take(MAX_NAMED)
        .collect()
}

/// Where the tag that `rest` begins inside ends. A `>` in quotes does not end it.
fn end_of_tag(rest: &str) -> usize {
    let mut quote = None;
    rest.bytes()
        .position(|byte| {
            match (quote, byte) {
                (None, b'>') => return true,
                (None, b'"' | b'\'') => quote = Some(byte),
                (Some(open), _) if open == byte => quote = None,
                _ => {}
            }
            false
        })
        .unwrap_or(rest.len())
}

fn attributes(tag: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = tag;
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq].trim_end();
        let name = name.rsplit([' ', '\t', '\r', '\n', '/', '"', '\'']).next();
        let value = rest[eq + 1..].trim_start();
        let (value, after) = match value.as_bytes().first() {
            Some(quote @ (b'"' | b'\'')) => {
                let quote = char::from(*quote);
                value[1..]
                    .split_once(quote)
                    .unwrap_or_else(|| (&value[1..], ""))
            }
            _ => value.split_at(value.find(char::is_whitespace).unwrap_or(value.len())),
        };
        out.push((
            name.unwrap_or_default().to_ascii_lowercase(),
            value.trim().to_owned(),
        ));
        rest = after;
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Mutex, PoisonError};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    use super::*;

    /// How a pretend site answers `GET path`: a status, further headers and a body.
    type Reply = (u16, &'static str, Vec<u8>);

    /// Real servers on this machine that speak TLS, under made-up names. `*.private.example` is on
    /// a private network as far as [`Net`] can tell, and every other name is public.
    pub(crate) struct Sites {
        pub(crate) net: Net,
        heard: Arc<Mutex<Vec<String>>>,
        _runtime: tokio::runtime::Runtime,
    }

    impl Sites {
        pub(crate) fn open() -> Self {
            let public = [
                "good", "www.good", "moved", "files", "named", "none", "vector", "plain", "round",
                "sly", "busy", "silent", "endless",
            ];
            let mut names = public.map(|name| format!("{name}.example")).to_vec();
            names.push("*.private.example".to_owned());
            let mut authority = rcgen::CertificateParams::new([]).unwrap();
            authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let authority_key = rcgen::KeyPair::generate().unwrap();
            let trusted = authority.self_signed(&authority_key).unwrap();
            let authority = rcgen::Issuer::new(authority, authority_key);
            let key = rcgen::KeyPair::generate().unwrap();
            let certificate = rcgen::CertificateParams::new(names).unwrap();
            let certificate = certificate.signed_by(&key, &authority).unwrap();
            let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
            let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
            let tls = ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certificate.der().clone()], key)
                .unwrap();
            let tls = TlsAcceptor::from(Arc::new(tls));

            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let heard: Arc<Mutex<Vec<String>>> = Arc::default();
            let listen = |at: &str| {
                let listener = runtime.block_on(TcpListener::bind(at)).unwrap();
                let address = listener.local_addr().unwrap();
                let (tls, heard) = (tls.clone(), Arc::clone(&heard));
                runtime.spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        tokio::spawn(answer(tls.clone(), stream, Arc::clone(&heard)));
                    }
                });
                address
            };
            let (public, private) = (listen("127.0.0.1:0"), listen("[::1]:0"));
            Self {
                net: Net {
                    lookup: Lookup::Fixed(Arc::new(move |name| match name {
                        "nowhere.example" => None,
                        _ if name.ends_with(".private.example") => Some(private),
                        _ => Some(public),
                    })),
                    place: |ip| match ip {
                        IpAddr::V4(_) => Place::Everyone,
                        IpAddr::V6(_) => Place::Private,
                    },
                    authority: Some(reqwest::Certificate::from_der(trusted.der()).unwrap()),
                    patience: Duration::from_millis(1_500),
                },
                heard,
                _runtime: runtime,
            }
        }

        /// Every request since the last call: the host and path, once per request.
        pub(crate) fn heard(&self) -> Vec<String> {
            let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
            heard.drain(..).collect()
        }

        fn ask(&self, address: &str, was_just_there: bool) -> Answer {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let page = Page::parse(address).unwrap();
            let ask = Ask {
                page,
                was_just_there,
            };
            let client = self.net.client(Reach::Public).unwrap();
            runtime.block_on(self.net.find_icon(&client, &ask))
        }
    }

    async fn answer(tls: TlsAcceptor, stream: TcpStream, heard: Arc<Mutex<Vec<String>>>) {
        let Ok(mut stream) = tls.accept(stream).await else {
            return;
        };
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            if stream.read_exact(&mut byte).await.is_err() {
                return;
            }
            request.push(byte[0]);
        }
        let request = String::from_utf8(request).unwrap().to_lowercase();
        // Nothing about the person or their page, whatever this site or the one before it said.
        for told in ["cookie", "referer", "secret", "user:pass"] {
            assert!(!request.contains(told), "{request}");
        }
        let path = request.split(' ').nth(1).unwrap().to_owned();
        let host = request.lines().find_map(|line| line.strip_prefix("host: "));
        let host = host.unwrap().split(':').next().unwrap().to_owned();
        heard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{host}{path}"));
        let Some((status, headers, body)) = reply(&host, &path) else {
            // Says nothing, and stays on the line.
            tokio::time::sleep(Duration::from_secs(60)).await;
            return;
        };
        let head = format!(
            "HTTP/1.1 {status} x\r\nset-cookie: who=you\r\nconnection: close\r\n{headers}\r\n"
        );
        drop(stream.write_all(head.as_bytes()).await);
        drop(stream.write_all(&body).await);
        if host == "endless.example" {
            while stream.write_all(&[7; 8 * 1024]).await.is_ok() {}
        }
        drop(stream.shutdown().await);
    }

    pub(crate) fn red_square() -> Vec<u8> {
        let mut out = io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(32, 32, image::Rgba([210, 40, 40, 255]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn reply(host: &str, path: &str) -> Option<Reply> {
        const SVG: &[u8] = b"<svg xmlns='http://www.w3.org/2000/svg'><script>1</script></svg>";
        let picture = || (200, "content-type: text/plain\r\n", red_square());
        let page = |html: &str| (200, "", html.as_bytes().to_vec());
        let to = |headers| (302, headers, Vec::new());
        Some(match (host, path) {
            ("moved.example", "/favicon.ico") => to("location: https://files.example/i.png\r\n"),
            ("files.example", "/i.png") => picture(),
            ("plain.example", "/favicon.ico") => to("location: http://files.example/i.png\r\n"),
            ("round.example", "/favicon.ico") => to("location: /favicon.ico\r\n"),
            ("sly.example", "/favicon.ico") => {
                to("location: https://router.private.example/reboot\r\n")
            }
            ("sly.example", "/") => page(
                "<link rel=icon href=//router.private.example/a.png>\
                 <link rel=icon href=https://127.0.0.1/b.png>",
            ),
            ("wiki.private.example", "/favicon.ico") => picture(),
            ("other.private.example", "/favicon.ico") => {
                to("location: https://router.private.example/reboot\r\n")
            }
            ("named.example", "/") => page(
                "<title>a > b</title><link rel='mask-icon' href='/mask.png'>\
                 <LINK REL=\"icon\" type=\"image/svg+xml\" href=\"/logo.svg\">\
                 <link data-x='>' rel=icon sizes=16x16 href=/small.png>\
                 <link rel=\"apple-touch-icon\" href=\"touch.png?v=1&amp;w=2\" />",
            ),
            ("named.example", "/touch.png?v=1&w=2") => picture(),
            ("vector.example", _) => (200, "content-type: image/png\r\n", SVG.to_vec()),
            ("busy.example", _) => (503, "", Vec::new()),
            ("silent.example", _) => return None,
            ("endless.example", _) => (200, "", red_square()),
            ("good.example" | "www.good.example", "/favicon.ico") => picture(),
            _ => (404, "", Vec::new()),
        })
    }

    #[test]
    fn a_site_is_asked_for_its_icon_and_told_nothing() {
        let sites = Sites::open();
        let icon = Answer::Icon(clean_icon(&red_square()).unwrap());
        let page = "https://user:pass@www.good.example/secret?secret#secret";
        assert_eq!(sites.ask(page, false), icon);
        assert_eq!(sites.heard(), ["www.good.example/favicon.ico"]);

        assert_eq!(sites.ask("https://moved.example/", false), icon);
        assert_eq!(sites.ask("https://named.example/secret", false), icon);
        assert_eq!(
            sites.heard(),
            [
                "moved.example/favicon.ico",
                "files.example/i.png",
                "named.example/favicon.ico",
                "named.example/",
                "named.example/touch.png?v=1&w=2",
            ]
        );
    }

    #[test]
    fn whatever_else_comes_back_is_no_icon_and_does_no_harm() {
        let sites = Sites::open();
        for (site, expected) in [
            ("none.example", Answer::Nothing),
            ("vector.example", Answer::Nothing),
            ("plain.example", Answer::Nothing),
            ("round.example", Answer::Nothing),
            ("busy.example", Answer::Unreachable),
            ("silent.example", Answer::Unreachable),
            ("nowhere.example", Answer::Unreachable),
        ] {
            let answer = sites.ask(&format!("https://{site}/"), true);
            assert_eq!(answer, expected, "{site}");
        }
        let heard = sites.heard();
        let round = heard.iter().filter(|h| *h == "round.example/favicon.ico");
        assert_eq!(round.count(), 1 + MAX_REDIRECTS);
        assert!(!heard.iter().any(|h| h.starts_with("files.example")));
        // The picture is whole, and what follows it without end is not waited for.
        let endless = sites.ask("https://endless.example/", false);
        assert!(matches!(endless, Answer::Icon(_)), "{endless:?}");
    }

    #[test]
    fn a_private_network_is_reached_only_from_the_page_the_person_was_just_on() {
        let sites = Sites::open();
        let icon = Answer::Icon(clean_icon(&red_square()).unwrap());
        let wiki = "https://wiki.private.example/secret";
        assert_eq!(sites.ask(wiki, false), Answer::Private);
        assert_eq!(sites.heard(), [""; 0]);
        assert_eq!(sites.ask(wiki, true), icon);
        assert_eq!(sites.heard(), ["wiki.private.example/favicon.ico"]);

        // A page elsewhere, or another machine there, cannot send Shelf to one.
        for start in ["sly.example", "other.private.example"] {
            let answer = sites.ask(&format!("https://{start}/"), true);
            assert!(!matches!(answer, Answer::Icon(_)), "{start}");
            let heard = sites.heard();
            assert!(heard.iter().all(|h| h.starts_with(start)), "{heard:?}");
        }
    }

    #[test]
    fn a_site_is_asked_once_and_the_thread_leaves_when_told() {
        let sites = Sites::open();
        let (tx, answers) = std::sync::mpsc::channel();
        let mut icons = SiteIcons::new(sites.net.clone(), move |site, answer| {
            drop(tx.send((site, answer)));
        });
        let ask = |address: &str| Ask {
            page: Page::parse(address).unwrap(),
            was_just_there: false,
        };
        let wait = Duration::from_secs(10);
        for path in ["a", "b", "c"] {
            icons.ask(ask(&format!("https://good.example/{path}")));
            icons.ask(ask(&format!("https://wiki.private.example/{path}")));
        }
        for _ in 0..2 {
            let (site, answer) = answers.recv_timeout(wait).unwrap();
            icons.answered(&site, &answer);
        }
        // Known to be private, so not even looked up again.
        icons.ask(ask("https://wiki.private.example/d"));
        icons.ask(ask("https://silent.example/"));
        icons.stop();
        assert!(answers.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(
            sites
                .heard()
                .iter()
                .filter(|h| h.starts_with("good"))
                .count(),
            1
        );
    }
}
