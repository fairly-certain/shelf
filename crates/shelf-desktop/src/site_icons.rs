//! Asks websites for their icons, on a thread of its own.
//!
//! A site is asked for `/favicon.ico`. If it has none, its front page is read for the icon it names.
//! Nobody else is asked, and nothing is said about the person or the page they were on: no cookies,
//! no referrer, no path. What comes back is not trusted. It is read up to a limit, may not lead to a
//! machine on the person's own network, and is kept only if it is a plain picture.
//!
//! Finding out whether a name is private takes looking it up, so a name server hears of each site
//! once. Where a proxy is set up nobody is asked: whoever runs it chose what may go around it.
//! Browsers with a proxy or a VPN of their own, and proxies set by a script, cannot be seen from here.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use hyper_util::client::proxy::matcher::Matcher;
use reqwest::dns::{Name, Resolve, Resolving};
use reqwest::{Client, StatusCode, Url, header, redirect};
use shelf_core::Page;
use shelf_core::page::is_public_ip;
use shelf_store::{MAX_SITE_ICON_BYTES, clean_icon};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender, error::SendError};
use tokio::task::JoinSet;

/// Sites asked at the same time.
const AT_ONCE: usize = 4;
/// The thread leaves when it has had nothing to do for this long.
const IDLE: Duration = Duration::from_secs(20);
/// How long one site may take over everything, from looking its name up to the last byte.
const PATIENCE: Duration = Duration::from_secs(8);
const MAX_REDIRECTS: usize = 3;
/// How much of a front page to read. Icons are named near its start.
const MAX_FRONT_PAGE_BYTES: usize = 256 * 1024;
/// The most that is read of one tag, and of tags that name an icon.
const MAX_TAG_BYTES: usize = 2 * 1024;
const MAX_ICON_TAGS: usize = 100;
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
    /// No name everyone can reach leads there, so it was not asked.
    Private,
}

type OnAnswer = dyn Fn(String, Answer) + Send + Sync;

/// The way to ask. Starts its thread when there is something to ask, and never waits for it.
pub(crate) struct SiteIcons {
    net: Net,
    on_answer: Arc<OnAnswer>,
    /// The thread's inbox. It leaves once this is dropped.
    asks: Option<UnboundedSender<Ask>>,
    /// Asked and not answered yet.
    asked: HashSet<String>,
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
            asks: None,
            asked: HashSet::new(),
        }
    }

    pub(crate) fn ask(&mut self, mut ask: Ask) {
        let site = ask.page.site().to_owned();
        if !self.asked.insert(site.clone()) {
            return;
        }
        if let Some(asks) = &self.asks {
            match asks.send(ask) {
                Ok(()) => return,
                // It had nothing to do and left.
                Err(SendError(unheard)) => ask = unheard,
            }
        }
        let (asks, waiting) = mpsc::unbounded_channel();
        drop(asks.send(ask));
        match start(self.net.clone(), waiting, Arc::clone(&self.on_answer)) {
            Ok(()) => self.asks = Some(asks),
            Err(err) => {
                self.asked.remove(&site);
                eprintln!("shelf-desktop: could not start asking for icons ({err})");
            }
        }
    }

    /// Whether anyone still wants what came of asking `site`.
    pub(crate) fn answered(&mut self, site: &str) -> bool {
        self.asked.remove(site)
    }

    /// Drops whatever is being asked, so it can be asked again. Never waits: an answer already on
    /// its way finds that nobody wants it.
    pub(crate) fn stop(&mut self) {
        self.asked.clear();
        self.asks = None;
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(spawn): SiteIcons ends this thread by dropping its sender, and waits for nothing"
)]
fn start(net: Net, mut asks: UnboundedReceiver<Ask>, on_answer: Arc<OnAnswer>) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("shelf-site-icons".into())
        .spawn(move || {
            runtime.block_on(serve(&net, &mut asks, &on_answer));
            // A name server that does not answer must not keep the thread here.
            runtime.shutdown_background();
        })
        .map(drop)
}

