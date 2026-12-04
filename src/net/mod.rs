//! Outbound HTTP: clients, the proxy pool, the SSRF guard and request pacing.
//!
//! [`ClientPool`] builds blocking `reqwest` clients per (egress, scope) and
//! caches them. An egress is a configured proxy or the direct connection; a
//! [`ProxyScope`] says what the request is for:
//!
//! * `listing`: Yandex pages. The client keeps cookies, and the cookie jar
//!   belongs to a [`Session`] (one collection job), so a proxy change starts
//!   with a clean jar.
//! * `original`: downloads of pictures from arbitrary sites. No cookies.
//! * `llm`: the model endpoint. Its address is operator configuration, so the
//!   address guard does not apply to it.
//!
//! [`ClientPool::fetch`] is the one way a request leaves the process. It
//! validates the URL, picks an egress, paces, sends, reports the outcome to the
//! proxy pool's health tracking and falls back to the next egress on failure.

mod guard;
mod proxy;

use std::{
    collections::HashMap,
    error::Error as _,
    fmt,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{
    blocking::{Client, RequestBuilder},
    redirect,
};
use url::Url;

pub use self::{
    guard::{GuardResolver, UrlPolicy, check_url, is_public_ip},
    proxy::{
        Affinity, Clock, Egress, EgressStats, Failure, Lease, ProxyPool, ProxyUrl, SystemClock,
        redact_url_text,
    },
};
use crate::{
    config::{Config, ProxyScope},
    discovery::is_yandex,
    util::sha256_hex,
};

/// The scopes of outbound requests.
pub use crate::config::ProxyScope as Scope;

const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = concat!("gallery-archive/", env!("CARGO_PKG_VERSION"));

/// Install ring as the process-wide rustls provider. reqwest is built without
/// a provider and panics when a client is built before one is installed, so
/// call this before building any client. Repeated calls are harmless.
pub fn install_crypto_provider() {
    // rustls 0.23.48 deprecates ring's provider while there is no replacement
    // provider compatible with this crate's no-CMake musl build.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone)]
struct Settings {
    timeout: Duration,
    llm_timeout: Duration,
    delay: Duration,
    allow_private: bool,
    rotate_on_challenge: bool,
}

type ClientKey = (Egress, ProxyScope, u64);

/// Builds, caches and uses the HTTP clients of a process. Share it in an `Arc`.
pub struct ClientPool {
    proxies: ProxyPool,
    settings: Settings,
    clients: Mutex<HashMap<ClientKey, Client>>,
    sessions: AtomicU64,
}

impl fmt::Debug for ClientPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientPool")
            .field("proxies", &self.proxies)
            .field("settings", &self.settings)
            .finish()
    }
}

/// One collection job's view of the pool: its sticky proxy assignment and its
/// cookie jars. Dropping it forgets both.
pub struct Session {
    id: u64,
    pool: Arc<ClientPool>,
    affinity: Affinity,
}

impl Drop for Session {
    fn drop(&mut self) {
        lock(&self.pool.clients).retain(|(_, _, session), _| *session != self.id);
    }
}

/// Whether a redirect to `url`, after `previous` hops, may be followed.
fn check_hop(
    scope: ProxyScope,
    policy: UrlPolicy,
    url: &Url,
    previous: usize,
) -> Result<(), String> {
    if previous >= MAX_REDIRECTS {
        return Err("redirect limit reached".into());
    }
    if let Err(error) = check_url(url, policy) {
        return Err(format!("redirect refused: {error}"));
    }
    if scope == ProxyScope::Listing && !is_yandex(url) {
        return Err("redirect outside allowed URLs".into());
    }
    Ok(())
}

/// The text of a transport error, without URLs or proxy credentials.
fn describe(error: reqwest::Error, secrets: &[String]) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text.push_str(": ");
        text.push_str(&next.to_string());
        cause = next.source();
    }
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret.as_str(), "***");
    }
    text
}

fn classify(error: &reqwest::Error) -> Option<Failure> {
    if error.is_timeout() {
        Some(Failure::Timeout)
    } else if error.is_connect() {
        Some(Failure::Connect)
    } else {
        None
    }
}

impl ClientPool {
    pub fn new(config: &Config) -> Result<Arc<Self>> {
        Self::with_clock(config, Arc::new(SystemClock::default()))
    }

