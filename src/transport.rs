//! Bounded fetches, with separate listing and original-media clients.

use std::{io::Read, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, header::RETRY_AFTER};
use url::Url;

use crate::{
    Challenge, Config,
    config::ProxyScope,
    discovery::{is_challenge, is_http, is_yandex},
    net::{ClientPool, Failure, Session},
};

pub(super) const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_CHALLENGE_RETRIES: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestKind {
    Listing,
    Original,
}

impl RequestKind {
    fn allows(self, url: &Url) -> bool {
        match self {
            Self::Listing => is_yandex(url),
            Self::Original => is_http(url),
        }
    }
}

pub(super) struct Response {
    pub(super) url: Url,
    pub(super) status: StatusCode,
    pub(super) retry_after: Option<String>,
    pub(super) body: Vec<u8>,
}

impl Response {
    pub(super) fn check(&self) -> Result<()> {
        if self.status == StatusCode::TOO_MANY_REQUESTS {
            let hint = self
                .retry_after
                .as_deref()
                .map(|value| format!(" (Retry-After: {value})"))
                .unwrap_or_default();
            bail!("HTTP 429 rate limit{hint}; completed work was preserved");
        }
        ensure!(self.status.is_success(), "HTTP {}", self.status);
        Ok(())
    }
}

pub(super) trait Transport {
    fn get(&mut self, url: &Url, max: usize, kind: RequestKind) -> Result<Response>;

    /// Upload an image to a Yandex page as a `multipart/form-data` field named
    /// `upfile`, the way the site's "search by image" form does.
    fn post_image(&mut self, url: &Url, image: &[u8], mime: &str) -> Result<Response> {
        let _ = (url, image, mime);
        bail!("image uploads need a live connection")
    }

    fn is_saved(&self) -> bool {
        false
    }
}

pub(super) struct SavedListing<T> {
    pub(super) html: Option<Vec<u8>>,
    pub(super) media: T,
}

impl<T: Transport> Transport for SavedListing<T> {
    fn get(&mut self, url: &Url, max: usize, kind: RequestKind) -> Result<Response> {
        if kind == RequestKind::Original {
            return self.media.get(url, max, kind);
        }
        let body = self
            .html
            .take()
            .context("only one saved results page can be imported per run")?;
        Ok(Response {
            url: url.clone(),
            status: StatusCode::OK,
            retry_after: None,
            body,
        })
    }

    fn is_saved(&self) -> bool {
        true
    }
}

pub(super) fn request(
    transport: &mut impl Transport,
    url: &Url,
    max: usize,
    kind: RequestKind,
    can_import_results: bool,
    retry: &mut impl FnMut(&Challenge) -> bool,
) -> Result<Response> {
    let mut retries = 0;
    loop {
        let response = transport.get(url, max, kind)?;
        let html = if kind == RequestKind::Listing {
            String::from_utf8_lossy(&response.body)
        } else {
            "".into()
        };
        if !is_challenge(&response.url, &html) {
            return Ok(response);
        }
        let challenge = Challenge {
            url: response.url,
            can_import_results,
        };
        if retries == MAX_CHALLENGE_RETRIES || !retry(&challenge) {
            return Err(challenge.into());
        }
        retries += 1;
    }
}

/// The live transport: every request goes through the shared [`ClientPool`]
/// (proxy pool, address guard, pacing). One `Http` is one job: it keeps its
/// proxy assignment and its Yandex cookies.
pub(super) struct Http {
    pool: Arc<ClientPool>,
    session: Session,
}

impl Http {
    pub(super) fn new(config: &Config) -> Result<Self> {
        Self::with_pool(ClientPool::shared(config)?)
    }

    pub(super) fn with_pool(pool: Arc<ClientPool>) -> Result<Self> {
        Ok(Self {
            session: pool.session(),
            pool,
        })
    }

    /// What a response says about the egress that served it.
    fn judge(kind: RequestKind, response: &Response) -> Option<Failure> {
        match response.status {
            StatusCode::TOO_MANY_REQUESTS => return Some(Failure::RateLimited),
            StatusCode::PROXY_AUTHENTICATION_REQUIRED => return Some(Failure::Auth),
            _ => {}
        }
        (kind == RequestKind::Listing
            && is_challenge(&response.url, &String::from_utf8_lossy(&response.body)))
        .then_some(Failure::Challenge)
    }
}

impl Transport for Http {
    fn post_image(&mut self, url: &Url, image: &[u8], mime: &str) -> Result<Response> {
        ensure!(is_yandex(url), "unsupported upload URL");
        let (content_type, body) = multipart_image(image, mime);
        self.pool
            .fetch(
                ProxyScope::Listing,
                Some(&self.session),
                url,
                &|client| {
                    client
                        .post(url.clone())
                        .header(reqwest::header::CONTENT_TYPE, content_type.clone())
                        .body(body.clone())
                },
                &|response| bounded_response(response, MAX_PAGE_BYTES, true),
                &|response| Self::judge(RequestKind::Listing, response),
            )
            .context("upload failed")
    }

    fn get(&mut self, url: &Url, max: usize, kind: RequestKind) -> Result<Response> {
        ensure!(kind.allows(url), "unsupported request URL");
        let scope = match kind {
            RequestKind::Listing => ProxyScope::Listing,
            RequestKind::Original => ProxyScope::Original,
        };
        self.pool.fetch(
            scope,
            Some(&self.session),
            url,
            &|client| client.get(url.clone()),
            &|response| {
                // A challenge page or a failed original has no body worth reading.
                let read_body = match kind {
                    RequestKind::Listing => !is_challenge(response.url(), ""),
                    RequestKind::Original => response.status().is_success(),
                };
                bounded_response(response, max, read_body)
            },
            &|response| Self::judge(kind, response),
        )
    }
}

