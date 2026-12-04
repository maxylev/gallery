//! The proxy pool: which egress (a proxy, or a direct connection) serves the
//! next request, and which proxies are resting after failures.
//!
//! The pool decides and counts; it does no I/O. Time comes from an injectable
//! [`Clock`], so rotation, cooldown and fallback are tested without sleeping.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use url::Url;

use crate::config::{ProxyConfig, ProxyScope, ProxyStrategy};

/// A monotonic clock, as the time since an arbitrary origin.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// The real clock.
pub struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// A proxy URL whose credentials never appear in `Display`, `Debug` or errors.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyUrl {
    url: Url,
}

impl ProxyUrl {
    /// Parse an `http`, `https`, `socks5` or `socks5h` URL, with optional
    /// credentials. The error does not include the input.
    pub fn parse(text: &str) -> Result<Self> {
        let url = Url::parse(text).context("the proxy URL is not valid")?;
        ensure!(
            matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") && url.has_host(),
            "the proxy URL must be an http, https, socks5 or socks5h URL"
        );
        Ok(Self { url })
    }

    /// The URL with its credentials, for the HTTP client only.
    pub(crate) fn secret(&self) -> &str {
        self.url.as_str()
    }

    /// The proxy's host name, used to exempt it from the address guard.
    pub fn host(&self) -> String {
        self.url
            .host_str()
            .unwrap_or_default()
            .trim_matches(['[', ']'])
            .to_owned()
    }

    pub fn has_credentials(&self) -> bool {
        !self.url.username().is_empty() || self.url.password().is_some()
    }

    /// Every piece of the URL that must not be shown.
    fn secrets(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        if self.has_credentials() {
            secrets.push(self.url.as_str().to_owned());
            for part in [Some(self.url.username()), self.url.password()]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
            {
                secrets.push(part.to_owned());
                if let Ok(decoded) = percent_decode(part) {
                    secrets.push(decoded);
                }
            }
        }
        secrets
    }
}

fn percent_decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                char::from(bytes[i + 1]).to_digit(16),
                char::from(bytes[i + 2]).to_digit(16),
            )
        {
            out.push(u8::try_from(h * 16 + l)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}

impl fmt::Display for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://", self.url.scheme())?;
        if self.has_credentials() {
            f.write_str("***@")?;
        }
        match self.url.host() {
            Some(url::Host::Ipv6(ip)) => write!(f, "[{ip}]")?,
            Some(host) => write!(f, "{host}")?,
            None => {}
        }
        if let Some(port) = self.url.port() {
            write!(f, ":{port}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProxyUrl({self})")
    }
}

/// Show a proxy URL given as text without its credentials.
pub fn redact_url_text(text: &str) -> String {
    ProxyUrl::parse(text).map_or_else(|_| "<invalid proxy URL>".to_owned(), |url| url.to_string())
}

/// Where a request goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Egress {
    Direct,
    /// The index in `[[proxy.servers]]`.
    Proxy(usize),
}

/// Why an egress failed. These count against a proxy's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Connect,
    Timeout,
    RateLimited,
    /// Yandex showed a CAPTCHA to this address.
    Challenge,
    /// The proxy refused our credentials (HTTP 407).
    Auth,
}

impl Failure {
    /// Failures that rest a proxy at once instead of after the threshold.
    fn immediate(self) -> bool {
        matches!(self, Self::Challenge | Self::Auth)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited",
            Self::Challenge => "challenge",
            Self::Auth => "auth",
        }
    }
}

/// A job's proxy assignment, for `strategy = "sticky"`: the same proxy serves
/// each scope for as long as it is healthy.
#[derive(Default)]
pub struct Affinity(Mutex<HashMap<ProxyScope, usize>>);

impl Affinity {
    fn get(&self, scope: ProxyScope) -> Option<usize> {
        lock(&self.0).get(&scope).copied()
    }

