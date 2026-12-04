//! Client addresses, per-IP rate limits, bot detection and security headers.

use std::{
    collections::{BTreeMap, HashMap},
    hash::{BuildHasher, RandomState},
    net::{IpAddr, Ipv6Addr},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

use crate::config::Cidr;

/// The address that counts as the visitor: the socket peer, or the right-most
/// `X-Forwarded-For` entry that is not itself a trusted proxy, when the peer is trusted.
pub fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[Cidr]) -> IpAddr {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(peer) {
        return peer;
    }
    let entries: Vec<IpAddr> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|entry| entry.trim().parse().ok())
        .collect();
    // Walk from the proxy side towards the client; the first untrusted hop is the client.
    entries
        .iter()
        .rev()
        .copied()
        .find(|ip| !is_trusted(*ip))
        .or_else(|| entries.first().copied())
        .unwrap_or(peer)
}

/// A key that groups IPv6 addresses by their /64 network.
fn bucket_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let mut octets = v6.octets();
            octets[8..].fill(0);
            IpAddr::V6(Ipv6Addr::from(octets))
        }
    }
}

struct Bucket {
    tokens: f64,
    updated: Instant,
}

/// A per-IP token bucket with bounded memory.
///
/// Each bucket holds `burst + 1` tokens and refills at `per_minute / 60` tokens
/// per second. Addresses live in sharded maps; a shard that fills up first
/// drops buckets that have refilled completely (idle visitors), then everything.
pub struct RateLimiter {
    shards: Vec<Mutex<HashMap<IpAddr, Bucket>>>,
    hasher: RandomState,
    capacity: f64,
    per_second: f64,
    shard_limit: usize,
}

const SHARDS: usize = 16;
const SHARD_LIMIT: usize = 16_384;

impl RateLimiter {
    /// A limiter allowing `per_minute` requests per IP with `burst` extra; `0` disables it.
    pub fn new(per_minute: u32, burst: u32) -> Self {
        Self::with_limit(per_minute, burst, SHARD_LIMIT)
    }

    fn with_limit(per_minute: u32, burst: u32, shard_limit: usize) -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
            hasher: RandomState::new(),
            capacity: f64::from(burst) + 1.0,
            per_second: f64::from(per_minute) / 60.0,
            shard_limit,
        }
    }

    /// Take a token for `ip`; `Err(retry_after)` when none is left.
    pub fn check(&self, ip: IpAddr) -> Result<(), Duration> {
        self.check_at(ip, Instant::now())
    }

    fn check_at(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        if self.per_second <= 0.0 {
            return Ok(());
        }
        let key = bucket_key(ip);
        let shard = &self.shards[self.hasher.hash_one(key) as usize % SHARDS];
        let mut map = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.len() >= self.shard_limit && !map.contains_key(&key) {
            let (capacity, rate) = (self.capacity, self.per_second);
            map.retain(|_, b| {
                b.tokens + now.saturating_duration_since(b.updated).as_secs_f64() * rate < capacity
            });
            if map.len() >= self.shard_limit {
                map.clear();
            }
        }
        let bucket = map.entry(key).or_insert(Bucket {
            tokens: self.capacity,
            updated: now,
        });
        let elapsed = now.saturating_duration_since(bucket.updated).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.per_second).min(self.capacity);
        bucket.updated = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let wait = (1.0 - bucket.tokens) / self.per_second;
            Err(Duration::from_secs_f64(wait.max(1.0).ceil()))
        }
    }

    /// Buckets currently held, for tests.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().unwrap().len()).sum()
    }
}

/// Whether a user agent looks like a crawler, monitor or script.
pub fn is_bot(user_agent: Option<&str>) -> bool {
    let Some(agent) = user_agent.map(str::trim).filter(|a| !a.is_empty()) else {
        return true;
    };
    let agent = agent.to_ascii_lowercase();
    [
        "bot",
        "crawl",
        "spider",
        "slurp",
        "facebookexternalhit",
        "bingpreview",
        "headless",
        "lighthouse",
        "pingdom",
        "uptime",
        "monitor",
        "python-requests",
        "go-http-client",
        "curl/",
        "wget/",
        "httpclient",
        "okhttp",
        "libwww",
        "scrapy",
        "yandex",
        "mediapartners",
        "preview",
    ]
    .iter()
    .any(|needle| agent.contains(needle))
}

