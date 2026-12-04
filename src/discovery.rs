//! Discovery from public result documents, without executing page scripts.

mod meta;

use std::{
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};

use anyhow::{Context, Result, ensure};
use scraper::{Html, Selector};
use serde_json::Value;
use url::Url;

pub use self::meta::{Candidate, ResultMeta};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Search,
    Viewer,
    Similar,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub url: Url,
    pub mode: Mode,
    pub archive_seed: Option<String>,
}

const FILTERS: &[&str] = &["iorient", "type", "icolor", "isize", "itype"];

/// Parse a selector written in this file; a typo is a programming error.
fn selector(css: &str) -> Selector {
    Selector::parse(css).expect("valid CSS selector")
}

static CHALLENGE_MARKERS: LazyLock<Selector> = LazyLock::new(|| {
    selector("form[action], form.captcha__form, .CheckboxCaptcha, .AdvancedCaptcha")
});
static STATE_ELEMENTS: LazyLock<Selector> =
    LazyLock::new(|| selector("[data-state], [data-bem], script[type='application/json']"));
static NEXT_LINKS: LazyLock<Selector> =
    LazyLock::new(|| selector("a[rel~='next'], link[rel~='next']"));

/// Supported base domains for Yandex Images.
pub const SUPPORTED_DOMAINS: [&str; 6] = [
    "yandex.ru",
    "yandex.com",
    "yandex.by",
    "yandex.kz",
    "yandex.com.tr",
    "yandex.co.il",
];

impl Source {
    pub fn parse(input: &str, domain: &str, filters: &BTreeMap<String, String>) -> Result<Self> {
        let input = input.trim();
        ensure!(!input.is_empty(), "expected a query or a Yandex Images URL");

        let mut url = if input.starts_with("//") {
            Url::parse(&format!("https:{input}")).context("invalid Yandex Images URL")?
        } else if input.split_once(':').is_some_and(|(scheme, rest)| {
            scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || (!scheme.contains(char::is_whitespace) && rest.starts_with("//"))
        }) {
            Url::parse(input).context("invalid Yandex Images URL")?
        } else {
            let domain = domain.trim().to_ascii_lowercase();
            ensure!(supported_host(&domain), "unsupported Yandex Images domain");
            let path = if domain.ends_with(".com.tr") {
                "/gorsel/search"
            } else {
                "/images/search"
            };
            let mut url = Url::parse(&format!("https://{domain}{path}"))?;
            url.query_pairs_mut().append_pair("text", input);
            url
        };
        ensure!(
            is_yandex(&url) && is_search_path(&url),
            "unsupported Yandex Images URL"
        );
        let mode = listing_mode(&url).context("URL must specify a text query or an image")?;
        url.set_fragment(None);
        for key in filters.keys() {
            ensure!(
                FILTERS.contains(&key.as_str()),
                "unsupported Yandex search filter: {key}"
            );
        }
        if mode == Mode::Search && !filters.is_empty() {
            let pairs: Vec<_> = url
                .query_pairs()
                .into_owned()
                .filter(|(key, _)| !filters.contains_key(key))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(pairs)
                .extend_pairs(filters);
        }
        Ok(Self {
            url,
            mode,
            archive_seed: None,
        })
    }

    /// The image viewer that Yandex opens when a result is clicked in a text
    /// search. Its related-images feed (the images shown around and below the
    /// selected one) needs the search text; it does not need `pos`.
    pub fn viewer_for(original: &Url, text: &str, domain: &str) -> Result<Self> {
        ensure!(
            is_http(original),
            "the seed must have a public HTTP(S) original URL"
        );
        let text = text.trim();
        ensure!(!text.is_empty(), "the image viewer needs the search text");
        let mut source = Self::parse("images", domain, &BTreeMap::new())?;
        source
            .url
            .query_pairs_mut()
            .clear()
            .append_pair("img_url", original.as_str())
            .append_pair("rpt", "simage")
            .append_pair("text", text);
        source.mode = Mode::Viewer;
        Ok(source)
    }

    /// Where the site's "search by image" form uploads a picture.
    pub fn upload_url(domain: &str) -> Result<Url> {
        let mut url = Self::parse("images", domain, &BTreeMap::new())?.url;
        url.query_pairs_mut()
            .clear()
            .append_pair("rpt", "imageview")
            .append_pair("format", "json")
            .append_pair(
                "request",
                r#"{"blocks":[{"block":"b-page_type_search-by-image__link"}]}"#,
            );
        Ok(url)
    }

