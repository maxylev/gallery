//! The one validated configuration: a TOML file with environment overrides.
//!
//! Every section and key has a default, so an empty file is a valid
//! configuration. Unknown keys are rejected so that typos do not pass silently.
//! `YANDEX_<SECTION>__<KEY>` environment variables override the file, e.g.
//! `YANDEX_SITE__BASE_URL`, and `YANDEX_DATA_DIR` sets a top-level key. Other
//! `YANDEX_*` variables, such as `YANDEX_CONFIG`, are ignored.

use std::{
    collections::BTreeMap,
    fmt,
    net::IpAddr,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use url::Url;

use crate::{evaluation::EvaluationConfig, media::FileRules};

pub(crate) const DEFAULT_LIMIT: usize = 100;
pub(crate) const DEFAULT_MAX_PAGES: usize = 2;

/// Languages the site ships message catalogs for.
pub const LANGUAGES: [&str; 7] = ["en", "es", "hi", "ar", "ja", "ko", "ru"];

const ENV_PREFIX: &str = "YANDEX_";
/// The sections of the configuration; `YANDEX_<SECTION>__<KEY>` reaches into them.
const SECTIONS: [&str; 9] = [
    "archive",
    "server",
    "site",
    "proxy",
    "llm",
    "enrich",
    "evaluation",
    "views",
    "collect",
];
/// Keys of the top level that hold a plain value; `YANDEX_<KEY>` sets them.
const TOP_LEVEL_KEYS: [&str; 1] = ["data_dir"];

/// Policy for images that fail local rules or evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    /// Keep the image in the gallery's review queue.
    #[default]
    Review,
    /// Remember the URL without keeping the image.
    Discard,
}

/// Search filters sent to Yandex; these are not download rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchFilters {
    pub orientation: Option<String>,
    pub kind: Option<String>,
    pub color: Option<String>,
    pub size: Option<String>,
    pub format: Option<String>,
}

impl SearchFilters {
    pub(crate) fn query(&self) -> BTreeMap<String, String> {
        [
            ("iorient", &self.orientation),
            ("type", &self.kind),
            ("icolor", &self.color),
            ("isize", &self.size),
            ("itype", &self.format),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key.into(), value.clone()?)))
        .collect()
    }
}

/// The complete configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Holds the database, `media/` and `thumbs/`.
    pub data_dir: PathBuf,
    pub archive: ArchiveConfig,
    pub server: ServerConfig,
    pub site: SiteConfig,
    pub proxy: ProxyConfig,
    pub llm: LlmConfig,
    pub enrich: EnrichConfig,
    /// Image evaluation during collection; absent means disabled. It uses `[llm]`.
    pub evaluation: Option<EvaluationConfig>,
    pub views: ViewsConfig,
    pub collect: CollectConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            archive: ArchiveConfig::default(),
            server: ServerConfig::default(),
            site: SiteConfig::default(),
            proxy: ProxyConfig::default(),
            llm: LlmConfig::default(),
            enrich: EnrichConfig::default(),
            evaluation: None,
            views: ViewsConfig::default(),
            collect: CollectConfig::default(),
        }
    }
}

/// How images are collected from Yandex and which ones are kept.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArchiveConfig {
    /// The folder archive written by `gallery "query"` (images, `index.json`
    /// and the offline gallery). Distinct from the site's `data_dir`.
    pub output: PathBuf,
    /// Also build the self-contained offline gallery (`index.html`) in `output`.
    pub offline: bool,
    pub domain: String,
    /// Distinct new original URLs attempted per run.
    pub limit: usize,
    pub max_pages: usize,
    pub max_image_mib: usize,
    /// Largest accepted picture, in decoded pixels.
    pub max_pixels: u64,
    pub timeout_secs: u64,
    pub request_delay_ms: u64,
    /// Allow originals on loopback, private and other non-public addresses.
    /// Off by default so that a collected URL cannot reach the local network.
    pub allow_private_networks: bool,
    /// Re-encode still JPEG and PNG originals to drop metadata and trailing data.
    pub reencode: bool,
    pub nonconforming: Rejection,
    pub evaluation_rejected: Rejection,
    pub evaluation_failed: Rejection,
    pub search: SearchFilters,
    pub files: FileRules,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            output: PathBuf::from("yandex-archive"),
            offline: false,
            domain: "yandex.com".into(),
            limit: DEFAULT_LIMIT,
            max_pages: DEFAULT_MAX_PAGES,
            max_image_mib: 64,
            max_pixels: 100_000_000,
            timeout_secs: 30,
            request_delay_ms: 500,
            allow_private_networks: false,
            reencode: false,
            nonconforming: Rejection::Review,
            evaluation_rejected: Rejection::Review,
            evaluation_failed: Rejection::Review,
            search: SearchFilters::default(),
            files: FileRules::default(),
        }
    }
}