    pub fn with_clock(config: &Config, clock: Arc<dyn Clock>) -> Result<Arc<Self>> {
        install_crypto_provider();
        Ok(Arc::new(Self {
            proxies: ProxyPool::new(&config.proxy, clock)?,
            settings: Settings {
                timeout: config.archive.timeout(),
                llm_timeout: Duration::from_secs(config.llm.timeout_secs),
                delay: Duration::from_millis(config.archive.request_delay_ms),
                allow_private: config.archive.allow_private_networks,
                rotate_on_challenge: config.proxy.rotate_on_challenge,
            },
            clients: Mutex::new(HashMap::new()),
            sessions: AtomicU64::new(1),
        }))
    }

    /// The process-wide pool for this configuration, so concurrent jobs share
    /// proxy health, in-flight counts and pacing. A different network
    /// configuration gets a new pool.
    pub fn shared(config: &Config) -> Result<Arc<Self>> {
        static SHARED: Mutex<Option<(String, Arc<ClientPool>)>> = Mutex::new(None);
        let key = fingerprint(config);
        let mut slot = lock(&SHARED);
        if let Some((current, pool)) = slot.as_ref()
            && *current == key
        {
            return Ok(pool.clone());
        }
        let pool = Self::new(config)?;
        *slot = Some((key, pool.clone()));
        Ok(pool)
    }

    pub fn proxies(&self) -> &ProxyPool {
        &self.proxies
    }

    /// Per-egress statistics for the admin dashboard.
    pub fn stats(&self) -> Vec<EgressStats> {
        self.proxies.stats()
    }

    /// A new job session.
    pub fn session(self: &Arc<Self>) -> Session {
        Session {
            id: self.sessions.fetch_add(1, Ordering::Relaxed),
            pool: self.clone(),
            affinity: Affinity::default(),
        }
    }

    fn policy(&self, scope: ProxyScope) -> UrlPolicy {
        match scope {
            ProxyScope::Listing => UrlPolicy {
                allow_private: self.settings.allow_private,
                default_port_only: true,
            },
            ProxyScope::Original => UrlPolicy {
                allow_private: self.settings.allow_private,
                default_port_only: false,
            },
            // The endpoint is operator configuration, often a local server.
            ProxyScope::Llm => UrlPolicy {
                allow_private: true,
                default_port_only: false,
            },
        }
    }

    /// Validate a request URL for `scope`; see [`check_url`].
    pub fn check_url(&self, url: &Url, scope: ProxyScope) -> Result<()> {
        check_url(url, self.policy(scope))
    }

    fn client(
        &self,
        egress: Egress,
        scope: ProxyScope,
        session: Option<&Session>,
    ) -> Result<Client> {
        // Listing clients carry cookies, so they belong to one session.
        let owner = match (scope, session) {
            (ProxyScope::Listing, Some(session)) => session.id,
            _ => 0,
        };
        let key = (egress, scope, owner);
        let cacheable = scope != ProxyScope::Listing || session.is_some();
        if cacheable && let Some(client) = lock(&self.clients).get(&key) {
            return Ok(client.clone());
        }
        let client = self.build(egress, scope)?;
        if cacheable {
            lock(&self.clients).insert(key, client.clone());
        }
        Ok(client)
    }

    fn build(&self, egress: Egress, scope: ProxyScope) -> Result<Client> {
        let timeout = match scope {
            ProxyScope::Llm => self.settings.llm_timeout,
            _ => self.settings.timeout,
        };
        let policy = self.policy(scope);
        let mut builder = Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .user_agent(USER_AGENT)
            .retry(reqwest::retry::never())
            .cookie_store(scope == ProxyScope::Listing)
            // Proxies come from `[proxy]` only, never from the environment.
            .no_proxy()
            .redirect(match scope {
                ProxyScope::Llm => redirect::Policy::none(),
                _ => redirect::Policy::custom(move |attempt| {
                    match check_hop(scope, policy, attempt.url(), attempt.previous().len()) {
                        Ok(()) => attempt.follow(),
                        Err(reason) => attempt.error(reason),
                    }
                }),
            });
        let mut exempt = Vec::new();
        if let Egress::Proxy(index) = egress {
            let url = self.proxies.url(index).context("unknown proxy")?;
            exempt.push(url.host());
            let proxy = reqwest::Proxy::all(url.secret())
                .map_err(|error| anyhow!(describe(error, &self.proxies.secrets(egress))))?;
            builder = builder.proxy(proxy);
        }
        if !policy.allow_private {
            builder = builder.dns_resolver(Arc::new(GuardResolver::new(exempt)));
        }
        builder
            .build()
            .map_err(|error| anyhow!(describe(error, &self.proxies.secrets(egress))))
            .context("could not initialize the HTTP client")
    }

