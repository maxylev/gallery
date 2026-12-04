//! The SSRF guard: which addresses and URLs an outbound request may reach.
//!
//! Three layers work together. [`check_url`] validates a URL before a request
//! and at every redirect hop (scheme, credentials, port and literal IP
//! hosts). [`GuardResolver`] filters DNS answers for direct connections, so a
//! name that points at the local network is refused. Literal IP hosts never
//! reach the resolver, which is why [`check_url`] looks at them itself.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
};

use anyhow::{Result, bail};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

/// Whether `ip` is a public unicast address that a collected URL may reach.
///
/// IPv6 addresses that embed an IPv4 address (IPv4-mapped, 6to4 and the NAT64
/// well-known prefix) are judged by the embedded address.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0                                    // 0.0.0.0/8 "this network", unspecified
        || a == 10                              // private
        || (a == 100 && (64..=127).contains(&b)) // 100.64/10 carrier-grade NAT
        || a == 127                             // loopback
        || (a == 169 && b == 254)               // link-local, cloud metadata
        || (a == 172 && (16..=31).contains(&b)) // private
        || (a == 192 && b == 0 && c == 0)       // 192.0.0.0/24 protocol assignments
        || (a == 192 && b == 0 && c == 2)       // documentation
        || (a == 192 && b == 88 && c == 99)     // 6to4 relay anycast
        || (a == 192 && b == 168)               // private
        || (a == 198 && (b == 18 || b == 19))   // 198.18/15 benchmarking
        || (a == 198 && b == 51 && c == 100)   // documentation
        || (a == 203 && b == 0 && c == 113)     // documentation
        || a >= 224) // multicast, reserved, broadcast
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    let embedded = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    // 64:ff9b::/96, the NAT64 well-known prefix.
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0; 4] {
        return is_public_v4(embedded(s[6], s[7]));
    }
    // Only 2000::/3 is global unicast. Everything else is unspecified, loopback,
    // unique-local (fc00::/7), link-local (fe80::/10), site-local, multicast,
    // IPv4-compatible, discard, SRv6 and other special space.
    if s[0] & 0xe000 != 0x2000 {
        return false;
    }
    // 2001::/23 IETF protocol assignments (Teredo, benchmarking 2001:2::/48, ORCHID, ...).
    if s[0] == 0x2001 && s[1] < 0x0200 {
        return false;
    }
    // 2001:db8::/32 documentation.
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return false;
    }
    // 2002::/16 6to4 embeds an IPv4 address.
    if s[0] == 0x2002 {
        return is_public_v4(embedded(s[1], s[2]));
    }
    // 3fff::/20 documentation.
    if s[0] == 0x3fff && s[1] < 0x1000 {
        return false;
    }
    true
}

/// What a request URL must satisfy.
#[derive(Debug, Clone, Copy)]
pub struct UrlPolicy {
    /// Skip the checks of hosts and addresses (never of scheme and credentials).
    pub allow_private: bool,
    /// Only the scheme's default port, as for Yandex.
    pub default_port_only: bool,
}

/// Check a request or redirect target. The error never contains the URL, which
/// can carry tokens in its query.
pub fn check_url(url: &Url, policy: UrlPolicy) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only http and https URLs are allowed");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("URLs with credentials are not allowed");
    }
    let Some(host) = url.host() else {
        bail!("the URL has no host");
    };
    if policy.default_port_only && url.port().is_some() {
        bail!("only the default port is allowed");
    }
    if policy.allow_private {
        return Ok(());
    }
    match host {
        Host::Ipv4(ip) => {
            if !is_public_ip(IpAddr::V4(ip)) {
                bail!("the address is not public");
            }
        }
        Host::Ipv6(ip) => {
            if !is_public_ip(IpAddr::V6(ip)) {
                bail!("the address is not public");
            }
        }
        Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            let local = name == "localhost"
                || ["localhost", "local", "internal", "localdomain", "home.arpa"]
                    .iter()
                    .any(|suffix| name.ends_with(&format!(".{suffix}")));
            if local || name.is_empty() {
                bail!("the host is not public");
            }
        }
    }
    Ok(())
}

/// A DNS resolver that only returns public addresses.
///
/// `exempt` hosts (the configured proxies) resolve normally: a proxy may well
/// be on a private network, and the guard is about where *requests* go.
pub struct GuardResolver {
    exempt: HashSet<String>,
}

impl GuardResolver {
    pub fn new(exempt: impl IntoIterator<Item = String>) -> Self {
        Self {
            exempt: exempt
                .into_iter()
                .map(|host| host.to_ascii_lowercase())
                .collect(),
        }
    }
}