    /// The similar-results page for an uploaded picture. The upload response
    /// names Yandex's stored copy (`cbirId`, `originalImageUrl`); results are
    /// served by the host that answered, after any regional redirect.
    pub fn uploaded(response_url: &Url, body: &str) -> Result<Self> {
        let state: Value =
            serde_json::from_str(body).context("unrecognized Yandex image upload response")?;
        let params = state
            .pointer("/blocks/0/params")
            .context("Yandex did not accept the uploaded image")?;
        let cbir_id = params
            .get("cbirId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .context("Yandex did not return an image ID for the upload")?;
        let mut url = response_url.clone();
        url.query_pairs_mut()
            .clear()
            .append_pair("cbir_id", cbir_id)
            .append_pair("rpt", "imageview");
        if let Some(stored) = params.get("originalImageUrl").and_then(Value::as_str) {
            url.query_pairs_mut().append_pair("url", stored);
        }
        url.query_pairs_mut().append_pair("cbir_page", "similar");
        let source = Self::parse(url.as_str(), "", &BTreeMap::new())?;
        ensure!(
            source.mode == Mode::Similar,
            "unexpected Yandex upload result"
        );
        Ok(source)
    }

    /// Yandex's reverse image search for an original URL (`/search?url=`).
    pub fn similar_for(original: &Url, domain: &str) -> Result<Self> {
        ensure!(
            is_http(original),
            "the seed must have a public HTTP(S) original URL"
        );
        let mut source = Self::parse("images", domain, &BTreeMap::new())?;
        source
            .url
            .query_pairs_mut()
            .clear()
            .append_pair("url", original.as_str())
            .append_pair("rpt", "imageview")
            .append_pair("cbir_page", "similar");
        source.mode = Mode::Similar;
        Ok(source)
    }

    /// Offset is relative to the starting `p` parameter (zero when absent).
    /// A viewer is a seed, not a `p`-indexed result list; use its `Page::next`.
    pub fn page(&self, offset: usize) -> Result<Url> {
        if offset == 0 {
            return Ok(self.url.clone());
        }
        ensure!(
            self.mode != Mode::Viewer,
            "viewer pagination requires a related-results link"
        );
        let first = self
            .url
            .query_pairs()
            .find(|(k, _)| k == "p")
            .map(|(_, p)| p.parse::<usize>())
            .transpose()
            .context("invalid starting page")?
            .unwrap_or(0);
        let index = first.checked_add(offset).context("page index overflow")?;
        let mut url = self.url.clone();
        replace_pair(&mut url, "p", &index.to_string());
        if self.mode == Mode::Similar {
            // The first dedicated CBIR page uses imageview, its continuation
            // uses imagelike. All other original seed parameters are kept.
            replace_pair(&mut url, "rpt", "imagelike");
        }
        Ok(url)
    }
}

/// The image viewer loaded but offered no related images to follow.
#[derive(Debug)]
pub(crate) struct NoRelatedFeed;

impl std::fmt::Display for NoRelatedFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Yandex viewer did not expose a related-images feed or related results")
    }
}

impl std::error::Error for NoRelatedFeed {}

#[derive(Debug)]
pub struct Page {
    /// Originals in ranked order with what the results say about them.
    pub candidates: Vec<Candidate>,
    pub next: Option<Url>,
}

fn supported_host(host: &str) -> bool {
    SUPPORTED_DOMAINS.contains(&host.strip_prefix("www.").unwrap_or(host))
}

pub(crate) fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}

pub fn is_yandex(url: &Url) -> bool {
    is_http(url) && url.port().is_none() && url.host_str().is_some_and(supported_host)
}

fn is_search_path(url: &Url) -> bool {
    matches!(
        url.path().trim_end_matches('/'),
        "/images/search" | "/gorsel/search"
    )
}

fn is_rim_path(url: &Url) -> bool {
    matches!(
        url.path(),
        "/images-apphost/images-rim" | "/images-apphost/yarec-rim"
    )
}

fn listing_mode(url: &Url) -> Option<Mode> {
    let params: BTreeMap<_, _> = url.query_pairs().collect();
    let get = |key| params.get(key).map(|v| v.as_ref()).unwrap_or_default();
    let rpt = get("rpt");
    if !get("img_url").is_empty() || (rpt == "simage" && !get("text").trim().is_empty()) {
        Some(Mode::Viewer)
    } else if get("cbir_page") == "similar" || rpt == "imagelike" {
        (!get("url").is_empty() || !get("cbir_id").is_empty()).then_some(Mode::Similar)
    } else if !get("text").trim().is_empty() {
        Some(Mode::Search)
    } else {
        None
    }
}

fn replace_pair(url: &mut Url, key: &str, value: &str) {
    let pairs: Vec<_> = url
        .query_pairs()
        .into_owned()
        .filter(|(k, _)| k != key)
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(pairs)
        .append_pair(key, value);
}

fn challenge_path(url: &Url) -> bool {
    is_yandex(url)
        && matches!(
            url.path().split('/').nth(1),
            Some("showcaptcha" | "checkcaptcha" | "captcha")
        )
}