impl ArchiveConfig {
    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }

    /// The largest original or uploaded picture accepted, in bytes.
    pub(crate) fn max_image_bytes(&self) -> usize {
        self.max_image_mib * 1024 * 1024
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.output.as_os_str().is_empty(),
            "archive.output must not be empty"
        );
        ensure!(
            crate::SUPPORTED_DOMAINS.contains(&self.domain.trim()),
            "archive.domain must be one of {}",
            crate::SUPPORTED_DOMAINS.join(", ")
        );
        ensure!(
            (1..=100_000).contains(&self.limit),
            "archive.limit must be 1–100000"
        );
        ensure!(
            (1..=1_000).contains(&self.max_pages),
            "archive.max_pages must be 1–1000"
        );
        ensure!(
            (1..=128).contains(&self.max_image_mib),
            "archive.max_image_mib must be 1–128"
        );
        ensure!(
            (1_000..=500_000_000).contains(&self.max_pixels),
            "archive.max_pixels must be 1000–500000000"
        );
        ensure!(
            (1..=300).contains(&self.timeout_secs),
            "archive.timeout_secs must be 1–300"
        );
        ensure!(
            self.request_delay_ms <= 60_000,
            "archive.request_delay_ms must be 0–60000"
        );
        for (name, min, max) in [
            ("width", self.files.min_width, self.files.max_width),
            ("height", self.files.min_height, self.files.max_height),
        ] {
            ensure!(
                min != Some(0) && max != Some(0) && !min.zip(max).is_some_and(|(a, b)| a > b),
                "archive.files: invalid {name} bounds"
            );
        }
        Ok(())
    }
}

/// An IP network such as `10.0.0.0/8` or `2001:db8::/32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Whether `ip` is inside this network. IPv4 and IPv6 never match each other.
    pub fn contains(&self, ip: IpAddr) -> bool {
        fn masked(bits: u128, width: u32, prefix: u8) -> u128 {
            match u32::from(prefix) {
                0 => 0,
                p => bits >> (width - p),
            }
        }
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                masked(u32::from(net).into(), 32, self.prefix)
                    == masked(u32::from(ip).into(), 32, self.prefix)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                masked(net.into(), 128, self.prefix) == masked(ip.into(), 128, self.prefix)
            }
            _ => false,
        }
    }
}

impl FromStr for Cidr {
    type Err = anyhow::Error;

    /// A bare address is a single-host network.
    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };
        let addr: IpAddr = addr
            .parse()
            .with_context(|| format!("invalid network address in {text:?}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= max)
                .with_context(|| format!("invalid prefix length in {text:?}"))?,
            None => max,
        };
        Ok(Self { addr, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// The public web server.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: IpAddr,
    pub port: u16,
    /// Proxies (as CIDR networks) whose `X-Forwarded-For` header is believed.
    pub trusted_proxies: Vec<String>,
    /// The secret URL path that leads to the staff login, e.g. `/staff-4f9a`.
    pub admin_path: String,
    pub request_timeout_secs: u64,
    pub max_connections: usize,
    pub rate_limit: RateLimitConfig,
    pub cache: CacheConfig,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::from([127, 0, 0, 1]),
            port: 8787,
            trusted_proxies: Vec::new(),
            admin_path: "/admin".into(),
            request_timeout_secs: 30,
            max_connections: 1024,
            rate_limit: RateLimitConfig::default(),
            cache: CacheConfig::default(),
        }
    }
}

/// Reserved first path segments that the admin path cannot shadow.
const RESERVED_PATHS: [&str; 17] = [
    "g",
    "api",
    "media",
    "thumbs",
    "static",
    "search",
    "galleries",
    "images",
    "tags",
    "v",
    "robots.txt",
    "sitemap.xml",
    "sitemaps",
    "favicon.ico",
    "healthz",
    "lang",
    "manifest.webmanifest",
];

impl ServerConfig {
    /// The parsed `trusted_proxies`.
    pub fn trusted_networks(&self) -> Result<Vec<Cidr>> {
        self.trusted_proxies
            .iter()
            .map(|text| text.parse())
            .collect()
    }

    fn validate(&self) -> Result<()> {
        self.trusted_networks().context("server.trusted_proxies")?;
        let path = &self.admin_path;
        let segments: Vec<&str> = path.strip_prefix('/').unwrap_or("").split('/').collect();
        ensure!(
            path.starts_with('/')
                && segments.iter().all(|s| !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))),
            "server.admin_path must look like /name or /a/b, using letters, digits, - and _"
        );
        ensure!(
            !RESERVED_PATHS.contains(&segments[0]) && !LANGUAGES.contains(&segments[0]),
            "server.admin_path must not start with a path the site already uses"
        );
        ensure!(
            (1..=600).contains(&self.request_timeout_secs),
            "server.request_timeout_secs must be 1–600"
        );
        ensure!(
            (1..=1_000_000).contains(&self.max_connections),
            "server.max_connections must be 1–1000000"
        );
        self.rate_limit.validate()?;
        self.cache.validate()
    }
}

/// Per-IP token buckets; `0` disables a limit.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimitConfig {
    pub pages_per_minute: u32,
    pub api_per_minute: u32,
    pub beacon_per_minute: u32,
    pub login_per_minute: u32,
    /// Extra requests allowed in a burst on top of the per-minute rate.
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            pages_per_minute: 240,
            api_per_minute: 120,
            beacon_per_minute: 60,
            login_per_minute: 10,
            burst: 20,
        }
    }
}

impl RateLimitConfig {
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("pages_per_minute", self.pages_per_minute),
            ("api_per_minute", self.api_per_minute),
            ("beacon_per_minute", self.beacon_per_minute),
            ("login_per_minute", self.login_per_minute),
            ("burst", self.burst),
        ] {
            ensure!(
                value <= 1_000_000,
                "server.rate_limit.{name} must be 0–1000000"
            );
        }
        Ok(())
    }
}