/// Keep the public addresses of a DNS answer; `None` when there is none.
pub(crate) fn filter_answer(addrs: Vec<SocketAddr>) -> Option<Vec<SocketAddr>> {
    let kept: Vec<_> = addrs
        .into_iter()
        .filter(|addr| is_public_ip(addr.ip()))
        .collect();
    (!kept.is_empty()).then_some(kept)
}

impl Resolve for GuardResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let exempt = self.exempt.contains(&host.to_ascii_lowercase());
        Box::pin(async move {
            type BoxError = Box<dyn std::error::Error + Send + Sync>;
            let lookup = tokio::task::spawn_blocking(move || {
                (host.as_str(), 0)
                    .to_socket_addrs()
                    .map(|found| found.collect::<Vec<_>>())
            })
            .await
            .map_err(|error| -> BoxError { Box::new(error) })?;
            let addrs = lookup.map_err(|error| -> BoxError { Box::new(error) })?;
            let addrs = if exempt {
                Some(addrs).filter(|addrs| !addrs.is_empty())
            } else {
                filter_answer(addrs)
            };
            match addrs {
                Some(addrs) => Ok(Box::new(addrs.into_iter()) as Addrs),
                None => Err("the host does not resolve to a public address".into()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn classifies_addresses() {
        let public = [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "198.17.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4001::1",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ];
        for text in public {
            assert!(is_public_ip(ip(text)), "{text} should be public");
        }
        let private = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "10.255.255.255",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::2",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001::1",
            "2001:2::1",
            "2001:db8::1",
            "3fff::1",
            "100::1",
            "5f00::1",
            "::ffff:127.0.0.1",
            "::ffff:10.1.2.3",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::1",
            "2002:c0a8:101::",
        ];
        for text in private {
            assert!(!is_public_ip(ip(text)), "{text} should not be public");
        }
    }

    fn policy(allow_private: bool, default_port_only: bool) -> UrlPolicy {
        UrlPolicy {
            allow_private,
            default_port_only,
        }
    }

    fn check(url: &str, policy: UrlPolicy) -> Result<()> {
        check_url(&Url::parse(url).unwrap(), policy)
    }

    #[test]
    fn urls_are_checked_for_scheme_credentials_and_hosts() {
        let strict = policy(false, false);
        assert!(check("https://example.com/a.png", strict).is_ok());
        assert!(check("http://8.8.8.8:8080/a.png", strict).is_ok());
        assert!(check("http://[2606:4700:4700::1111]/", strict).is_ok());
        for bad in [
            "ftp://example.com/a",
            "file:///etc/passwd",
            "data:text/plain,hi",
            "https://user:pw@example.com/",
            "https://user@example.com/",
            "http://127.0.0.1/",
            "http://localhost/",
            "http://LOCALHOST./",
            "http://app.localhost/",
            "http://printer.local/",
            "http://db.internal/",
            "http://10.1.1.1:8080/",
            "http://169.254.169.254/latest/meta-data",
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fd00::1]/",
            "http://[64:ff9b::7f00:1]/",
            "http://100.64.0.1/",
        ] {
            assert!(check(bad, strict).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_escape_hatch_allows_hosts_but_not_schemes_or_credentials() {
        let open = policy(true, false);
        assert!(check("http://127.0.0.1:9/a", open).is_ok());
        assert!(check("http://localhost/a", open).is_ok());
        assert!(check("ftp://127.0.0.1/", open).is_err());
        assert!(check("http://u:p@127.0.0.1/", open).is_err());
    }

    #[test]
    fn listing_urls_use_default_ports_only() {
        let listing = policy(false, true);
        assert!(check("https://yandex.com/images/search", listing).is_ok());
        assert!(check("https://yandex.com:443/images/search", listing).is_ok());
        assert!(check("https://yandex.com:8443/images/search", listing).is_err());
    }

    #[test]
    fn errors_do_not_echo_the_url() {
        let error = check("http://10.0.0.1/?token=secret", policy(false, false)).unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }

    #[test]
    fn dns_answers_keep_only_public_addresses() {
        let sock = |text: &str| SocketAddr::new(ip(text), 0);
        let kept = filter_answer(vec![sock("10.0.0.1"), sock("8.8.8.8"), sock("::1")]).unwrap();
        assert_eq!(kept, vec![sock("8.8.8.8")]);
        assert!(filter_answer(vec![sock("127.0.0.1"), sock("fd00::1")]).is_none());
        assert!(filter_answer(Vec::new()).is_none());
    }
}