/// The host name of a `Host` header value, without port and lowercased.
pub fn host_name(host: &str) -> String {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether a host name is this machine.
pub fn is_loopback_host(name: &str) -> bool {
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Insert `name: value` unless the response already has the header.
pub fn set_default(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if !headers.contains_key(&name)
        && let Ok(value) = HeaderValue::from_str(value)
    {
        headers.insert(name, value);
    }
}

const BASE_CSP: &str = "default-src 'self'; img-src 'self' data:; script-src 'self'; \
     style-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; \
     object-src 'none'";

/// The strict Content-Security-Policy of HTML pages with the operator's extra
/// sources merged in.
///
/// Both sides are parsed into directive -> sources. A directive present in both
/// keeps its position and gets the union of the sources (each exactly once, the
/// base's first); `'none'` is dropped from a directive that gains a real source,
/// because `'none'` next to other sources is invalid. Directives the base does
/// not have follow in alphabetical order, so the header is deterministic.
pub fn content_security_policy(extra: &BTreeMap<String, Vec<String>>) -> String {
    let mut policy = parse_policy(BASE_CSP);
    let mut added: Vec<(String, Vec<String>)> = Vec::new();
    for (name, sources) in extra {
        let target = match policy.iter_mut().find(|(n, _)| n == name) {
            Some((_, list)) => list,
            None => {
                added.push((name.clone(), Vec::new()));
                &mut added.last_mut().expect("just pushed").1
            }
        };
        for source in sources {
            if !target.iter().any(|s| s == source) {
                target.push(source.clone());
            }
        }
        if target.len() > 1 {
            target.retain(|s| !s.eq_ignore_ascii_case("'none'"));
        }
    }
    policy.extend(added);
    policy
        .iter()
        .map(|(name, sources)| {
            if sources.is_empty() {
                name.clone()
            } else {
                format!("{name} {}", sources.join(" "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_policy(text: &str) -> Vec<(String, Vec<String>)> {
    text.split(';')
        .filter_map(|part| {
            let mut words = part.split_whitespace();
            let name = words.next()?.to_owned();
            Some((name, words.map(str::to_owned).collect()))
        })
        .collect()
}

/// Add the security headers every response carries.
pub fn apply_security_headers(headers: &mut HeaderMap, csp: &str, hsts: bool) {
    set_default(headers, header::CONTENT_SECURITY_POLICY, csp);
    set_default(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set_default(
        headers,
        header::REFERRER_POLICY,
        "strict-origin-when-cross-origin",
    );
    set_default(
        headers,
        HeaderName::from_static("permissions-policy"),
        "camera=(), microphone=(), geolocation=(), payment=(), usb=(), interest-cohort=()",
    );
    set_default(
        headers,
        HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    );
    if hsts {
        set_default(
            headers,
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=31536000; includeSubDomains",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csp_extra(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.iter().map(|s| (*s).to_owned()).collect()))
            .collect()
    }

    #[test]
    fn csp_without_extras_is_the_strict_default() {
        let csp = content_security_policy(&BTreeMap::new());
        assert_eq!(
            csp,
            "default-src 'self'; img-src 'self' data:; script-src 'self'; style-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'"
        );
    }

    #[test]
    fn csp_extras_are_unioned_once_per_directive() {
        let csp = content_security_policy(&csp_extra(&[
            ("script-src", &["'self'", "https://stats.example"]),
            ("img-src", &["https://img.example"]),
            ("object-src", &["https://obj.example"]),
            ("font-src", &["https://fonts.example"]),
            ("connect-src", &["https://stats.example"]),
        ]));
        assert_eq!(
            csp,
            "default-src 'self'; img-src 'self' data: https://img.example; \
             script-src 'self' https://stats.example; style-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'self'; \
             object-src https://obj.example; connect-src https://stats.example; \
             font-src https://fonts.example"
        );
        // Deterministic: the same input always gives the same header.
        assert_eq!(
            csp,
            content_security_policy(&csp_extra(&[
                ("font-src", &["https://fonts.example"]),
                ("connect-src", &["https://stats.example"]),
                ("object-src", &["https://obj.example"]),
                ("img-src", &["https://img.example"]),
                ("script-src", &["https://stats.example", "'self'"]),
            ]))
        );
    }

    #[test]
    fn csp_extras_can_add_valueless_directives() {
        let csp = content_security_policy(&csp_extra(&[("upgrade-insecure-requests", &[])]));
        assert!(csp.ends_with("; upgrade-insecure-requests"), "{csp}");
    }

    fn cidr(text: &str) -> Cidr {
        text.parse().unwrap()
    }

    fn headers(xff: &[&str]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for value in xff {
            map.append("x-forwarded-for", HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn forwarded_for_is_only_believed_from_trusted_peers() {
        let trusted = [cidr("10.0.0.0/8")];
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        let stranger: IpAddr = "203.0.113.9".parse().unwrap();
        let h = headers(&["198.51.100.7, 10.0.0.5"]);
        assert_eq!(client_ip(stranger, &h, &trusted), stranger);
        assert_eq!(
            client_ip(peer, &h, &trusted),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );
        // A forged left-most entry does not win over the right-most untrusted one.
        let h = headers(&["1.2.3.4", "198.51.100.7, 10.0.0.5"]);
        assert_eq!(
            client_ip(peer, &h, &trusted),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(client_ip(peer, &headers(&[]), &trusted), peer);
        assert_eq!(client_ip(peer, &headers(&["junk"]), &trusted), peer);
        assert_eq!(
            client_ip(peer, &headers(&["10.0.0.3"]), &trusted),
            "10.0.0.3".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn buckets_allow_a_burst_then_refill() {
        let limiter = RateLimiter::new(60, 2);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let start = Instant::now();
        for _ in 0..3 {
            assert!(limiter.check_at(ip, start).is_ok());
        }
        let wait = limiter.check_at(ip, start).unwrap_err();
        assert_eq!(wait, Duration::from_secs(1));
        assert!(limiter.check_at(ip, start + Duration::from_secs(1)).is_ok());
        assert!(
            limiter
                .check_at(ip, start + Duration::from_secs(1))
                .is_err()
        );
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(limiter.check_at(other, start).is_ok());
        assert!(RateLimiter::new(0, 0).check(ip).is_ok());
    }

    #[test]
    fn ipv6_visitors_share_a_bucket_per_network() {
        let limiter = RateLimiter::new(60, 0);
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        let now = Instant::now();
        assert!(limiter.check_at(a, now).is_ok());
        assert!(limiter.check_at(b, now).is_err());
        assert!(limiter.check_at(c, now).is_ok());
    }

    #[test]
    fn memory_stays_bounded_and_idle_buckets_are_evicted() {
        let limiter = RateLimiter::with_limit(60, 0, 4);
        let now = Instant::now();
        for n in 0..2_000u32 {
            let ip = IpAddr::from([10, (n >> 8) as u8, n as u8, 1]);
            let _ = limiter.check_at(ip, now);
            assert!(limiter.len() <= 4 * SHARDS);
        }
    }

    #[test]
    fn bots_are_recognized() {
        assert!(is_bot(None));
        assert!(is_bot(Some("")));
        assert!(is_bot(Some("Mozilla/5.0 (compatible; Googlebot/2.1)")));
        assert!(is_bot(Some("curl/8.1")));
        assert!(!is_bot(Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Safari/605.1.15"
        )));
    }

    #[test]
    fn hosts_are_normalized() {
        assert_eq!(host_name("Example.COM:8787"), "example.com");
        assert_eq!(host_name("[::1]:80"), "::1");
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("example.com"));
    }
}