/// The in-memory response cache.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub max_entries: u64,
    /// `max-age` of public HTML responses, in seconds.
    pub html_max_age_secs: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 10_000,
            html_max_age_secs: 60,
        }
    }
}

impl CacheConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.max_entries <= 100_000_000,
            "server.cache.max_entries must be 0–100000000"
        );
        ensure!(
            self.html_max_age_secs <= 86_400,
            "server.cache.html_max_age_secs must be 0–86400"
        );
        Ok(())
    }
}

/// Branding and presentation of the public site.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SiteConfig {
    pub name: String,
    /// The home page title; the name when absent.
    pub title: Option<String>,
    pub tagline: String,
    pub description: String,
    /// The public origin, used for canonical URLs and sitemaps.
    pub base_url: String,
    pub default_language: String,
    pub languages: Vec<String>,
    /// Overrides templates, static files and locale strings.
    pub theme_dir: Option<PathBuf>,
    /// A CSS file in `theme_dir` loaded after the default styles.
    pub custom_css: Option<String>,
    pub logo: Option<String>,
    pub favicon: Option<String>,
    pub og_image: Option<String>,
    /// The site's Twitter/X handle, with or without `@`.
    pub twitter: Option<String>,
    /// Trusted HTML added to every page's `<head>`.
    pub head_html: Option<String>,
    /// Trusted HTML added to every page's footer.
    pub footer_html: Option<String>,
    pub accent_color: String,
    /// CSS custom properties (name without `--`) overriding the theme colors.
    pub colors: BTreeMap<String, String>,
    pub items_per_page: u32,
    /// Extra Content-Security-Policy sources per directive (`[site.csp]`, for
    /// example `script-src = ["https://stats.example"]`), merged into the strict
    /// default: sources are added to the directive's own list, and a directive
    /// the default does not have is added. Operator-trusted.
    pub csp: BTreeMap<String, Vec<String>>,
    /// Extra lines appended to `robots.txt`.
    pub robots_extra: Vec<String>,
    /// The deepest page number a listing serves; deeper pages are 404.
    pub max_page_depth: u32,
}

impl Default for SiteConfig {
    fn default() -> Self {
        Self {
            name: "Image Archive".into(),
            title: None,
            tagline: String::new(),
            description: String::new(),
            base_url: "http://localhost:8787".into(),
            default_language: "en".into(),
            languages: LANGUAGES.map(String::from).to_vec(),
            theme_dir: None,
            custom_css: None,
            logo: None,
            favicon: None,
            og_image: None,
            twitter: None,
            head_html: None,
            footer_html: None,
            accent_color: "#d4380d".into(),
            colors: BTreeMap::new(),
            items_per_page: 48,
            csp: BTreeMap::new(),
            robots_extra: Vec::new(),
            max_page_depth: 1_000,
        }
    }
}

impl SiteConfig {
    /// The base URL without a trailing slash.
    pub fn origin(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty() && self.name.chars().count() <= 100,
            "site.name must be 1–100 characters"
        );
        let url = Url::parse(&self.base_url).context("site.base_url must be an absolute URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty(),
            "site.base_url must be an http(s) URL without credentials, query or fragment"
        );
        ensure!(
            !self.languages.is_empty()
                && self
                    .languages
                    .iter()
                    .all(|l| LANGUAGES.contains(&l.as_str())),
            "site.languages must be a non-empty subset of {}",
            LANGUAGES.join(", ")
        );
        ensure!(
            self.languages.contains(&self.default_language),
            "site.default_language must be listed in site.languages"
        );
        ensure!(
            is_hex_color(&self.accent_color),
            "site.accent_color must be a #rgb or #rrggbb color"
        );
        for (name, value) in &self.colors {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "site.colors: {name:?} is not a valid variable name (use lowercase letters, digits and -)"
            );
            ensure!(
                !value.is_empty()
                    && value.len() <= 100
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" #%.,()-/".contains(&b)),
                "site.colors.{name}: unsupported characters in the color value"
            );
        }
        ensure!(
            (1..=200).contains(&self.items_per_page),
            "site.items_per_page must be 1–200"
        );
        ensure!(
            (1..=10_000).contains(&self.max_page_depth),
            "site.max_page_depth must be 1–10000"
        );
        for (directive, sources) in &self.csp {
            ensure!(
                !directive.is_empty()
                    && directive
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'-'),
                "site.csp: {directive:?} is not a valid directive name (use lowercase letters and -)"
            );
            for source in sources {
                ensure!(
                    !source.is_empty()
                        && source
                            .bytes()
                            .all(|b| b.is_ascii_graphic() && b != b';' && b != b','),
                    "site.csp.{directive}: {source:?} is not a valid source (no spaces, `;`, `,` or control characters)"
                );
                ensure!(
                    !source.eq_ignore_ascii_case("'none'"),
                    "site.csp.{directive}: 'none' cannot be added; the table only adds sources"
                );
            }
        }
        ensure!(
            self.robots_extra
                .iter()
                .all(|line| !line.chars().any(char::is_control)),
            "site.robots_extra must not contain control characters"
        );
        Ok(())
    }
}