/// Detect a final challenge response, not an intermediate redirect or the word
/// CAPTCHA in ordinary results.
pub fn is_challenge(url: &Url, html: &str) -> bool {
    if challenge_path(url) {
        return true;
    }
    if !is_yandex(url) || !html.trim_start().starts_with('<') {
        return false;
    }
    // Every marker below contains "captcha"; skip parsing a large results
    // document that cannot contain one.
    if !html
        .as_bytes()
        .windows(b"captcha".len())
        .any(|window| window.eq_ignore_ascii_case(b"captcha"))
    {
        return false;
    }
    // Form action and widget class are structural markers; URLs or words inside
    // embedded data, scripts, titles or result descriptions are not sufficient.
    let doc = Html::parse_document(html);
    doc.select(&CHALLENGE_MARKERS).any(|element| {
        element
            .value()
            .attr("action")
            .and_then(|action| url.join(action).ok())
            .is_some_and(|action| challenge_path(&action))
            || element
                .value()
                .has_class("captcha__form", scraper::CaseSensitivity::CaseSensitive)
            || element
                .value()
                .has_class("CheckboxCaptcha", scraper::CaseSensitivity::CaseSensitive)
            || element
                .value()
                .has_class("AdvancedCaptcha", scraper::CaseSensitivity::CaseSensitive)
    })
}

pub fn parse_page(source: &Source, final_url: &Url, html: &str) -> Result<Page> {
    ensure!(
        is_yandex(final_url),
        "unexpected host in Yandex Images response"
    );
    ensure!(
        !is_challenge(final_url, html),
        "Yandex verification challenge"
    );
    if source.mode == Mode::Viewer && is_rim_path(final_url) {
        return parse_rim(source, final_url, html);
    }
    ensure!(
        is_search_path(final_url),
        "unexpected path in Yandex Images response"
    );
    if source.mode == Mode::Similar {
        ensure!(
            listing_mode(final_url) == Some(Mode::Similar),
            "Yandex redirected away from the dedicated similar-images results"
        );
    }
    let doc = Html::parse_document(html);
    let mut states = Vec::new();
    for element in doc.select(&STATE_ELEMENTS) {
        for attr in ["data-state", "data-bem"] {
            if let Some(data) = element.value().attr(attr)
                && let Ok(value) = serde_json::from_str::<Value>(data)
            {
                states.push(value);
            }
        }
        if element.value().name() == "script"
            && let Ok(value) = serde_json::from_str::<Value>(&element.text().collect::<String>())
        {
            states.push(value);
        }
    }
    let app = states
        .iter()
        .filter_map(|value| value.get("initialState"))
        .find(|state| state.get("serpList").is_some() || state.get("viewer").is_some());
    let serp = app.and_then(|state| state.get("serpList"));
    let controller = states.iter().find_map(|value| value.get("serp-controller"));
    let mut page = Page {
        candidates: Vec::new(),
        next: None,
    };

    if source.mode == Mode::Viewer {
        // A viewer's text SERP is only the backdrop. The selected item links to
        // its own lazy-loaded "related images" (RIM) feed. Never take the seed,
        // its preview, or the backdrop's page links as related results.
        let mut seed = seed_urls(source, final_url);
        if let Some(app) = app {
            let selected = app.pointer("/viewer/selected").and_then(Value::as_str);
            let selected = selected.and_then(|id| app.pointer("/serpList/items/entities")?.get(id));
            if let Some(item) = selected {
                seed.extend(result_original(item).and_then(|value| image_url(final_url, value)));
                page.next = viewer_feed(&states, app, item, final_url);
            }
            for path in ["/related/data", "/related/redesignData"] {
                if let Some(items) = app.pointer(path) {
                    collect_results(items, final_url, &mut seed, &mut page.candidates);
                }
            }
        }
        if page.next.is_none() && page.candidates.is_empty() {
            return Err(NoRelatedFeed.into());
        }
        return Ok(page);
    }

    let mut seen = seed_urls(source, final_url);
    let mut recognized = false;
    if let Some(serp) = serp {
        if let Some(items) = serp
            .get("items")
            .filter(|items| items.is_array() || items.get("entities").is_some_and(Value::is_object))
        {
            recognized = true;
            collect_results(items, final_url, &mut seen, &mut page.candidates);
        }
        recognized |= serp.get("isEmptyPage").and_then(Value::as_bool) == Some(true);
    }
    if !recognized {
        // Older result markup exposes an explicit original as `img_href` in
        // each BEM card; `img_url` in its viewer link may instead be a thumbnail.
        for item in states.iter().filter_map(|value| value.get("serp-item")) {
            recognized = true;
            push_original(item, final_url, &mut seen, &mut page.candidates);
        }
    }
    ensure!(recognized, "unrecognized Yandex Images results document");

    // Prefer the app state: in Similar mode the BEM controller can omit the
    // explicit cbir_page marker, while the app link retains it.
    let next = serp
        .and_then(|value| value.pointer("/navi/next"))
        .or_else(|| controller.and_then(|value| value.get("nextPageUrl")));
    if let Some(next) = next {
        page.next = next
            .as_str()
            .and_then(|raw| resolve_listing(final_url, raw))
            .filter(|url| is_search_path(url) && listing_mode(url) == Some(source.mode));
    } else {
        page.next = doc
            .select(&NEXT_LINKS)
            .filter_map(|element| element.value().attr("href"))
            .filter_map(|href| resolve_listing(final_url, href))
            .find(|url| is_search_path(url) && listing_mode(url) == Some(source.mode));
    }
    Ok(page)
}