async fn serve(net: &Net, asks: &mut UnboundedReceiver<Ask>, on_answer: &Arc<OnAnswer>) {
    let Some(public) = net.asker(Reach::Public) else {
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
            let (net, public, on_answer) = (net.clone(), public.clone(), Arc::clone(on_answer));
            running.spawn(async move {
                let answer = net.find_icon(&public, &ask).await;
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
    pub(crate) proxies: fn() -> Matcher,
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
        // At home every machine may have a public address, with a wall around them all.
        if own_address(ip).is_some_and(|own| is_same_network(own, ip)) {
            Place::Private
        } else {
            Place::Everyone
        }
    } else if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        Place::Here
    } else {
        Place::Private
    }
}

/// The address this machine would reach `ip` from, or `None` when there is no way there. Sends
/// nothing.
fn own_address(ip: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect((ip, 443)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Whether both are in the block of addresses that one home or office is given.
fn is_same_network(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V6(a), IpAddr::V6(b)) => a.segments()[..3] == b.segments()[..3],
        _ => false,
    }
}

/// Whether there is no way out of this network, by looking for one to addresses nobody has.
fn is_offline() -> bool {
    let nobody: [IpAddr; 2] = [
        Ipv4Addr::new(192, 0, 2, 1).into(),
        Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
    ];
    nobody.into_iter().all(|ip| own_address(ip).is_none())
}

impl Net {
    pub(crate) fn real() -> Self {
        Self {
            lookup: Lookup::System,
            place,
            proxies: Matcher::from_system,
            authority: None,
            patience: PATIENCE,
        }
    }
}

/// Why there was no answer.
enum Trouble {
    /// It may not be asked.
    Private,
    Unreachable,
}

impl From<reqwest::Error> for Trouble {
    fn from(err: reqwest::Error) -> Self {
        let mut cause: Option<&(dyn Error + 'static)> = Some(&err);
        while let Some(err) = cause {
            if err.is::<NotPublic>() {
                return Self::Private;
            }
            cause = err.source();
        }
        Self::Unreachable
    }
}

impl Net {
    async fn find_icon(&self, public: &Asker, ask: &Ask) -> Answer {
        let Some(front) = ask.page.front().and_then(|front| Url::parse(&front).ok()) else {
            return Answer::Nothing;
        };
        let found = tokio::time::timeout(self.patience, async {
            let found = public.look(&front).await;
            if ask.was_just_there
                && matches!(found, Err(Trouble::Private))
                && let Some(host) = front.host_str()
                && let Some(only) = self.asker(Reach::Only(host.to_owned()))
            {
                return only.look(&front).await;
            }
            found
        });
        match found.await.unwrap_or(Err(Trouble::Unreachable)) {
            Ok(Some(icon)) => Answer::Icon(icon),
            Ok(None) => Answer::Nothing,
            // Someone was there a moment ago, so it is somewhere.
            Err(Trouble::Private) if !ask.was_just_there => Answer::Private,
            Err(_) => Answer::Unreachable,
        }
    }

    fn asker(&self, reach: Reach) -> Option<Asker> {
        let rule = Rule {
            reach,
            place: self.place,
            proxies: Arc::new((self.proxies)()),
        };
        let on_the_way = rule.clone();
        let redirects = redirect::Policy::custom(move |attempt| {
            let is_fine = on_the_way.check(attempt.url()).is_ok();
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
            .pool_max_idle_per_host(1)
            .dns_resolver(Arc::new(Names {
                lookup: self.lookup.clone(),
                rule: rule.clone(),
            }));
        if let Some(authority) = &self.authority {
            client = client.tls_certs_only([authority.clone()]);
        }
        Some(Asker {
            client: client.build().ok()?,
            rule,
        })
    }
}

/// Which machines a request may end up at.
#[derive(Debug, Clone)]
enum Reach {
    Public,
    /// The one host the person was just at, wherever it is, and nowhere it sends us.
    Only(String),
}

/// What may be asked. Every request goes by it: the first, those a site redirects to, and those for
/// icons a page names.
#[derive(Clone)]
struct Rule {
    reach: Reach,
    place: fn(IpAddr) -> Place,
    proxies: Arc<Matcher>,
}

impl Rule {
    /// By the address alone. Where a name leads is checked by [`Names`] once it is known.
    fn check(&self, url: &Url) -> Result<(), Trouble> {
        let is_fine = match (url.host(), &self.reach) {
            (Some(_), Reach::Only(host)) if url.host_str() != Some(host) => false,
            (Some(url::Host::Ipv4(ip)), _) => self.allows(ip.into()),
            (Some(url::Host::Ipv6(ip)), _) => self.allows(ip.into()),
            (Some(url::Host::Domain(_)), Reach::Only(_)) => true,
            (Some(url::Host::Domain(_)), Reach::Public) => {
                Page::parse(url.as_str()).is_some_and(|page| page.may_be_public())
            }
            (None, _) => false,
        };
        if !is_fine || url.scheme() != "https" {
            return Err(Trouble::Private);
        }
        let through = url.as_str().parse().ok();
        match through.and_then(|url| self.proxies.intercept(&url)) {
            Some(_) => Err(Trouble::Unreachable),
            None => Ok(()),
        }
    }

    fn allows(&self, ip: IpAddr) -> bool {
        match (self.place)(ip.to_canonical()) {
            Place::Everyone => true,
            Place::Private => matches!(self.reach, Reach::Only(_)),
            Place::Here => false,
        }
    }
}

/// A name that does not lead to a machine everyone can reach.
#[derive(Debug)]
struct NotPublic;

impl fmt::Display for NotPublic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the site is not public")
    }
}

impl Error for NotPublic {}

/// Looks names up and leaves out the addresses that may not be reached. The connection goes to one of
/// these addresses and no other, so a name cannot change its mind in between.
struct Names {
    lookup: Lookup,
    rule: Rule,
}

impl Resolve for Names {
    fn resolve(&self, name: Name) -> Resolving {
        let (lookup, rule) = (self.lookup.clone(), self.rule.clone());
        Box::pin(async move {
            let mut found: Vec<SocketAddr> = match lookup {
                Lookup::System => match tokio::net::lookup_host((name.as_str(), 0)).await {
                    Ok(found) => found.collect(),
                    Err(err) if is_offline() => return Err(err.into()),
                    // A work name is known only at work, and a site that closed is known nowhere.
                    Err(_) => Vec::new(),
                },
                #[cfg(test)]
                Lookup::Fixed(find) => find(name.as_str()).into_iter().collect(),
            };
            found.retain(|at| rule.allows(at.ip()));
            if found.is_empty() {
                return Err(NotPublic.into());
            }
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A client and the rule it goes by.
#[derive(Clone)]
struct Asker {
    client: Client,
    rule: Rule,
}

impl Asker {
    /// The icon of the site whose front page is at `front`, over https.
    async fn look(&self, front: &Url) -> Result<Option<Vec<u8>>, Trouble> {
        let Ok(usual) = front.join("favicon.ico") else {
            return Ok(None);
        };
        let (_, sent) = self.get(usual, MAX_SITE_ICON_BYTES).await?;
        if let Some(icon) = clean_icon(&sent) {
            return Ok(Some(icon));
        }
        let (at, page) = self.get(front.clone(), MAX_FRONT_PAGE_BYTES).await?;
        for icon in icons_named(&String::from_utf8_lossy(&page), &at) {
            // One that cannot be had is no reason to give up on the next.
            if let Ok((_, sent)) = self.get(icon, MAX_SITE_ICON_BYTES).await
                && let Some(icon) = clean_icon(&sent)
            {
                return Ok(Some(icon));
            }
        }
        Ok(None)
    }

    /// Up to `limit` bytes from `url`, and where they came from in the end. Nothing when the site says
    /// there is nothing.
    async fn get(&self, url: Url, limit: usize) -> Result<(Url, Vec<u8>), Trouble> {
        self.rule.check(&url)?;
        let request = self.client.get(url).header(header::ACCEPT, "*/*");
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
}

/// The icons an HTML page names, the most fitting size first.
fn icons_named(html: &str, at: &Url) -> Vec<Url> {
    /// Sharp at any scale a card is drawn at, and still small to fetch.
    const WANTED_PX: u32 = 48;
    let mut found: Vec<(u32, Url)> = Vec::new();
    // Lowercasing ASCII only keeps every byte offset, so one position indexes both.
    let lower = html.to_ascii_lowercase();
    let mut at_byte = 0;
    while found.len() < MAX_ICON_TAGS
        && let Some(start) = lower[at_byte..].find("<link")
    {
        at_byte += start + "<link".len();
        let tag = &html[at_byte..html.floor_char_boundary(at_byte + MAX_TAG_BYTES)];
        // No byte is read twice, whatever the page is made of. A tag without an end names nothing.
        let end = end_of_tag(tag);
        at_byte += end.unwrap_or(tag.len());
        let Some(end) = end else { continue };
        let attributes = attributes(&tag[..end]);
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
fn end_of_tag(rest: &str) -> Option<usize> {
    let mut quote = None;
    rest.bytes().position(|byte| {
        match (quote, byte) {
            (None, b'>') => return true,
            (None, b'"' | b'\'') => quote = Some(byte),
            (Some(open), _) if open == byte => quote = None,
            _ => {}
        }
        false
    })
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    use super::*;

    const PATIENCE_HERE: Duration = Duration::from_millis(300);

    /// How a pretend site answers `GET path`: a status, further headers and a body.
    type Reply = (u16, &'static str, Vec<u8>);

    /// Real servers on this machine that speak TLS, under made-up names. `*.private.example` is on
    /// a private network as far as [`Net`] can tell, and every other name is public.
    pub(crate) struct Sites {
        pub(crate) net: Net,
        heard: Arc<Mutex<Vec<String>>>,
        looked_up: Arc<Mutex<Vec<String>>>,
        /// Connections made to the private network, whatever came of them.
        reached: Arc<AtomicUsize>,
        _runtime: tokio::runtime::Runtime,
    }

    impl Sites {
        pub(crate) fn open() -> Self {
            let public = [
                "good", "www.good", "moved", "files", "named", "none", "vector", "plain", "round",
                "sly", "busy", "silent", "endless", "slow",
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
            let reached: Arc<AtomicUsize> = Arc::default();
            let open = |at: &str| runtime.block_on(TcpListener::bind(at)).unwrap();
            let listeners = [open("127.0.0.1:0"), open("[::1]:0")];
            let [public, private] = [0, 1].map(|i: usize| listeners[i].local_addr().unwrap());
            for (listener, counts) in listeners.into_iter().zip([false, true]) {
                let (tls, heard, reached) = (tls.clone(), Arc::clone(&heard), Arc::clone(&reached));
                runtime.spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        reached.fetch_add(usize::from(counts), Ordering::SeqCst);
                        let heard = Arc::clone(&heard);
                        tokio::spawn(answer(tls.clone(), stream, heard, private.port()));
                    }
                });
            }
            let looked_up: Arc<Mutex<Vec<String>>> = Arc::default();
            let asked_for = Arc::clone(&looked_up);
            Self {
                looked_up,
                net: Net {
                    lookup: Lookup::Fixed(Arc::new(move |name| {
                        asked_for.lock().unwrap().push(name.to_owned());
                        match name {
                            "nowhere.example" => None,
                            _ if name.ends_with(".private.example") => Some(private),
                            _ => Some(public),
                        }
                    })),
                    place: |ip| match ip {
                        IpAddr::V4(_) => Place::Everyone,
                        IpAddr::V6(_) => Place::Private,
                    },
                    proxies: || Matcher::builder().build(),
                    authority: Some(reqwest::Certificate::from_der(trusted.der()).unwrap()),
                    patience: PATIENCE_HERE,
                },
                heard,
                reached,
                _runtime: runtime,
            }
        }

        /// Every request since the last call: the host and path, once per request.
        pub(crate) fn heard(&self) -> Vec<String> {
            let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
            heard.drain(..).collect()
        }

        /// Every name looked up since the last call.
        pub(crate) fn looked_up(&self) -> Vec<String> {
            std::mem::take(&mut self.looked_up.lock().unwrap())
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
            let public = self.net.asker(Reach::Public).unwrap();
            runtime.block_on(self.net.find_icon(&public, &ask))
        }
    }

    async fn answer(
        tls: TlsAcceptor,
        stream: TcpStream,
        heard: Arc<Mutex<Vec<String>>>,
        private_port: u16,
    ) {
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
        if host == "slow.example" {
            tokio::time::sleep(PATIENCE_HERE.mul_f32(0.6)).await;
        }
        let Some((status, headers, mut body)) = reply(&host, &path) else {
            // Says nothing, and stays on the line.
            tokio::time::sleep(Duration::from_secs(60)).await;
            return;
        };
        if let Ok(html) = std::str::from_utf8(&body) {
            body = html.replace("PORT", &private_port.to_string()).into();
        }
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
                "<link rel=icon sizes=48x48 href=https://[::1]:PORT/b.png>\
                 <link rel=icon href=https://router.private.example/a.png>",
            ),
            ("slow.example", "/") => page("<link rel=icon href=/late.png>"),
            ("slow.example", "/late.png") => picture(),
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
            // Each answer comes in time, and all of them together do not.
            ("slow.example", Answer::Unreachable),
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
        assert_eq!(sites.reached.swap(0, Ordering::SeqCst), 1);

        // A page elsewhere, or another machine there, cannot send Shelf to one.
        for start in ["sly.example", "other.private.example"] {
            let answer = sites.ask(&format!("https://{start}/"), true);
            assert!(!matches!(answer, Answer::Icon(_)), "{start}");
            let heard = sites.heard();
            assert!(heard.iter().all(|h| h.starts_with(start)), "{heard:?}");
            // Not even a connection, which `heard` cannot tell when it ends before the request.
            let own = usize::from(start == "other.private.example");
            let reached = sites.reached.swap(0, Ordering::SeqCst);
            assert!(reached <= own * heard.len(), "{start}: {reached}");
        }
    }

    #[test]
    fn a_name_that_leads_nowhere_is_left_alone_unless_the_person_was_just_there() {
        let sites = Sites::open();
        let nowhere = "https://nowhere.example/";
        assert_eq!(sites.ask(nowhere, false), Answer::Private);
        assert_eq!(sites.ask(nowhere, true), Answer::Unreachable);
    }

    #[test]
    fn a_home_with_a_public_address_for_every_machine_is_still_a_home() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let own = ip("2a02:8084:1:2:aa::1");
        assert!(is_same_network(own, ip("2a02:8084:1:2:bb::9")));
        assert!(is_same_network(own, ip("2a02:8084:1:7::9")));
        assert!(!is_same_network(own, ip("2a02:8084:2:2:aa::1")));
        assert!(!is_same_network(ip("89.100.1.2"), ip("89.100.1.3")));
    }

    #[test]
    fn nobody_is_asked_where_a_proxy_is_set_up() {
        let mut sites = Sites::open();
        sites.net.proxies = || {
            let proxy = Matcher::builder().all("http://proxy.example:3128");
            proxy.no("www.good.example").build()
        };
        for page in ["https://good.example/", "https://wiki.private.example/"] {
            assert_eq!(sites.ask(page, true), Answer::Unreachable);
        }
        assert_eq!(sites.heard(), [""; 0]);
        // What may go around it still does.
        let icon = sites.ask("https://www.good.example/", false);
        assert!(matches!(icon, Answer::Icon(_)), "{icon:?}");
    }

    #[test]
    fn a_page_made_to_take_forever_to_read_does_not() {
        let at = Url::parse("https://a.example/").unwrap();
        let started = tokio::time::Instant::now();
        for part in [
            "<link a=b '",
            "<link\"rel=\"icon\"href=x",
            "<link rel=icon href=x>",
        ] {
            let page = part.repeat(MAX_FRONT_PAGE_BYTES / part.len());
            assert!(icons_named(&page, &at).len() <= MAX_NAMED);
        }
        let took = started.elapsed();
        assert!(took < Duration::from_secs(2), "{took:?}");
        // One tag left open does not hide the rest.
        let page = format!(
            "<link title='{}<link rel=icon href=/a.png>",
            " ".repeat(MAX_TAG_BYTES)
        );
        assert_eq!(icons_named(&page, &at)[0].path(), "/a.png");
    }

    #[test]
    fn stopping_waits_for_nothing() {
        let sites = Sites::open();
        let (is_answering, is_done) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let (tell, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let (answering, done): (_, Arc<AtomicBool>) =
            (Arc::clone(&is_answering), Arc::clone(&is_done));
        let mut icons = SiteIcons::new(sites.net, move |_, _| {
            answering.store(true, Ordering::SeqCst);
            // As long as a picture or a page takes to read, on a day when that takes long.
            let waited = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
            done.store(waited.is_err(), Ordering::SeqCst);
        });
        icons.ask(Ask {
            page: Page::parse("https://good.example/").unwrap(),
            was_just_there: false,
        });
        while !is_answering.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        icons.stop();
        assert!(!is_done.load(Ordering::SeqCst));
        // The answer comes when nobody wants it any more.
        assert!(!icons.answered("good.example"));
        drop(tell);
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
            assert_eq!(answer == Answer::Private, site == "wiki.private.example");
            assert!(icons.answered(&site));
        }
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