fn is_hex_color(text: &str) -> bool {
    text.strip_prefix('#')
        .is_some_and(|hex| matches!(hex.len(), 3 | 6) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// How requests are spread over the configured proxy servers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyStrategy {
    #[default]
    RoundRobin,
    Random,
    /// One proxy per job, so Yandex cookies and CAPTCHA state stay on one IP.
    Sticky,
}

/// What a proxy server may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyScope {
    Listing,
    Original,
    Llm,
}

/// Outbound proxy pool.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    pub strategy: ProxyStrategy,
    /// First back-off after a proxy fails.
    pub cooldown_secs: u64,
    pub max_cooldown_secs: u64,
    /// Connect directly when no healthy proxy is left.
    pub fallback_direct: bool,
    /// On a Yandex CAPTCHA, move the search to another proxy (with new
    /// cookies) before pausing for a manual verification.
    pub rotate_on_challenge: bool,
    /// Consecutive failures before a proxy starts to rest. A CAPTCHA or a
    /// proxy authentication error rests it at once.
    pub failure_threshold: u32,
    pub servers: Vec<ProxyServer>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            strategy: ProxyStrategy::default(),
            cooldown_secs: 30,
            max_cooldown_secs: 900,
            fallback_direct: true,
            rotate_on_challenge: true,
            failure_threshold: 3,
            servers: Vec::new(),
        }
    }
}

/// One `[[proxy.servers]]` entry.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyServer {
    /// `http://`, `https://`, `socks5://` or `socks5h://`, optionally with credentials.
    pub url: String,
    pub weight: u32,
    pub scopes: Vec<ProxyScope>,
    pub max_concurrent: u32,
}

impl fmt::Debug for ProxyServer {
    /// The URL may carry credentials, so only its redacted form is shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyServer")
            .field("url", &crate::net::redact_url_text(&self.url))
            .field("weight", &self.weight)
            .field("scopes", &self.scopes)
            .field("max_concurrent", &self.max_concurrent)
            .finish()
    }
}

impl Default for ProxyServer {
    fn default() -> Self {
        Self {
            url: String::new(),
            weight: 1,
            scopes: vec![ProxyScope::Listing, ProxyScope::Original],
            max_concurrent: 4,
        }
    }
}

impl ProxyConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=86_400).contains(&self.cooldown_secs)
                && self.cooldown_secs <= self.max_cooldown_secs
                && self.max_cooldown_secs <= 86_400,
            "proxy.cooldown_secs must be 1–86400 and at most proxy.max_cooldown_secs (≤ 86400)"
        );
        ensure!(
            (1..=100).contains(&self.failure_threshold),
            "proxy.failure_threshold must be 1–100"
        );
        for (index, server) in self.servers.iter().enumerate() {
            let url = Url::parse(&server.url)
                .with_context(|| format!("proxy.servers[{index}].url is not a valid URL"))?;
            ensure!(
                matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                    && url.has_host()
                    && matches!(url.path(), "" | "/")
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "proxy.servers[{index}].url must be an http, https, socks5 or socks5h URL \
                 without a path"
            );
            ensure!(
                (1..=1_000).contains(&server.weight),
                "proxy.servers[{index}].weight must be 1–1000"
            );
            ensure!(
                (1..=1_000).contains(&server.max_concurrent),
                "proxy.servers[{index}].max_concurrent must be 1–1000"
            );
            ensure!(
                !server.scopes.is_empty(),
                "proxy.servers[{index}].scopes must not be empty"
            );
        }
        Ok(())
    }
}

/// An OpenAI-compatible Chat Completions endpoint, shared by evaluation and enrichment.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Defaults to `OPENAI_BASE_URL`, then `https://api.openai.com/v1`.
    pub base_url: Option<String>,
    /// The environment variable that holds the API key. The key is never stored in the file.
    pub api_key_env: String,
    pub model: String,
    pub timeout_secs: u64,
    pub max_concurrency: usize,
    pub requests_per_minute: u32,
    /// Send requests through the `llm`-scoped proxies.
    pub use_proxy: bool,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            api_key_env: "OPENAI_API_KEY".into(),
            model: "gpt-4.1-mini".into(),
            timeout_secs: 60,
            max_concurrency: 2,
            requests_per_minute: 60,
            use_proxy: false,
        }
    }
}

impl LlmConfig {
    /// The effective endpoint base, without a trailing slash.
    pub fn resolved_base_url(&self) -> String {
        let configured = self.base_url.clone();
        let url = configured
            .or_else(|| std::env::var("OPENAI_BASE_URL").ok())
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        url.trim().trim_end_matches('/').to_owned()
    }

    fn validate(&self) -> Result<()> {
        if let Some(base) = &self.base_url {
            let url = Url::parse(base).context("llm.base_url must be an absolute URL")?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.has_host(),
                "llm.base_url must be an http(s) URL"
            );
        }
        ensure!(
            !self.api_key_env.trim().is_empty()
                && self
                    .api_key_env
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "llm.api_key_env must be an environment variable name"
        );
        ensure!(!self.model.trim().is_empty(), "llm.model must not be blank");
        ensure!(
            (1..=600).contains(&self.timeout_secs),
            "llm.timeout_secs must be 1–600"
        );
        ensure!(
            (1..=64).contains(&self.max_concurrency),
            "llm.max_concurrency must be 1–64"
        );
        ensure!(
            (1..=100_000).contains(&self.requests_per_minute),
            "llm.requests_per_minute must be 1–100000"
        );
        Ok(())
    }
}