    /// Wait until a request through `egress` may start.
    fn pace(&self, egress: Egress, scope: ProxyScope) {
        if scope == ProxyScope::Llm || self.settings.delay.is_zero() {
            return;
        }
        thread::sleep(self.proxies.reserve_slot(egress, self.settings.delay));
    }

    /// Send a request and read its response, with proxy selection, health
    /// tracking and fallback.
    ///
    /// `build` makes the request from a client; `read` consumes the response
    /// (and should bound its size); `judge` names the failure a response
    /// represents, if any (a CAPTCHA, an HTTP 429 or 407). A failed egress is
    /// reported to the pool and the request is repeated through the next
    /// one, until none is left; then the last outcome is returned. A CAPTCHA
    /// only moves on when `proxy.rotate_on_challenge` is on.
    pub fn fetch<R>(
        &self,
        scope: ProxyScope,
        session: Option<&Session>,
        url: &Url,
        build: &dyn Fn(&Client) -> RequestBuilder,
        read: &dyn Fn(reqwest::blocking::Response) -> Result<R>,
        judge: &dyn Fn(&R) -> Option<Failure>,
    ) -> Result<R> {
        self.fetch_routed(scope, session, true, url, build, read, judge)
    }

    /// Like [`ClientPool::fetch`]; with `proxied == false` the request always
    /// goes out directly, whatever the proxy scopes say (`llm.use_proxy = false`).
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_routed<R>(
        &self,
        scope: ProxyScope,
        session: Option<&Session>,
        proxied: bool,
        url: &Url,
        build: &dyn Fn(&Client) -> RequestBuilder,
        read: &dyn Fn(reqwest::blocking::Response) -> Result<R>,
        judge: &dyn Fn(&R) -> Option<Failure>,
    ) -> Result<R> {
        self.check_url(url, scope)?;
        let mut tried: Vec<Egress> = Vec::new();
        let mut last: Option<Result<R>> = None;
        loop {
            let affinity = session.map(|session| &session.affinity);
            let lease = if proxied {
                self.proxies.acquire(scope, affinity, &tried)
            } else {
                self.proxies.direct(&tried)
            };
            let Some(lease) = lease else {
                return last
                    .unwrap_or_else(|| bail!("no healthy proxy is available for this request"));
            };
            let egress = lease.egress();
            tried.push(egress);
            self.pace(egress, scope);
            let client = self.client(egress, scope, session)?;
            let response = match build(&client).send() {
                Ok(response) => response,
                Err(error) => {
                    let failure = classify(&error);
                    let error = anyhow!(
                        "request failed: {}",
                        describe(error, &self.proxies.secrets(egress))
                    );
                    match failure {
                        Some(failure) => {
                            lease.failure(failure);
                            last = Some(Err(error));
                            continue;
                        }
                        None => return Err(error),
                    }
                }
            };
            let outcome = read(response)?;
            match judge(&outcome) {
                None => {
                    lease.success();
                    return Ok(outcome);
                }
                Some(failure) => {
                    lease.failure(failure);
                    if failure == Failure::Challenge && !self.settings.rotate_on_challenge {
                        return Ok(outcome);
                    }
                    last = Some(Ok(outcome));
                }
            }
        }
    }
}