fn resolve_listing(base: &Url, raw: &str) -> Option<Url> {
    if raw.trim().is_empty() {
        return None;
    }
    let mut url = base.join(raw).ok()?;
    url.set_fragment(None);
    (is_yandex(&url) && &url != base).then_some(url)
}

fn seed_urls(source: &Source, base: &Url) -> HashSet<Url> {
    if source.mode == Mode::Search {
        return HashSet::new();
    }
    let key = if source.mode == Mode::Viewer {
        "img_url"
    } else {
        "url"
    };
    source
        .url
        .query_pairs()
        .chain(base.query_pairs())
        .filter_map(|(k, v)| if k == key { image_url(base, &v) } else { None })
        .collect()
}

fn image_url(base: &Url, raw: &str) -> Option<Url> {
    // Some originals embed HTML-escaped query separators even after the
    // surrounding HTML attribute has been unescaped by the HTML parser.
    let raw = if let Some((path, query)) = raw.split_once('?') {
        format!("{path}?{}", query.replace("&amp;", "&"))
    } else {
        raw.to_owned()
    };
    let mut url = if raw.starts_with("//") {
        base.join(&raw).ok()?
    } else {
        Url::parse(&raw).ok()?
    };
    url.set_fragment(None);
    is_http(&url).then_some(url)
}

fn push_original(item: &Value, base: &Url, seen: &mut HashSet<Url>, results: &mut Vec<Candidate>) {
    if let Some(url) = result_original(item).and_then(|value| image_url(base, value))
        && seen.insert(url.clone())
    {
        let meta = meta::from_item(item, base, &url);
        results.push(Candidate { url, meta });
    }
}

fn result_original(item: &Value) -> Option<&str> {
    ["origUrl", "originalUrl", "img_href"]
        .into_iter()
        .filter_map(|key| item.get(key).and_then(Value::as_str))
        .find(|url| !url.is_empty())
        .or_else(|| item.pointer("/viewerData/img_href").and_then(Value::as_str))
}

fn collect_results(
    items: &Value,
    base: &Url,
    seen: &mut HashSet<Url>,
    results: &mut Vec<Candidate>,
) {
    if let Some(items) = items.as_array() {
        for item in items {
            push_original(item, base, seen, results);
        }
    } else if let Some(entities) = items.get("entities").and_then(Value::as_object) {
        // The keys array (not the JSON object order) is the SERP ranking.
        if let Some(keys) = items.get("keys").and_then(Value::as_array) {
            for item in keys
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|key| entities.get(key))
            {
                push_original(item, base, seen, results);
            }
        } else {
            for item in entities.values() {
                push_original(item, base, seen, results);
            }
        }
    }
}

fn viewer_feed(states: &[Value], app: &Value, item: &Value, base: &Url) -> Option<Url> {
    let path = item
        .get("yarecRimUrl")
        .or_else(|| item.pointer("/viewerData/yarecRimUrl"))?
        .as_str()?;
    let local = base.join(path).ok()?;
    if local.origin() != base.origin() || !matches!(local.path(), "/images-rim" | "/yarec-rim") {
        return None;
    }
    let viewer = states
        .iter()
        .find(|value| value.pointer("/viewerData/config/rim/loader").is_some());
    let loader = viewer
        .and_then(|state| state.pointer("/viewerData/config/rim/loader"))
        .or_else(|| app.pointer("/rim/config/loader"))?;
    let host = Url::parse(loader.get("host")?.as_str()?).ok()?;
    if !is_yandex(&host)
        || host.origin() != base.origin()
        || host.path().trim_end_matches('/') != "/images-apphost"
    {
        return None;
    }
    let mut url = host
        .join(&format!("/images-apphost{}", local.path()))
        .ok()?;
    url.set_query(local.query());
    // Request fields from the public viewer state. They select the result feed;
    // they are not verification tokens. No challenge form is ever submitted.
    let mut params = BTreeMap::new();
    let global = viewer.and_then(|state| state.get("globalContext"));
    let from_global = |k| global.and_then(|v| v.get(k)).and_then(Value::as_str);
    if let Some(reqid) = from_global("reqid") {
        params.insert("parent-reqid", reqid.to_owned());
    }
    if let Some(numdoc) = loader.get("numdoc").and_then(Value::as_u64) {
        params.insert("numdoc", numdoc.to_string());
    }
    for key in ["text", "parent-reqid"] {
        if let Some(value) = loader
            .get("urlParams")
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
        {
            params.insert(key, value.to_owned());
        }
    }
    if let Some(text) = from_global("query") {
        params.insert("text", text.to_owned());
    }
    if let Some(title) = item
        .pointer("/viewerData/snippet/title")
        .or_else(|| item.pointer("/snippet/title"))
        .and_then(Value::as_str)
    {
        params.insert("doc_text", title.to_owned());
    }
    url.query_pairs_mut().extend_pairs(params);
    Some(url)
}