/// Which image the model sees during enrichment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrichSend {
    #[default]
    Thumbnail,
    Original,
}

/// AI-generated titles, alt texts, descriptions and tags.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnrichConfig {
    pub enabled: bool,
    /// Enqueue enrichment when an image is added.
    pub auto: bool,
    /// Content language; `site.default_language` when absent.
    pub language: Option<String>,
    pub max_tags: usize,
    /// Replaces the built-in instructions. Placeholders: `{language}`,
    /// `{max_tags}`, `{context}`.
    pub prompt: Option<String>,
    pub send: EnrichSend,
    /// The longest side of the picture sent as a thumbnail, in pixels.
    pub image_max_px: u32,
}

impl Default for EnrichConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto: false,
            language: None,
            max_tags: 8,
            prompt: None,
            send: EnrichSend::default(),
            image_max_px: 1024,
        }
    }
}

impl EnrichConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=30).contains(&self.max_tags),
            "enrich.max_tags must be 1–30"
        );
        ensure!(
            (128..=4096).contains(&self.image_max_px),
            "enrich.image_max_px must be 128–4096"
        );
        if let Some(language) = &self.language {
            ensure!(
                LANGUAGES.contains(&language.as_str()),
                "enrich.language must be one of {}",
                LANGUAGES.join(", ")
            );
        }
        if let Some(prompt) = &self.prompt {
            ensure!(
                !prompt.trim().is_empty() && prompt.len() <= 8_000,
                "enrich.prompt must be 1–8000 bytes"
            );
        }
        Ok(())
    }
}

/// View counting.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ViewsConfig {
    pub flush_interval_secs: u64,
    /// Daily buckets older than this are deleted.
    pub retention_days: u32,
    /// A visitor's repeated views of one page inside this window count once.
    pub dedupe_window_secs: u64,
}

impl Default for ViewsConfig {
    fn default() -> Self {
        Self {
            flush_interval_secs: 30,
            retention_days: 90,
            dedupe_window_secs: 1_800,
        }
    }
}

impl ViewsConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=3_600).contains(&self.flush_interval_secs),
            "views.flush_interval_secs must be 1–3600"
        );
        ensure!(
            (7..=3_650).contains(&self.retention_days),
            "views.retention_days must be 7–3650 (trending needs seven days)"
        );
        ensure!(
            self.dedupe_window_secs <= 86_400,
            "views.dedupe_window_secs must be 0–86400"
        );
        Ok(())
    }
}

/// Background collection jobs.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CollectConfig {
    pub workers: usize,
    /// How long a job waits at a CAPTCHA for staff before it stops.
    pub verify_timeout_secs: u64,
}

impl Default for CollectConfig {
    fn default() -> Self {
        Self {
            workers: 1,
            verify_timeout_secs: 900,
        }
    }
}

impl CollectConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=32).contains(&self.workers),
            "collect.workers must be 1–32"
        );
        ensure!(
            (10..=86_400).contains(&self.verify_timeout_secs),
            "collect.verify_timeout_secs must be 10–86400"
        );
        Ok(())
    }
}

impl Config {
    /// Parse TOML, filling omitted values with defaults, and validate.
    /// Environment variables are not consulted; see [`Config::load`].
    pub fn from_toml(text: &str) -> Result<Self> {
        Self::from_toml_with_env(text, std::iter::empty())
    }

    /// Like [`Config::from_toml`], applying `YANDEX_*` overrides from `vars`.
    /// Variables without the prefix are ignored.
    pub fn from_toml_with_env(
        text: &str,
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self> {
        let mut table: toml::Table = toml::from_str(text).context("invalid TOML")?;
        apply_env(&mut table, vars)?;
        let config: Self = table.try_into().context("invalid configuration")?;
        config.validate()?;
        Ok(config)
    }

    /// Read the optional configuration file, apply the process environment, and validate.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let text = match path {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("read configuration {}", path.display()))?,
            None => String::new(),
        };
        let vars = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)));
        Self::from_toml_with_env(&text, vars).with_context(|| match path {
            Some(path) => format!("configuration {}", path.display()),
            None => "configuration from the environment".into(),
        })
    }

    /// Check every section; the error names the offending key.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.data_dir.as_os_str().is_empty(),
            "data_dir must not be empty"
        );
        self.archive.validate()?;
        self.server.validate()?;
        self.site.validate()?;
        self.proxy.validate()?;
        self.llm.validate()?;
        self.enrich.validate()?;
        if let Some(evaluation) = &self.evaluation {
            evaluation.validate()?;
        }
        self.views.validate()?;
        self.collect.validate()
    }
}