    fn set(&self, scope: ProxyScope, index: usize) {
        lock(&self.0).insert(scope, index);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Server {
    url: ProxyUrl,
    weight: u32,
    scopes: Vec<ProxyScope>,
    max_concurrent: u32,
}

#[derive(Default)]
struct Health {
    requests: u64,
    failures: u64,
    consecutive: u32,
    cooling_until: Option<Duration>,
    in_flight: u32,
    current_weight: i64,
    last_failure: Option<Failure>,
    /// The earliest start of the next request through this egress.
    next_slot: Duration,
}

struct State {
    /// Index 0 is the direct connection, `1 + i` is `servers[i]`.
    health: Vec<Health>,
    rng: u64,
}

/// A snapshot of one egress for the admin dashboard. It never holds credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EgressStats {
    /// `direct`, or the redacted proxy URL.
    pub name: String,
    pub direct: bool,
    pub scopes: Vec<ProxyScope>,
    pub weight: u32,
    pub max_concurrent: u32,
    pub requests: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    /// Unix seconds until which the proxy rests, when it does.
    pub cooling_until: Option<i64>,
    pub in_flight: u32,
    /// The kind of the most recent failure.
    pub last_failure: Option<&'static str>,
}

struct Inner {
    servers: Vec<Server>,
    strategy: ProxyStrategy,
    cooldown: Duration,
    max_cooldown: Duration,
    fallback_direct: bool,
    threshold: u32,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

/// The proxies and their health. Cheap to clone; clones share state.
#[derive(Clone)]
pub struct ProxyPool {
    inner: Arc<Inner>,
}

impl fmt::Debug for ProxyPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyPool")
            .field(
                "servers",
                &self
                    .inner
                    .servers
                    .iter()
                    .map(|s| &s.url)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ProxyPool {
    pub fn new(config: &ProxyConfig, clock: Arc<dyn Clock>) -> Result<Self> {
        let mut seed = [0u8; 8];
        // A failed entropy source only makes `random` less random.
        let _ = getrandom::fill(&mut seed);
        Self::with_seed(config, clock, u64::from_le_bytes(seed))
    }

    pub fn with_seed(config: &ProxyConfig, clock: Arc<dyn Clock>, seed: u64) -> Result<Self> {
        let servers = config
            .servers
            .iter()
            .enumerate()
            .map(|(index, server)| {
                Ok(Server {
                    url: ProxyUrl::parse(&server.url)
                        .with_context(|| format!("proxy.servers[{index}].url"))?,
                    weight: server.weight.max(1),
                    scopes: server.scopes.clone(),
                    max_concurrent: server.max_concurrent.max(1),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let health = (0..=servers.len()).map(|_| Health::default()).collect();
        Ok(Self {
            inner: Arc::new(Inner {
                servers,
                strategy: config.strategy,
                cooldown: Duration::from_secs(config.cooldown_secs),
                max_cooldown: Duration::from_secs(config.max_cooldown_secs),
                fallback_direct: config.fallback_direct,
                threshold: config.failure_threshold.max(1),
                clock,
                state: Mutex::new(State {
                    health,
                    rng: seed | 1,
                }),
            }),
        })
    }

    /// The configured proxy at `index`.
    pub fn url(&self, index: usize) -> Option<&ProxyUrl> {
        self.inner.servers.get(index).map(|server| &server.url)
    }

    pub fn len(&self) -> usize {
        self.inner.servers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.servers.is_empty()
    }

    /// Whether any proxy is configured for `scope`.
    pub fn serves(&self, scope: ProxyScope) -> bool {
        self.inner
            .servers
            .iter()
            .any(|server| server.scopes.contains(&scope))
    }

    /// Choose the egress for the next request of `scope`, skipping `exclude`
    /// (egresses already tried for it). With `strategy = "sticky"` and an
    /// `affinity`, the job keeps its proxy while it is healthy.
    ///
    /// Without proxies for the scope the answer is always the direct
    /// connection. `None` means every proxy is resting or busy and direct
    /// fallback is off or already tried.
    pub fn acquire(
        &self,
        scope: ProxyScope,
        affinity: Option<&Affinity>,
        exclude: &[Egress],
    ) -> Option<Lease> {
        let inner = &self.inner;
        if !self.serves(scope) {
            return exclude
                .iter()
                .all(|egress| *egress != Egress::Direct)
                .then(|| self.lease(Egress::Direct));
        }
        let now = inner.clock.now();
        let mut state = lock(&inner.state);
        let eligible = |state: &State, index: usize| {
            let server = &inner.servers[index];
            let health = &state.health[index + 1];
            server.scopes.contains(&scope)
                && !exclude.contains(&Egress::Proxy(index))
                && health.cooling_until.is_none_or(|until| now >= until)
                && health.in_flight < server.max_concurrent
        };
        let mut chosen = None;
        if inner.strategy == ProxyStrategy::Sticky
            && let Some(affinity) = affinity
            && let Some(index) = affinity.get(scope)
            && eligible(&state, index)
        {
            chosen = Some(index);
        }
        if chosen.is_none() {
            let candidates: Vec<usize> = (0..inner.servers.len())
                .filter(|&index| eligible(&state, index))
                .collect();
            chosen = match inner.strategy {
                ProxyStrategy::Random => weighted_random(inner, &mut state, &candidates),
                ProxyStrategy::RoundRobin | ProxyStrategy::Sticky => {
                    smooth_round_robin(inner, &mut state, &candidates)
                }
            };
            if inner.strategy == ProxyStrategy::Sticky
                && let (Some(index), Some(affinity)) = (chosen, affinity)
            {
                affinity.set(scope, index);
            }
        }
        let egress = match chosen {
            Some(index) => Egress::Proxy(index),
            None if inner.fallback_direct && !exclude.contains(&Egress::Direct) => Egress::Direct,
            None => return None,
        };
        let slot = slot(egress);
        state.health[slot].in_flight += 1;
        drop(state);
        Some(Lease {
            pool: self.clone(),
            egress,
            settled: false,
        })
    }

    /// The direct connection, unless it is in `exclude`.
    pub fn direct(&self, exclude: &[Egress]) -> Option<Lease> {
        (!exclude.contains(&Egress::Direct)).then(|| self.lease(Egress::Direct))
    }

    fn lease(&self, egress: Egress) -> Lease {
        lock(&self.inner.state).health[slot(egress)].in_flight += 1;
        Lease {
            pool: self.clone(),
            egress,
            settled: false,
        }
    }

    /// Reserve the next request start of `egress`, at least `delay` after the
    /// previous one through the same egress. Returns how long to wait first.
    pub fn reserve_slot(&self, egress: Egress, delay: Duration) -> Duration {
        let now = self.inner.clock.now();
        let mut state = lock(&self.inner.state);
        let health = &mut state.health[slot(egress)];
        let start = health.next_slot.max(now);
        health.next_slot = start + delay;
        start - now
    }

    /// Per-egress statistics: the direct connection first, then every proxy.
    pub fn stats(&self) -> Vec<EgressStats> {
        let inner = &self.inner;
        let now = inner.clock.now();
        let unix_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64);
        let state = lock(&inner.state);
        let row = |index: usize, health: &Health| {
            let cooling_until = health
                .cooling_until
                .filter(|until| *until > now)
                .map(|until| unix_now + (until - now).as_secs().max(1) as i64);
            let server = index.checked_sub(1).map(|i| &inner.servers[i]);
            EgressStats {
                name: server.map_or_else(|| "direct".to_owned(), |s| s.url.to_string()),
                direct: server.is_none(),
                scopes: server.map_or_else(
                    || vec![ProxyScope::Listing, ProxyScope::Original, ProxyScope::Llm],
                    |s| s.scopes.clone(),
                ),
                weight: server.map_or(1, |s| s.weight),
                max_concurrent: server.map_or(0, |s| s.max_concurrent),
                requests: health.requests,
                failures: health.failures,
                consecutive_failures: health.consecutive,
                cooling_until,
                in_flight: health.in_flight,
                last_failure: health.last_failure.map(Failure::label),
            }
        };
        state
            .health
            .iter()
            .enumerate()
            .map(|(index, health)| row(index, health))
            .collect()
    }

    /// Text that must be removed from an error message that involves `egress`.
    pub(crate) fn secrets(&self, egress: Egress) -> Vec<String> {
        match egress {
            Egress::Direct => Vec::new(),
            Egress::Proxy(index) => self.inner.servers[index].url.secrets(),
        }
    }

    fn settle(&self, egress: Egress, outcome: Option<Result<(), Failure>>) {
        let inner = &self.inner;
        let now = inner.clock.now();
        let mut state = lock(&inner.state);
        let health = &mut state.health[slot(egress)];
        health.in_flight = health.in_flight.saturating_sub(1);
        let Some(outcome) = outcome else { return };
        health.requests += 1;
        // The direct connection is the last resort and never rests.
        let is_proxy = egress != Egress::Direct;
        match outcome {
            Ok(()) => {
                health.consecutive = 0;
                health.cooling_until = None;
            }
            Err(failure) => {
                health.failures += 1;
                health.last_failure = Some(failure);
                health.consecutive = health.consecutive.saturating_add(1);
                if failure.immediate() {
                    health.consecutive = health.consecutive.max(inner.threshold);
                }
                if is_proxy && health.consecutive >= inner.threshold {
                    let doublings = (health.consecutive - inner.threshold).min(20);
                    let rest = inner
                        .cooldown
                        .saturating_mul(1 << doublings)
                        .min(inner.max_cooldown);
                    health.cooling_until = Some(now + rest);
                }
            }
        }
    }
}

fn slot(egress: Egress) -> usize {
    match egress {
        Egress::Direct => 0,
        Egress::Proxy(index) => index + 1,
    }
}

/// Smooth weighted round robin (as nginx): spreads picks evenly in proportion
/// to the weights, and copes with a candidate set that changes.
fn smooth_round_robin(inner: &Inner, state: &mut State, candidates: &[usize]) -> Option<usize> {
    let total: i64 = candidates
        .iter()
        .map(|&i| i64::from(inner.servers[i].weight))
        .sum();
    let mut best: Option<usize> = None;
    for &index in candidates {
        state.health[index + 1].current_weight += i64::from(inner.servers[index].weight);
        let current = state.health[index + 1].current_weight;
        if best.is_none_or(|b| current > state.health[b + 1].current_weight) {
            best = Some(index);
        }
    }
    if let Some(best) = best {
        state.health[best + 1].current_weight -= total;
    }
    best
}

fn weighted_random(inner: &Inner, state: &mut State, candidates: &[usize]) -> Option<usize> {
    let total: u64 = candidates
        .iter()
        .map(|&i| u64::from(inner.servers[i].weight))
        .sum();
    if total == 0 {
        return None;
    }
    // xorshift64*: plenty for load spreading.
    state.rng ^= state.rng >> 12;
    state.rng ^= state.rng << 25;
    state.rng ^= state.rng >> 27;
    let mut pick = state.rng.wrapping_mul(0x2545_f491_4f6c_dd1d) % total;
    for &index in candidates {
        let weight = u64::from(inner.servers[index].weight);
        if pick < weight {
            return Some(index);
        }
        pick -= weight;
    }
    candidates.last().copied()
}

/// One in-flight request through an egress. Report the outcome with
/// [`Lease::success`] or [`Lease::failure`]; dropping it unreported only
/// releases the capacity.
pub struct Lease {
    pool: ProxyPool,
    egress: Egress,
    settled: bool,
}

impl Lease {
    pub fn egress(&self) -> Egress {
        self.egress
    }

    pub fn success(mut self) {
        self.settled = true;
        self.pool.settle(self.egress, Some(Ok(())));
    }

    pub fn failure(mut self, failure: Failure) {
        self.settled = true;
        self.pool.settle(self.egress, Some(Err(failure)));
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.settled {
            self.pool.settle(self.egress, None);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::config::ProxyServer;

    /// A clock that moves only when told to.
    #[derive(Default)]
    pub(crate) struct ManualClock(AtomicU64);

    impl ManualClock {
        pub(crate) fn advance(&self, by: Duration) {
            self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    pub(crate) fn config(strategy: ProxyStrategy, weights: &[u32]) -> ProxyConfig {
        ProxyConfig {
            strategy,
            servers: weights
                .iter()
                .enumerate()
                .map(|(i, &weight)| ProxyServer {
                    url: format!("http://user{i}:pass{i}@proxy{i}.example:3128"),
                    weight,
                    ..ProxyServer::default()
                })
                .collect(),
            ..ProxyConfig::default()
        }
    }

    fn pool(config: &ProxyConfig) -> (ProxyPool, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::default());
        (
            ProxyPool::with_seed(config, clock.clone(), 42).unwrap(),
            clock,
        )
    }

    fn pick(pool: &ProxyPool, scope: ProxyScope, affinity: Option<&Affinity>) -> Egress {
        let lease = pool.acquire(scope, affinity, &[]).unwrap();
        let egress = lease.egress();
        lease.success();
        egress
    }

    #[test]
    fn urls_are_redacted_everywhere() {
        let url = ProxyUrl::parse("socks5://al%40ice:s3cret@10.0.0.2:1080").unwrap();
        for text in [format!("{url}"), format!("{url:?}")] {
            assert!(!text.contains("s3cret"), "{text}");
            assert!(
                !text.contains("al%40ice") && !text.contains("alice"),
                "{text}"
            );
        }
        assert_eq!(url.to_string(), "socks5://***@10.0.0.2:1080");
        assert!(url.secrets().iter().any(|s| s == "s3cret"));
        assert!(url.secrets().iter().any(|s| s == "al@ice"));
        assert_eq!(
            ProxyUrl::parse("http://proxy.example:3128")
                .unwrap()
                .to_string(),
            "http://proxy.example:3128"
        );
        assert_eq!(
            redact_url_text("http://u:p@[::1]:8080"),
            "http://***@[::1]:8080"
        );
        assert_eq!(
            redact_url_text("not a url with secret"),
            "<invalid proxy URL>"
        );
        assert!(ProxyUrl::parse("ftp://p:1").is_err());
        let error = ProxyUrl::parse("ftp://user:pw@p:1").unwrap_err();
        assert!(!format!("{error:#}").contains("pw"));
        // The config's Debug output is redacted too.
        let cfg = config(ProxyStrategy::RoundRobin, &[1]);
        assert!(!format!("{cfg:?}").contains("pass0"));
        let (pool, _) = pool(&cfg);
        assert!(!format!("{pool:?}").contains("pass0"));
        assert!(!format!("{:?}", pool.stats()).contains("pass0"));
    }

    #[test]
    fn without_proxies_everything_is_direct() {
        let (pool, _) = pool(&ProxyConfig::default());
        for scope in [ProxyScope::Listing, ProxyScope::Original, ProxyScope::Llm] {
            assert_eq!(pick(&pool, scope, None), Egress::Direct);
        }
        // A tried direct connection is not offered again.
        assert!(
            pool.acquire(ProxyScope::Listing, None, &[Egress::Direct])
                .is_none()
        );
    }

    #[test]
    fn proxies_only_serve_their_scopes() {
        let mut cfg = config(ProxyStrategy::RoundRobin, &[1]);
        cfg.servers[0].scopes = vec![ProxyScope::Listing];
        let (pool, _) = pool(&cfg);
        assert_eq!(pick(&pool, ProxyScope::Listing, None), Egress::Proxy(0));
        assert_eq!(pick(&pool, ProxyScope::Original, None), Egress::Direct);
        assert_eq!(pick(&pool, ProxyScope::Llm, None), Egress::Direct);
    }

    #[test]
    fn round_robin_follows_the_weights() {
        let (pool, _) = pool(&config(ProxyStrategy::RoundRobin, &[3, 1]));
        let mut counts = [0usize; 2];
        let mut order = Vec::new();
        for _ in 0..8 {
            let Egress::Proxy(index) = pick(&pool, ProxyScope::Listing, None) else {
                panic!("expected a proxy");
            };
            counts[index] += 1;
            order.push(index);
        }
        assert_eq!(counts, [6, 2]);
        // Smooth: the light proxy is not starved to the end of each round.
        assert_eq!(&order[..4], &[0, 0, 1, 0]);
    }

    #[test]
    fn random_respects_weights_and_is_reproducible() {
        let run = |seed| {
            let clock = Arc::new(ManualClock::default());
            let pool =
                ProxyPool::with_seed(&config(ProxyStrategy::Random, &[9, 1]), clock, seed).unwrap();
            (0..2000)
                .filter(|_| pick(&pool, ProxyScope::Listing, None) == Egress::Proxy(0))
                .count()
        };
        let heavy = run(7);
        assert!((1650..=1950).contains(&heavy), "{heavy}");
        assert_eq!(heavy, run(7));
    }

    #[test]
    fn sticky_keeps_a_job_on_one_proxy_until_it_fails() {
        let (pool, clock) = pool(&config(ProxyStrategy::Sticky, &[1, 1, 1]));
        let job_a = Affinity::default();
        let job_b = Affinity::default();
        let a = pick(&pool, ProxyScope::Listing, Some(&job_a));
        let b = pick(&pool, ProxyScope::Listing, Some(&job_b));
        assert_ne!(a, b, "jobs are spread over the proxies");
        for _ in 0..5 {
            assert_eq!(pick(&pool, ProxyScope::Listing, Some(&job_a)), a);
            assert_eq!(pick(&pool, ProxyScope::Listing, Some(&job_b)), b);
        }
        // Scopes are assigned independently.
        let original = pick(&pool, ProxyScope::Original, Some(&job_a));
        assert_eq!(pick(&pool, ProxyScope::Original, Some(&job_a)), original);
        // A failure moves the job to another proxy, and it stays there.
        pool.acquire(ProxyScope::Listing, Some(&job_a), &[])
            .unwrap()
            .failure(Failure::Challenge);
        let moved = pick(&pool, ProxyScope::Listing, Some(&job_a));
        assert_ne!(moved, a);
        assert_eq!(pick(&pool, ProxyScope::Listing, Some(&job_a)), moved);
        // Without an affinity, sticky behaves like round robin.
        assert!(matches!(
            pick(&pool, ProxyScope::Listing, None),
            Egress::Proxy(_)
        ));
        clock.advance(Duration::from_secs(1));
    }

    #[test]
    fn failures_rest_a_proxy_with_exponential_backoff() {
        let mut cfg = config(ProxyStrategy::RoundRobin, &[1]);
        cfg.cooldown_secs = 10;
        cfg.max_cooldown_secs = 35;
        cfg.failure_threshold = 2;
        cfg.fallback_direct = false;
        let (pool, clock) = pool(&cfg);
        let fail = |failure| {
            pool.acquire(ProxyScope::Listing, None, &[])
                .unwrap()
                .failure(failure)
        };
        // One failure is below the threshold.
        fail(Failure::Connect);
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_some());
        // The second rests it for the base cooldown.
        fail(Failure::Timeout);
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_none());
        let stats = pool.stats();
        assert_eq!(stats[1].consecutive_failures, 2);
        assert!(stats[1].cooling_until.is_some());
        assert_eq!(stats[1].last_failure, Some("timeout"));
        clock.advance(Duration::from_secs(9));
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_none());
        clock.advance(Duration::from_secs(1));
        // Back, but one more failure doubles the rest: 20 s, then 35 s (capped).
        fail(Failure::Connect);
        clock.advance(Duration::from_secs(19));
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_none());
        clock.advance(Duration::from_secs(1));
        fail(Failure::Connect);
        clock.advance(Duration::from_secs(34));
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_none());
        clock.advance(Duration::from_secs(1));
        // A success resets everything.
        pool.acquire(ProxyScope::Listing, None, &[])
            .unwrap()
            .success();
        let stats = pool.stats();
        assert_eq!(stats[1].consecutive_failures, 0);
        assert_eq!(stats[1].cooling_until, None);
        assert_eq!((stats[1].requests, stats[1].failures), (5, 4));
        fail(Failure::RateLimited);
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_some());
    }

    #[test]
    fn a_challenge_or_auth_failure_rests_at_once() {
        let mut cfg = config(ProxyStrategy::RoundRobin, &[1, 1]);
        cfg.fallback_direct = false;
        let (pool, _) = pool(&cfg);
        pool.acquire(ProxyScope::Listing, None, &[Egress::Proxy(1)])
            .unwrap()
            .failure(Failure::Challenge);
        // Only proxy 1 is left until the cooldown ends.
        for _ in 0..4 {
            assert_eq!(pick(&pool, ProxyScope::Listing, None), Egress::Proxy(1));
        }
        pool.acquire(ProxyScope::Listing, None, &[])
            .unwrap()
            .failure(Failure::Auth);
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_none());
    }

    #[test]
    fn falls_back_to_the_next_proxy_and_then_direct() {
        let (pool, _) = pool(&config(ProxyStrategy::RoundRobin, &[1, 1]));
        let first = pool.acquire(ProxyScope::Original, None, &[]).unwrap();
        let tried = [first.egress()];
        let second = pool.acquire(ProxyScope::Original, None, &tried).unwrap();
        assert!(matches!(second.egress(), Egress::Proxy(_)));
        assert_ne!(first.egress(), second.egress());
        let tried = [first.egress(), second.egress()];
        let direct = pool.acquire(ProxyScope::Original, None, &tried).unwrap();
        assert_eq!(direct.egress(), Egress::Direct);
        let tried = [first.egress(), second.egress(), Egress::Direct];
        assert!(pool.acquire(ProxyScope::Original, None, &tried).is_none());

        let mut cfg = config(ProxyStrategy::RoundRobin, &[1]);
        cfg.fallback_direct = false;
        let (strict, _) = self::pool(&cfg);
        assert!(
            strict
                .acquire(ProxyScope::Original, None, &[Egress::Proxy(0)])
                .is_none()
        );
    }

    #[test]
    fn max_concurrent_limits_in_flight_requests() {
        let mut cfg = config(ProxyStrategy::RoundRobin, &[1]);
        cfg.servers[0].max_concurrent = 2;
        let (pool, _) = pool(&cfg);
        let a = pool.acquire(ProxyScope::Listing, None, &[]).unwrap();
        let b = pool.acquire(ProxyScope::Listing, None, &[]).unwrap();
        assert_eq!(a.egress(), Egress::Proxy(0));
        assert_eq!(b.egress(), Egress::Proxy(0));
        assert_eq!(pool.stats()[1].in_flight, 2);
        // The third request overflows to the direct connection.
        assert_eq!(
            pool.acquire(ProxyScope::Listing, None, &[])
                .unwrap()
                .egress(),
            Egress::Direct
        );
        drop(a);
        assert_eq!(pool.stats()[1].in_flight, 1);
        // Dropping without a report counts nothing.
        assert_eq!(pool.stats()[1].requests, 0);
        b.success();
        assert_eq!(pool.stats()[1].in_flight, 0);
        assert_eq!(pool.stats()[1].requests, 1);
    }

    #[test]
    fn the_direct_connection_never_rests() {
        let (pool, _) = pool(&ProxyConfig::default());
        for _ in 0..10 {
            pool.acquire(ProxyScope::Listing, None, &[])
                .unwrap()
                .failure(Failure::Connect);
        }
        assert!(pool.acquire(ProxyScope::Listing, None, &[]).is_some());
        assert_eq!(pool.stats()[0].failures, 10);
        assert_eq!(pool.stats()[0].cooling_until, None);
    }

    #[test]
    fn requests_are_paced_per_egress() {
        let (pool, clock) = pool(&config(ProxyStrategy::RoundRobin, &[1]));
        let delay = Duration::from_millis(500);
        let wait = |egress| pool.reserve_slot(egress, delay);
        assert_eq!(wait(Egress::Direct), Duration::ZERO);
        // The same egress queues up; another one is independent.
        assert_eq!(wait(Egress::Direct), delay);
        assert_eq!(wait(Egress::Direct), delay * 2);
        assert_eq!(wait(Egress::Proxy(0)), Duration::ZERO);
        clock.advance(Duration::from_millis(1500));
        assert_eq!(wait(Egress::Direct), Duration::ZERO);
        assert_eq!(wait(Egress::Proxy(0)), Duration::ZERO);
    }
}