/// Keep what the caller needs from a response: read at most `max` body bytes,
/// unless the body is not wanted or the response is a rate limit.
fn bounded_response(
    response: reqwest::blocking::Response,
    max: usize,
    read_body: bool,
) -> Result<Response> {
    let status = response.status();
    let url = response.url().clone();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut body = Vec::new();
    if read_body && status != StatusCode::TOO_MANY_REQUESTS {
        ensure!(
            response
                .content_length()
                .is_none_or(|len| len <= max as u64),
            "response exceeds {max} bytes"
        );
        response.take(max as u64 + 1).read_to_end(&mut body)?;
        ensure!(body.len() <= max, "response exceeds {max} bytes");
    }
    Ok(Response {
        url,
        status,
        retry_after,
        body,
    })
}

/// A one-field multipart body. The boundary is derived from the image, so it
/// cannot occur inside it by accident in practice; a collision is rechecked.
fn multipart_image(image: &[u8], mime: &str) -> (String, Vec<u8>) {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(image);
    let mut boundary: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
    while image
        .windows(boundary.len())
        .any(|w| w == boundary.as_bytes())
    {
        boundary.push('x');
    }
    let extension = mime.strip_prefix("image/").unwrap_or("jpg");
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"upfile\"; filename=\"image.{extension}\"\r\nContent-Type: {mime}\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(image);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    /// A local forward proxy: answers each request line with `reply(line)`.
    fn proxy(reply: fn(&str) -> String) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(reply(&request_line).as_bytes());
            }
        });
        (addr, hits)
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn captcha_redirect(_: &str) -> String {
        "HTTP/1.1 302 Found\r\nLocation: http://yandex.com/showcaptcha?x=1\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
            .into()
    }

    fn listing_or_captcha(line: &str) -> String {
        if line.contains("/showcaptcha") {
            ok("")
        } else {
            captcha_redirect(line)
        }
    }

    fn results(_: &str) -> String {
        ok("<html>results</html>")
    }

    fn two_proxy_config(
        rotate: bool,
        first: &std::net::SocketAddr,
        second: &std::net::SocketAddr,
    ) -> Config {
        let mut config = Config::default();
        config.archive.request_delay_ms = 0;
        config.proxy.rotate_on_challenge = rotate;
        config.proxy.servers = [first, second]
            .iter()
            .map(|addr| crate::config::ProxyServer {
                url: format!("http://user:secret@{addr}"),
                ..Default::default()
            })
            .collect();
        config
    }

    #[test]
    fn a_challenge_moves_the_listing_to_the_next_proxy() {
        let (flagged, flagged_hits) = proxy(listing_or_captcha);
        let (clean, clean_hits) = proxy(results);
        let config = two_proxy_config(true, &flagged, &clean);
        let pool = ClientPool::new(&config).unwrap();
        let mut http = Http::with_pool(pool.clone()).unwrap();
        let url = Url::parse("http://yandex.com/images/search?text=fox").unwrap();
        let response = http
            .get(&url, MAX_PAGE_BYTES, RequestKind::Listing)
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&response.body),
            "<html>results</html>"
        );
        assert!(!is_challenge(&response.url, ""));
        assert!(flagged_hits.load(Ordering::SeqCst) >= 1);
        assert_eq!(clean_hits.load(Ordering::SeqCst), 1);
        let stats = pool.stats();
        assert_eq!(stats[1].failures, 1);
        assert_eq!(stats[1].last_failure, Some("challenge"));
        assert!(stats[1].cooling_until.is_some(), "the flagged proxy rests");
        assert_eq!((stats[2].requests, stats[2].failures), (1, 0));
    }

    #[test]
    fn without_rotation_or_another_proxy_the_challenge_is_returned() {
        let (flagged, _) = proxy(listing_or_captcha);
        let (clean, clean_hits) = proxy(results);
        let url = Url::parse("http://yandex.com/images/search?text=fox").unwrap();
        // Rotation is off: the pipeline sees the challenge and takes over.
        let pool = ClientPool::new(&two_proxy_config(false, &flagged, &clean)).unwrap();
        let mut http = Http::with_pool(pool).unwrap();
        let response = http
            .get(&url, MAX_PAGE_BYTES, RequestKind::Listing)
            .unwrap();
        assert!(is_challenge(&response.url, ""));
        assert_eq!(clean_hits.load(Ordering::SeqCst), 0);
        // Rotation is on but there is nowhere to go (no direct fallback).
        let mut config = two_proxy_config(true, &flagged, &flagged);
        config.proxy.fallback_direct = false;
        config.proxy.servers.truncate(1);
        let pool = ClientPool::new(&config).unwrap();
        let mut http = Http::with_pool(pool).unwrap();
        let response = http
            .get(&url, MAX_PAGE_BYTES, RequestKind::Listing)
            .unwrap();
        assert!(is_challenge(&response.url, ""));
        // The next request finds the only proxy resting.
        let error = http
            .get(&url, MAX_PAGE_BYTES, RequestKind::Listing)
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("no healthy proxy"),
            "{error:#}"
        );
    }

    #[test]
    fn multipart_body_wraps_the_image_in_one_upfile_field() {
        let (content_type, body) = multipart_image(b"\x89PNG data", "image/png");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(&format!("--{boundary}\r\n")));
        assert!(text.contains(
            "name=\"upfile\"; filename=\"image.png\"\r\nContent-Type: image/png\r\n\r\n"
        ));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        assert!(body.windows(9).any(|w| w == b"\x89PNG data"));
    }
}