/// Merge `YANDEX_<SECTION>__<KEY>` and `YANDEX_<TOPLEVELKEY>` variables into
/// the parsed file.
///
/// Other `YANDEX_*` variables (`YANDEX_CONFIG`, a wrapper's own settings) are
/// not configuration and are ignored. A variable that names a known section
/// but an unknown key still fails when the configuration is read, so typos in
/// real overrides are reported.
fn apply_env(
    table: &mut toml::Table,
    vars: impl IntoIterator<Item = (String, String)>,
) -> Result<()> {
    let mut overrides: Vec<(String, String)> = vars
        .into_iter()
        .filter(|(name, _)| name.starts_with(ENV_PREFIX))
        .collect();
    // A fixed order keeps overlapping overrides deterministic.
    overrides.sort();
    for (name, raw) in overrides {
        let path: Vec<String> = name[ENV_PREFIX.len()..]
            .split("__")
            .map(str::to_ascii_lowercase)
            .collect();
        let configures = match path.as_slice() {
            [key] => TOP_LEVEL_KEYS.contains(&key.as_str()),
            [section, ..] => SECTIONS.contains(&section.as_str()),
            [] => false,
        };
        // `YANDEX_` alone is malformed rather than foreign.
        if path.len() == 1 && path[0].is_empty() {
            bail!("environment variable {name} has an empty key segment");
        }
        if !configures {
            continue;
        }
        ensure!(
            path.iter().all(|segment| !segment.is_empty()),
            "environment variable {name} has an empty key segment"
        );
        let (key, parents) = path.split_last().expect("split of a string is never empty");
        let mut current = &mut *table;
        for parent in parents {
            let entry = current
                .entry(parent.clone())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            let toml::Value::Table(next) = entry else {
                bail!("environment variable {name} cannot override inside {parent}");
            };
            current = next;
        }
        current.insert(key.clone(), env_value(&raw));
    }
    Ok(())
}