/// A key that changes with every setting that shapes the pool, including the
/// proxy URLs with their credentials (which never leave this function).
fn fingerprint(config: &Config) -> String {
    let proxy = &config.proxy;
    let mut text = format!(
        "{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        proxy.strategy,
        proxy.cooldown_secs,
        proxy.max_cooldown_secs,
        proxy.fallback_direct,
        proxy.rotate_on_challenge,
        proxy.failure_threshold,
        config.archive.timeout_secs,
        config.archive.request_delay_ms,
        config.archive.allow_private_networks,
        config.llm.timeout_secs,
    );
    for server in &proxy.servers {
        text.push_str(&format!(
            "|{}|{}|{:?}|{}",
            server.url, server.weight, server.scopes, server.max_concurrent
        ));
    }
    sha256_hex(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{SocketAddr, TcpListener},
        str::FromStr,
        sync::mpsc,
    };

    use super::*;
    use crate::config::{ProxyServer, ProxyStrategy};

    /// A one-thread HTTP server that answers every request with `reply` and
    /// reports the request head it saw.
    fn stub(reply: &'static str) -> (SocketAddr, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut head = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let end = line == "\r\n";
                    head.push_str(&line);
                    if end {
                        break;
                    }
                }
                let _ = sender.send(head);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = stream.flush();
                let mut sink = Vec::new();
                let _ = reader.read_to_end(&mut sink);
            }
        });
        (addr, receiver)
    }

    fn dead_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn get(pool: &Arc<ClientPool>, scope: ProxyScope, url: &str) -> Result<String> {
        let url = Url::parse(url).unwrap();
        pool.fetch(
            scope,
            None,
            &url,
            &|client| client.get(url.clone()),
            &|response| Ok(response.text()?),
            &|_| None,
        )
    }

    fn config(servers: Vec<ProxyServer>) -> Config {
        let mut config = Config::default();
        config.archive.request_delay_ms = 0;
        config.archive.timeout_secs = 5;
        config.proxy.servers = servers;
        config.proxy.strategy = ProxyStrategy::RoundRobin;
        config
    }

    fn proxy(addr: &str, user: bool) -> ProxyServer {
        ProxyServer {
            url: if user {
                format!("http://alice:s3cret@{addr}")
            } else {
                format!("http://{addr}")
            },
            ..ProxyServer::default()
        }
    }

    #[test]
    fn requests_go_through_the_configured_proxy_with_credentials() {
        let (addr, seen) = stub("via-proxy");
        let pool = ClientPool::new(&config(vec![proxy(&addr.to_string(), true)])).unwrap();
        // The target is a public-looking name that does not resolve: only the
        // proxy can answer, and the proxy's own loopback address is exempt
        // from the address guard.
        let body = get(
            &pool,
            ProxyScope::Original,
            "http://images.example.test/a.png?x=1",
        )
        .unwrap();
        assert_eq!(body, "via-proxy");
        let head = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            head.starts_with("GET http://images.example.test/a.png?x=1 HTTP/1.1"),
            "{head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("proxy-authorization: basic "),
            "{head}"
        );
        let stats = pool.stats();
        assert_eq!((stats[1].requests, stats[1].failures), (1, 0));
        assert!(!format!("{stats:?}").contains("s3cret"));
    }

    #[test]
    fn a_dead_proxy_rests_and_the_next_one_serves() {
        let (alive, seen) = stub("second");
        let dead = format!("127.0.0.1:{}", dead_port());
        let mut cfg = config(vec![proxy(&dead, true), proxy(&alive.to_string(), false)]);
        cfg.proxy.failure_threshold = 1;
        let pool = ClientPool::new(&cfg).unwrap();
        let body = get(&pool, ProxyScope::Original, "http://images.example.test/a").unwrap();
        assert_eq!(body, "second");
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        let stats = pool.stats();
        assert_eq!(stats[1].failures, 1);
        assert!(stats[1].cooling_until.is_some());
        assert_eq!(stats[2].failures, 0);
        // The failed proxy is skipped from now on.
        assert_eq!(
            get(&pool, ProxyScope::Original, "http://images.example.test/b").unwrap(),
            "second"
        );
    }

    #[test]
    fn errors_never_show_proxy_credentials() {
        let dead = format!("127.0.0.1:{}", dead_port());
        let mut cfg = config(vec![proxy(&dead, true)]);
        cfg.proxy.fallback_direct = false;
        let pool = ClientPool::new(&cfg).unwrap();
        let error = get(&pool, ProxyScope::Original, "http://images.example.test/a").unwrap_err();
        let text = format!("{error:#} {error:?}");
        assert!(
            !text.contains("s3cret") && !text.contains("alice"),
            "{text}"
        );
    }

    #[test]
    fn direct_requests_to_the_local_network_are_refused_unless_allowed() {
        let (addr, seen) = stub("local");
        let url = format!("http://{addr}/a.png");
        let pool = ClientPool::new(&config(Vec::new())).unwrap();
        let error = get(&pool, ProxyScope::Original, &url).unwrap_err();
        assert!(format!("{error:#}").contains("not public"), "{error:#}");
        assert!(seen.try_recv().is_err(), "the server must not be contacted");

        let mut cfg = config(Vec::new());
        cfg.archive.allow_private_networks = true;
        let pool = ClientPool::new(&cfg).unwrap();
        assert_eq!(get(&pool, ProxyScope::Original, &url).unwrap(), "local");
        // Schemes stay restricted.
        assert!(get(&pool, ProxyScope::Original, "file:///etc/passwd").is_err());
        // The model endpoint may be local.
        let strict = ClientPool::new(&config(Vec::new())).unwrap();
        assert_eq!(get(&strict, ProxyScope::Llm, &url).unwrap(), "local");
    }

    #[test]
    fn redirects_are_checked_at_every_hop() {
        let strict = UrlPolicy {
            allow_private: false,
            default_port_only: false,
        };
        let hop = |scope, url: &str, previous| {
            check_hop(scope, strict, &Url::parse(url).unwrap(), previous)
        };
        let original = ProxyScope::Original;
        assert!(hop(original, "https://cdn.example.com/a.png", 0).is_ok());
        assert!(hop(original, "https://cdn.example.com/a.png", MAX_REDIRECTS - 1).is_ok());
        assert!(hop(original, "https://cdn.example.com/a.png", MAX_REDIRECTS).is_err());
        for bad in [
            "http://127.0.0.1/secret",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/",
            "http://localhost:8080/",
            "ftp://example.com/",
            "https://user:pw@example.com/",
        ] {
            assert!(hop(original, bad, 0).is_err(), "{bad}");
        }
        // Listing redirects must stay on Yandex.
        assert!(hop(ProxyScope::Listing, "https://yandex.com/showcaptcha", 0).is_ok());
        assert!(hop(ProxyScope::Listing, "https://other.example/", 0).is_err());
    }

    #[test]
    fn a_live_redirect_to_credentials_is_refused() {
        let redirector = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = redirector.local_addr().unwrap();
        thread::spawn(move || {
            for stream in redirector.incoming() {
                let mut stream = stream.unwrap();
                let mut buffer = [0; 1024];
                let _ = stream.read(&mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: http://u:p@127.0.0.1:9/x\r\nContent-Length: 0\r\n\r\n"
                );
            }
        });
        let mut cfg = config(Vec::new());
        cfg.archive.allow_private_networks = true;
        let pool = ClientPool::new(&cfg).unwrap();
        let error = get(&pool, ProxyScope::Original, &format!("http://{addr}/a")).unwrap_err();
        assert!(
            format!("{error:#}").contains("redirect refused"),
            "{error:#}"
        );
    }

    #[test]
    fn the_resolver_refuses_names_that_point_at_the_local_network() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let guarded = GuardResolver::new(Vec::new());
        let name = reqwest::dns::Name::from_str("localhost").unwrap();
        assert!(
            runtime
                .block_on(reqwest::dns::Resolve::resolve(&guarded, name))
                .is_err()
        );
        // A proxy host is exempt.
        let exempt = GuardResolver::new(["localhost".to_owned()]);
        let name = reqwest::dns::Name::from_str("localhost").unwrap();
        let found = runtime
            .block_on(reqwest::dns::Resolve::resolve(&exempt, name))
            .unwrap()
            .count();
        assert!(found > 0);
    }

    #[test]
    fn pools_and_sessions_are_shared_and_cleaned_up() {
        let mut cfg = config(Vec::new());
        cfg.archive.timeout_secs = 7;
        let a = ClientPool::shared(&cfg).unwrap();
        let b = ClientPool::shared(&cfg).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        cfg.archive.timeout_secs = 8;
        assert!(!Arc::ptr_eq(&a, &ClientPool::shared(&cfg).unwrap()));

        let session = a.session();
        a.client(Egress::Direct, ProxyScope::Listing, Some(&session))
            .unwrap();
        a.client(Egress::Direct, ProxyScope::Original, None)
            .unwrap();
        assert_eq!(lock(&a.clients).len(), 2);
        drop(session);
        assert_eq!(lock(&a.clients).len(), 1);
    }
}