fn parse_rim(source: &Source, url: &Url, body: &str) -> Result<Page> {
    // The current viewer returns rld[] with source variants in s[]. `iu` is the
    // published image URL; `i` and `bi` are thumbnail/proxy representations.
    // Keep the first original per result rather than archiving every variant.
    if body.trim().is_empty() {
        return Ok(Page {
            candidates: Vec::new(),
            next: None,
        });
    }
    let state: Value =
        serde_json::from_str(body).context("invalid Yandex related-images response")?;
    let items = state
        .get("rld")
        .and_then(Value::as_array)
        .context("unrecognized Yandex related-images response")?;
    let mut seen = seed_urls(source, url);
    let mut candidates = Vec::new();
    for item in items {
        let found = item
            .get("s")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|variant| {
                let original = image_url(url, variant.get("iu")?.as_str()?)?;
                Some((original, variant))
            });
        if let Some((original, variant)) = found
            && seen.insert(original.clone())
        {
            let meta = meta::from_related(item, variant, url, &original);
            candidates.push(Candidate {
                url: original,
                meta,
            });
        }
    }
    let next = state
        .get("context_profile")
        .and_then(Value::as_str)
        .filter(|value| !items.is_empty() && !value.is_empty())
        .and_then(|value| {
            if url
                .query_pairs()
                .any(|(k, v)| k == "context_profile" && v == value)
            {
                return None;
            }
            let mut next = url.clone();
            replace_pair(&mut next, "context_profile", value);
            Some(next)
        });
    Ok(Page { candidates, next })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(input: &str) -> Source {
        Source::parse(input, "yandex.com", &BTreeMap::new()).unwrap()
    }

    fn query(url: &Url) -> BTreeMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    fn originals(page: &Page) -> Vec<&str> {
        page.candidates.iter().map(|c| c.url.as_str()).collect()
    }

    #[test]
    fn upload_response_becomes_a_similar_results_source() {
        let upload = Source::upload_url("yandex.com").unwrap();
        let q = query(&upload);
        assert_eq!(
            (q["rpt"].as_str(), q["format"].as_str()),
            ("imageview", "json")
        );
        assert!(q["request"].contains("b-page_type_search-by-image__link"));

        // Yandex may answer from a regional host after a 307 redirect.
        let answered =
            Url::parse("https://yandex.kz/images/search?rpt=imageview&format=json&lr=162").unwrap();
        let body = r#"{"cnt":"pageview_candidate","blocks":[{"params":{
            "originalImageUrl":"https://avatars.mds.yandex.net/get-images-cbir/1/AbC/orig",
            "cbirId":"1/AbC","bundles":[]},"html":""}]}"#;
        let source = Source::uploaded(&answered, body).unwrap();
        assert_eq!(source.mode, Mode::Similar);
        assert_eq!(source.url.host_str(), Some("yandex.kz"));
        let q = query(&source.url);
        assert_eq!(q["cbir_id"], "1/AbC");
        assert_eq!(q["cbir_page"], "similar");
        assert!(!q.contains_key("lr"));
        // The stored copy of the upload is the seed, never a result.
        let html = r#"<div data-state='{"initialState":{"serpList":{"items":[
            {"origUrl":"https://avatars.mds.yandex.net/get-images-cbir/1/AbC/orig"},
            {"origUrl":"https://origin.example/match.jpg"}]}}}'></div>"#;
        assert_eq!(
            originals(&parse_page(&source, &source.url, html).unwrap()),
            ["https://origin.example/match.jpg"]
        );

        assert!(Source::uploaded(&answered, r#"{"blocks":[]}"#).is_err());
        assert!(Source::uploaded(&answered, "<html>captcha</html>").is_err());
    }

    #[test]
    fn viewer_for_builds_the_clicked_result_viewer() {
        let original = Url::parse("https://origin.example/seed.jpg?x=1&y=2").unwrap();
        let viewer = Source::viewer_for(&original, " red fox ", "yandex.com.tr").unwrap();
        assert_eq!(viewer.mode, Mode::Viewer);
        assert_eq!(viewer.url.path(), "/gorsel/search");
        let q = query(&viewer.url);
        assert_eq!(q["img_url"], original.as_str());
        assert_eq!(
            (q["rpt"].as_str(), q["text"].as_str()),
            ("simage", "red fox")
        );
        assert_eq!(
            Source::parse(viewer.url.as_str(), "yandex.com", &BTreeMap::new())
                .unwrap()
                .mode,
            Mode::Viewer
        );
        assert!(Source::viewer_for(&original, "  ", "yandex.com").is_err());
        let data = Url::parse("data:image/png;base64,AA").unwrap();
        assert!(Source::viewer_for(&data, "fox", "yandex.com").is_err());

        // A viewer with nothing to follow is a distinct, recoverable outcome.
        let error = parse_page(&viewer, &viewer.url, "<html></html>").unwrap_err();
        assert!(error.is::<NoRelatedFeed>());
    }

    #[test]
    fn classifies_supported_urls_and_merges_search_filters() {
        let filters = BTreeMap::from([
            ("iorient".to_owned(), "vertical".to_owned()),
            ("itype".to_owned(), "png".to_owned()),
        ]);
        let text =
            Source::parse(" flowers: gül + garden & rain ", "yandex.com.tr", &filters).unwrap();
        assert_eq!(text.mode, Mode::Search);
        assert_eq!(text.url.path(), "/gorsel/search");
        assert_eq!(query(&text.url)["text"], "flowers: gül + garden & rain");

        let src = Source::parse(
            "https://yandex.kz/images/search?text=flowers&p=2&iorient=horizontal&serpid=xyz#view",
            "not-used.example",
            &filters,
        )
        .unwrap();
        assert_eq!(src.page(0).unwrap(), src.url);
        assert!(src.url.fragment().is_none());
        let q = query(&src.page(3).unwrap());
        assert_eq!(q["p"], "5");
        assert_eq!(q["serpid"], "xyz");
        assert_eq!(q["iorient"], "vertical");
        assert_eq!(q["itype"], "png");

        let similar = source(
            "//www.yandex.com/images/search?url=https%3A%2F%2Fexample.org%2Fseed.jpg&rpt=imageview&cbir_page=similar&cbird=178",
        );
        assert_eq!(similar.mode, Mode::Similar);
        let q = query(&similar.page(1).unwrap());
        assert_eq!(q["url"], "https://example.org/seed.jpg");
        assert_eq!(q["rpt"], "imagelike");
        assert_eq!(q["cbird"], "178");

        let viewer = Source::parse(
            "https://yandex.com/images/search?text=flowers&rpt=simage&img_url=https%3A%2F%2Fexample.org%2Fseed&p=2&pos=9",
            "yandex.com",
            &filters,
        )
        .unwrap();
        assert_eq!(viewer.mode, Mode::Viewer);
        assert!(!query(&viewer.url).contains_key("iorient"));
        assert!(viewer.page(1).is_err());
    }

    #[test]
    fn supports_all_six_regional_domains_for_queries_and_pasted_urls() {
        for (domain, path) in [
            ("yandex.ru", "/images/search"),
            ("yandex.com", "/images/search"),
            ("yandex.by", "/images/search"),
            ("yandex.kz", "/images/search"),
            ("yandex.com.tr", "/gorsel/search"),
            ("yandex.co.il", "/images/search"),
        ] {
            let text = Source::parse("flowers", domain, &BTreeMap::new()).unwrap();
            assert_eq!(
                text.url.as_str(),
                format!("https://{domain}{path}?text=flowers")
            );
            for prefix in ["", "www."] {
                let pasted = source(&format!("https://{prefix}{domain}{path}?text=flowers&p=3"));
                assert_eq!(pasted.url.host_str().unwrap(), format!("{prefix}{domain}"));
                assert_eq!(query(&pasted.page(1).unwrap())["p"], "4");
            }
        }
    }

    #[test]
    fn refuses_non_yandex_or_non_images_urls() {
        for input in [
            "",
            "https://yandex.com.evil.example/images/search?text=flowers",
            "https://bad@yandex.com/images/search?text=flowers",
            "https://yandex.com:8080/images/search?text=flowers",
            "https://yandex.com/search?text=flowers",
            "https://yandex.com/images/search?text=",
            "ftp://yandex.com/images/search?text=flowers",
        ] {
            assert!(
                Source::parse(input, "yandex.com", &BTreeMap::new()).is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn search_uses_ranked_originals_and_relative_server_pagination() {
        let src = source("red panda");
        let redirected =
            Url::parse("https://yandex.kz/images/search?text=red+panda&lr=162").unwrap();
        let html = r#"
            <img src='https://preview.example/standalone.jpg'>
            <div data-state='{"initialState":{"serpList":{"items":{"keys":["z","a","c","d","e","missing"],
            "entities":{"a":{"origUrl":"//origin.example/second.jpg?x=1&amp;amp;y=2#ignored"},
            "z":{"origUrl":"https://origin.example/first.jpg","viewerData":{"img_href":"https://origin.example/alternate"}},
            "c":{"image":{"url":"https://preview.example/thumb.jpg"}},
            "d":{"origUrl":"https://origin.example/first.jpg#duplicate"},
            "e":{"origUrl":"javascript:alert(1)"},
            "unranked":{"origUrl":"https://origin.example/unranked.jpg"}}},
            "navi":{"next":"?text=red+panda&amp;lr=162&amp;p=1"}}}}'></div>
        "#;
        let page = parse_page(&src, &redirected, html).unwrap();
        assert_eq!(
            originals(&page),
            [
                "https://origin.example/first.jpg",
                "https://origin.example/second.jpg?x=1&y=2",
            ]
        );
        assert_eq!(
            page.next.unwrap().as_str(),
            "https://yandex.kz/images/search?text=red+panda&lr=162&p=1"
        );
    }

    #[test]
    fn similar_uses_the_result_grid_not_preview_and_honors_end() {
        let src = source(
            "https://yandex.com/images/search?cbir_page=similar&rpt=imageview&url=https%3A%2F%2Forigin.example%2Fseed.jpg",
        );
        let html = r#"
            <div data-bem='{"serp-controller":{"nextPageUrl":"https://other.example/images/search?text=red&amp;p=1"}}'></div>
            <script type='application/json'>{"initialState":{
                "cbirPreview":{"originalImageUrl":"https://origin.example/seed.jpg"},
                "cbirSimilar":{"thumbs":[{"imageUrl":"https://preview.example/image.jpg"}]},
                "serpList":{"items":[{"origUrl":"https://origin.example/seed.jpg"},
                    {"origUrl":"https://origin.example/similar.jpg"}],
                    "navi":{"next":""}}
            }}</script>
        "#;
        let page = parse_page(&src, &src.url, html).unwrap();
        assert_eq!(originals(&page), ["https://origin.example/similar.jpg"]);
        assert!(page.next.is_none());
    }

    #[test]
    fn viewer_loads_only_related_feed_and_forwards_its_cursor() {
        let src = source(
            "https://yandex.kz/images/search?text=red+panda&rpt=simage&img_url=https%3A%2F%2Forigin.example%2Fseed.jpg&pos=9",
        );
        let html = r#"
            <div data-state='{"initialState":{
                "viewer":{"selected":"seed"},
                "serpList":{"items":{"keys":["seed","backdrop"],
                    "entities":{"seed":{"origUrl":"https://origin.example/seed.jpg",
                        "yarecRimUrl":"/images-rim?profile=example%2Fvalue",
                        "viewerData":{"snippet":{"title":"Wild &amp; free"}}},
                        "backdrop":{"origUrl":"https://origin.example/backdrop.jpg"}}},
                        "navi":{"next":"?text=red+panda&amp;p=1"}}
            }}'></div>
            <div data-state='{"globalContext":{"query":"red panda","reqid":"public-request-id"},
                "viewerData":{"config":{"rim":{"loader":{"host":"https://yandex.kz/images-apphost",
                    "numdoc":40}}}}}'></div>
        "#;
        let first = parse_page(&src, &src.url, html).unwrap();
        assert!(first.candidates.is_empty());
        let feed = first.next.unwrap();
        assert_eq!(feed.path(), "/images-apphost/images-rim");
        let q = query(&feed);
        assert_eq!(q["profile"], "example/value");
        assert_eq!(q["numdoc"], "40");
        assert_eq!(q["parent-reqid"], "public-request-id");
        assert_eq!(q["text"], "red panda");
        assert_eq!(q["doc_text"], "Wild & free");

        let rim = r#"{"rld":[
            {"s":[{"iu":"https://origin.example/seed.jpg"}]},
            {"s":[{"iu":"https://origin.example/related.jpg","bi":"https://preview.example/big.jpg"},
                  {"iu":"https://origin.example/alternate.jpg"}]},
            {"s":[{"i":"https://preview.example/small.jpg"}]}],
            "context_profile":"next+/="}"#;
        let second = parse_page(&src, &feed, rim).unwrap();
        assert_eq!(originals(&second), ["https://origin.example/related.jpg"]);
        let cursor = second.next.unwrap();
        assert_eq!(query(&cursor)["context_profile"], "next+/=");
        assert_eq!(query(&cursor)["profile"], "example/value");
        assert!(parse_page(&src, &cursor, rim).unwrap().next.is_none());
    }

    #[test]
    fn differentiates_challenge_empty_results_and_unknown_documents() {
        let src = source("captchas in the news");
        assert!(!is_challenge(
            &src.url,
            "<p>See Yandex /showcaptcha examples</p>"
        ));
        assert!(is_challenge(
            &src.url,
            "<form action='/checkcaptcha'></form>"
        ));
        assert!(is_challenge(
            &src.url,
            "<div class='CheckboxCaptcha'></div>"
        ));
        assert!(is_challenge(
            &src.url.join("/showcaptcha?key=redacted").unwrap(),
            ""
        ));
        assert!(!is_challenge(&src.url.join("/showcaptchaxyz").unwrap(), ""));
        assert!(parse_page(&src, &src.url, "<html><p>unrecognizable</p></html>").is_err());
        let empty =
            r#"<div data-state='{"initialState":{"serpList":{"isEmptyPage":true}}}'></div>"#;
        let page = parse_page(&src, &src.url, empty).unwrap();
        assert!(page.candidates.is_empty());
        assert!(page.next.is_none());
    }

    #[test]
    fn search_results_carry_page_metadata_but_never_the_yandex_listing() {
        let src = source("red panda");
        let html = r#"
            <div data-state='{"initialState":{"serpList":{"items":{"keys":["a","b"],
            "entities":{
              "a":{"origUrl":"https://origin.example/a.jpg","alt":"Alt A","origWidth":800,"origHeight":600,
                   "detailUrl":"/images/search?text=red+panda&amp;pos=0",
                   "snippet":{"title":"Panda &lt;b&gt;A&lt;/b&gt;","text":"About A","url":"https://pages.example/a","domain":"pages.example"}},
              "b":{"origUrl":"https://origin.example/b.jpg",
                   "snippet":{"title":"Listing","url":"https://yandex.com/images/search?text=red+panda"},
                   "viewerData":{"snippet":{"title":"Viewer B","url":"https://pages.example/b"}}}}}}}}'></div>
        "#;
        let page = parse_page(&src, &src.url, html).unwrap();
        let [a, b] = page.candidates.as_slice() else {
            panic!("expected two candidates: {page:?}")
        };
        assert_eq!(
            a.meta.page_url.as_ref().unwrap().as_str(),
            "https://pages.example/a"
        );
        assert_eq!(a.meta.page_title.as_deref(), Some("Panda A"));
        assert_eq!(a.meta.page_domain.as_deref(), Some("pages.example"));
        assert_eq!(a.meta.snippet.as_deref(), Some("About A"));
        assert_eq!(a.meta.alt.as_deref(), Some("Alt A"));
        assert_eq!((a.meta.width, a.meta.height), (Some(800), Some(600)));
        // A Yandex page is never the source page; the viewer snippet fills in.
        assert_eq!(
            b.meta.page_url.as_ref().unwrap().as_str(),
            "https://pages.example/b"
        );
        assert_eq!(b.meta.page_title.as_deref(), Some("Listing"));
    }

    #[test]
    fn bem_results_carry_page_metadata() {
        let src = source("red panda");
        let html = r#"
            <div class='serp-item' data-bem='{"serp-item":{"img_href":"https://origin.example/old.jpg",
                "snippet":{"title":"Old markup","text":"Old text","url":"https://old.example/p","domain":"old.example"},
                "dups":[{"url":"https://origin.example/old.jpg","w":500,"h":400}]}}'></div>
        "#;
        let page = parse_page(&src, &src.url, html).unwrap();
        let meta = &page.candidates[0].meta;
        assert_eq!(
            meta.page_url.as_ref().unwrap().as_str(),
            "https://old.example/p"
        );
        assert_eq!(meta.page_title.as_deref(), Some("Old markup"));
        assert_eq!(meta.snippet.as_deref(), Some("Old text"));
        assert_eq!((meta.width, meta.height), (Some(500), Some(400)));
    }

    #[test]
    fn related_results_carry_page_metadata() {
        let src = source(
            "https://yandex.kz/images/search?text=red+panda&rpt=simage&img_url=https%3A%2F%2Forigin.example%2Fseed.jpg",
        );
        let feed = Url::parse("https://yandex.kz/images-apphost/images-rim?profile=x").unwrap();
        let rim = r#"{"rld":[
            {"snippet":{"title":"Related <i>one</i>","url":"https://related.example/one","domain":"related.example"},
             "s":[{"iu":"https://origin.example/one.jpg","w":300,"h":200}]},
            {"s":[{"iu":"https://origin.example/two.jpg","u":"javascript:alert(1)"}]}]}"#;
        let page = parse_page(&src, &feed, rim).unwrap();
        let [one, two] = page.candidates.as_slice() else {
            panic!("expected two candidates: {page:?}")
        };
        assert_eq!(
            one.meta.page_url.as_ref().unwrap().as_str(),
            "https://related.example/one"
        );
        assert_eq!(one.meta.page_title.as_deref(), Some("Related one"));
        assert_eq!((one.meta.width, one.meta.height), (Some(300), Some(200)));
        assert_eq!(two.meta, ResultMeta::default());
    }
}