/// A TOML boolean, integer, string or array of those; anything else is a plain string.
fn env_value(raw: &str) -> toml::Value {
    use toml::Value;
    let scalar = |value: &Value| {
        matches!(
            value,
            Value::Boolean(_) | Value::Integer(_) | Value::String(_)
        )
    };
    if !raw.contains('\n')
        && let Ok(mut parsed) = toml::from_str::<toml::Table>(&format!("value = {raw}"))
    {
        match parsed.remove("value") {
            Some(value) if scalar(&value) => return value,
            Some(Value::Array(items)) if items.iter().all(scalar) => return Value::Array(items),
            _ => {}
        }
    }
    Value::String(raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn packaged_example_parses_and_equals_the_defaults() {
        let example = Config::from_toml(include_str!("../config.example.toml")).unwrap();
        assert_eq!(example, Config::default());
        Config::default().validate().unwrap();
    }

    #[test]
    fn csp_is_a_table_of_sources_and_is_validated() {
        let config = Config::from_toml(
            "[site.csp]\nscript-src = [\"https://stats.example\"]\nconnect-src = [\"https://stats.example\"]\n",
        )
        .unwrap();
        assert_eq!(config.site.csp.len(), 2);
        for bad in [
            "[site.csp]\n\"Script-Src\" = [\"x\"]\n",
            "[site.csp]\nscript-src = [\"https://a.example; img-src *\"]\n",
            "[site.csp]\nscript-src = [\"a\\nb\"]\n",
            "[site.csp]\nscript-src = [\"a,b\"]\n",
            "[site.csp]\nscript-src = [\"'none'\"]\n",
            "[site.csp]\n\"a;b\" = []\n",
            "[site]\ncsp_extra = \"script-src x\"\n",
        ] {
            assert!(Config::from_toml(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_empty_file_is_valid_and_sections_merge_with_defaults() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
        let config = Config::from_toml(
            r#"
data_dir = "/srv/yandex"
[archive]
limit = 10
[archive.files]
min_width = 800
[server.rate_limit]
burst = 5
[site]
name = "Foxes"
"#,
        )
        .unwrap();
        assert_eq!(config.data_dir, Path::new("/srv/yandex"));
        assert_eq!(config.archive.limit, 10);
        assert_eq!(config.archive.max_pages, DEFAULT_MAX_PAGES);
        assert_eq!(config.archive.files.min_width, Some(800));
        assert_eq!(config.server.rate_limit.burst, 5);
        assert_eq!(config.server.rate_limit.api_per_minute, 120);
        assert_eq!(config.site.name, "Foxes");
        assert_eq!(config.site.items_per_page, 48);
    }

    #[test]
    fn proxy_servers_parse_validate_and_hide_credentials() {
        let config = Config::from_toml(
            r#"
[archive]
allow_private_networks = true
[proxy]
strategy = "sticky"
rotate_on_challenge = false
failure_threshold = 2
[[proxy.servers]]
url = "socks5h://user:s3cret@127.0.0.1:1080"
weight = 3
scopes = ["listing"]
[[proxy.servers]]
url = "http://proxy.example:3128"
scopes = ["original", "llm"]
"#,
        )
        .unwrap();
        assert!(config.archive.allow_private_networks);
        assert_eq!(config.proxy.strategy, ProxyStrategy::Sticky);
        assert!(!config.proxy.rotate_on_challenge);
        assert_eq!(config.proxy.servers.len(), 2);
        assert_eq!(config.proxy.servers[0].weight, 3);
        let shown = format!("{config:?}");
        assert!(
            !shown.contains("s3cret") && !shown.contains("user:"),
            "{shown}"
        );
        assert!(shown.contains("socks5h://***@127.0.0.1:1080"));
        for (text, key) in [
            ("[proxy]\nfailure_threshold = 0", "failure_threshold"),
            (
                "[[proxy.servers]]\nurl = \"ftp://p:21\"",
                "proxy.servers[0].url",
            ),
            (
                "[[proxy.servers]]\nurl = \"http://p:1/path\"",
                "proxy.servers[0].url",
            ),
            (
                "[[proxy.servers]]\nurl = \"http://p:1\"\nweight = 0",
                "weight",
            ),
            (
                "[[proxy.servers]]\nurl = \"http://p:1\"\nscopes = []",
                "scopes",
            ),
            ("[enrich]\nimage_max_px = 10", "image_max_px"),
        ] {
            let error = Config::from_toml(text).unwrap_err();
            assert!(format!("{error:#}").contains(key), "{text}: {error:#}");
        }
    }

    #[test]
    fn unknown_keys_are_rejected_everywhere() {
        for text in [
            "bogus = 1",
            "[archive]\nlimt = 1",
            "[server.cache]\nsize = 1",
            "[proxy]\n[[proxy.servers]]\nurl = \"http://p:1\"\nspeed = 1",
            "[evaluation]\nprovider = \"openai\"",
        ] {
            assert!(Config::from_toml(text).is_err(), "{text}");
        }
    }

    #[test]
    fn validation_names_the_offending_key() {
        for (text, needle) in [
            ("[archive]\nlimit = 0", "archive.limit"),
            ("[archive]\ndomain = \"example.com\"", "archive.domain"),
            ("[archive]\nmax_pixels = 5", "archive.max_pixels"),
            (
                "[archive.files]\nmin_width = 9\nmax_width = 3",
                "archive.files",
            ),
            (
                "[server]\ntrusted_proxies = [\"10.0.0.0/33\"]",
                "trusted_proxies",
            ),
            ("[server]\nadmin_path = \"admin\"", "server.admin_path"),
            ("[server]\nadmin_path = \"/g/x\"", "server.admin_path"),
            ("[server]\nadmin_path = \"/a b\"", "server.admin_path"),
            ("[site]\nbase_url = \"ftp://example.com\"", "site.base_url"),
            (
                "[site]\nbase_url = \"https://example.com/?q=1\"",
                "site.base_url",
            ),
            ("[site]\ndefault_language = \"de\"", "site.default_language"),
            ("[site]\nlanguages = [\"en\", \"xx\"]", "site.languages"),
            ("[site]\naccent_color = \"red\"", "site.accent_color"),
            ("[site.colors]\n\"Bad Name\" = \"#fff\"", "site.colors"),
            ("[site.colors]\nbg = \"red; } body {\"", "site.colors.bg"),
            (
                "[proxy]\ncooldown_secs = 100\nmax_cooldown_secs = 10",
                "proxy.cooldown_secs",
            ),
            (
                "[[proxy.servers]]\nurl = \"ftp://p\"",
                "proxy.servers[0].url",
            ),
            (
                "[[proxy.servers]]\nurl = \"http://p:1\"\nweight = 0",
                "weight",
            ),
            ("[llm]\nmodel = \" \"", "llm.model"),
            ("[llm]\nbase_url = \"file:///x\"", "llm.base_url"),
            ("[llm]\napi_key_env = \"a b\"", "llm.api_key_env"),
            ("[enrich]\nlanguage = \"xx\"", "enrich.language"),
            ("[views]\nretention_days = 3", "views.retention_days"),
            ("[collect]\nworkers = 0", "collect.workers"),
            ("data_dir = \"\"", "data_dir"),
        ] {
            let error = format!("{:#}", Config::from_toml(text).unwrap_err());
            assert!(error.contains(needle), "{text}: {error}");
        }
    }

    #[test]
    fn evaluation_section_reuses_llm_and_validates_its_question() {
        let config = Config::from_toml(
            r#"
[llm]
model = "gpt-5-mini"
[evaluation]
goal = "A red fox"
[evaluation.question]
type = "binary"
instructions = "Is a fox visible?"
[evaluation.question.criteria]
true = "A fox is visible."
false = "No fox is visible."
"#,
        )
        .unwrap();
        let evaluation = config.evaluation.unwrap();
        assert_eq!(evaluation.goal.as_deref(), Some("A red fox"));
        let blank = "[evaluation]\ngoal = \"  \"";
        assert!(Config::from_toml(blank).is_err());
    }

    #[test]
    fn environment_overrides_the_file() {
        let config = Config::from_toml_with_env(
            "[site]\nbase_url = \"https://file.example\"\nname = \"File\"",
            env(&[
                ("YANDEX_SITE__BASE_URL", "https://env.example"),
                ("YANDEX_DATA_DIR", "/var/lib/yandex"),
                ("YANDEX_ARCHIVE__LIMIT", "7"),
                ("YANDEX_ARCHIVE__REENCODE", "true"),
                ("YANDEX_ARCHIVE__SEARCH__ORIENTATION", "vertical"),
                ("YANDEX_SERVER__BIND", "0.0.0.0"),
                (
                    "YANDEX_SERVER__TRUSTED_PROXIES",
                    "[\"10.0.0.0/8\", \"::1\"]",
                ),
                ("YANDEX_SITE__TAGLINE", "Hello, world"),
                ("YANDEX_SITE__NAME", "\"Quoted\""),
                ("YANDEX_SERVER__ADMIN_PATH", "/staff-9"),
                ("UNRELATED", "ignored"),
                ("YANDEXX_NOPE", "ignored"),
                ("YANDEX_CONFIG", "/etc/yandex.toml"),
                ("YANDEX_NOT_A_KEY", "ignored"),
                ("YANDEX_UNKNOWN__KEY", "ignored"),
                ("YANDEX_SITE", "a section is not a plain value"),
            ]),
        )
        .unwrap();
        assert_eq!(config.site.base_url, "https://env.example");
        assert_eq!(config.site.name, "Quoted");
        assert_eq!(config.site.tagline, "Hello, world");
        assert_eq!(config.data_dir, Path::new("/var/lib/yandex"));
        assert_eq!(config.archive.limit, 7);
        assert!(config.archive.reencode);
        assert_eq!(
            config.archive.search.orientation.as_deref(),
            Some("vertical")
        );
        assert_eq!(config.server.bind.to_string(), "0.0.0.0");
        assert_eq!(config.server.admin_path, "/staff-9");
        assert_eq!(config.server.trusted_networks().unwrap().len(), 2);
    }

    #[test]
    fn environment_values_that_are_not_toml_stay_strings() {
        assert_eq!(env_value("8787"), toml::Value::Integer(8787));
        assert_eq!(env_value("false"), toml::Value::Boolean(false));
        assert_eq!(
            env_value("127.0.0.1"),
            toml::Value::String("127.0.0.1".into())
        );
        assert_eq!(
            env_value("2026-12-01"),
            toml::Value::String("2026-12-01".into())
        );
        assert_eq!(
            env_value("a\nb = 1"),
            toml::Value::String("a\nb = 1".into())
        );
        assert_eq!(
            env_value("{ a = 1 }"),
            toml::Value::String("{ a = 1 }".into())
        );
        assert_eq!(
            env_value("[1, 2]"),
            toml::Value::Array(vec![toml::Value::Integer(1), toml::Value::Integer(2)])
        );
    }

    #[test]
    fn environment_errors_are_reported() {
        // An unknown key is a typo, not something to ignore.
        let error = Config::from_toml_with_env("", env(&[("YANDEX_SITE__NOPE", "1")]));
        assert!(format!("{:#}", error.unwrap_err()).contains("nope"));
        assert!(Config::from_toml_with_env("", env(&[("YANDEX_SITE____NAME", "x")])).is_err());
        assert!(Config::from_toml_with_env("", env(&[("YANDEX_", "x")])).is_err());
        // Overrides cannot reach into arrays of tables.
        let file = "[[proxy.servers]]\nurl = \"http://p:1\"";
        let error = Config::from_toml_with_env(file, env(&[("YANDEX_PROXY__SERVERS__URL", "x")]));
        assert!(error.is_err());
        // The overridden value is validated like any other.
        let error = Config::from_toml_with_env("", env(&[("YANDEX_ARCHIVE__LIMIT", "0")]));
        assert!(format!("{:#}", error.unwrap_err()).contains("archive.limit"));
    }

    #[test]
    fn foreign_variables_are_ignored_but_known_sections_are_checked() {
        let ignored = env(&[
            ("YANDEX_CONFIG", "/etc/yandex.toml"),
            ("YANDEX_TOKEN", "x"),
            ("YANDEX_FOO__BAR", "1"),
            ("YANDEX_SITE", "x"),
            ("YANDEX_ARCHIVE", "x"),
        ]);
        assert_eq!(
            Config::from_toml_with_env("", ignored).unwrap(),
            Config::default()
        );
        let config = Config::from_toml_with_env(
            "",
            env(&[
                ("YANDEX_DATA_DIR", "/srv/y"),
                ("YANDEX_ARCHIVE__OUTPUT", "/srv/archive"),
                ("YANDEX_ARCHIVE__OFFLINE", "true"),
            ]),
        )
        .unwrap();
        assert_eq!(config.data_dir, Path::new("/srv/y"));
        assert_eq!(config.archive.output, Path::new("/srv/archive"));
        assert!(config.archive.offline);
        for name in ["YANDEX_ARCHIVE__LIMT", "YANDEX_SERVER__CACHE__SIZE"] {
            let error = Config::from_toml_with_env("", env(&[(name, "1")])).unwrap_err();
            assert!(format!("{error:#}").contains("unknown field"), "{name}");
        }
    }

    #[test]
    fn networks_match_by_prefix() {
        let net: Cidr = "10.1.0.0/16".parse().unwrap();
        assert!(net.contains("10.1.255.9".parse().unwrap()));
        assert!(!net.contains("10.2.0.1".parse().unwrap()));
        assert!(!net.contains("::1".parse().unwrap()));
        let any: Cidr = "0.0.0.0/0".parse().unwrap();
        assert!(any.contains("203.0.113.5".parse().unwrap()));
        let host: Cidr = "192.0.2.1".parse().unwrap();
        assert!(host.contains("192.0.2.1".parse().unwrap()));
        assert!(!host.contains("192.0.2.2".parse().unwrap()));
        let v6: Cidr = "2001:db8::/32".parse().unwrap();
        assert!(v6.contains("2001:db8:1::1".parse().unwrap()));
        assert!(!v6.contains("2001:db9::1".parse().unwrap()));
        assert_eq!(v6.to_string(), "2001:db8::/32");
        for bad in ["", "10.0.0.0/33", "::/129", "10.0.0/8", "10.0.0.0/x", "a/8"] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad}");
        }
    }

    #[test]
    fn llm_base_url_prefers_the_file_over_the_environment_default() {
        let config = LlmConfig {
            base_url: Some("http://localhost:11434/v1/".into()),
            ..LlmConfig::default()
        };
        assert_eq!(config.resolved_base_url(), "http://localhost:11434/v1");
    }
}
