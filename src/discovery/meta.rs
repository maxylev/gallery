//! What a Yandex result says about a picture: the page that shows it, its
//! title, the text around it, the alt text and the reported size.
//!
//! Result documents are untrusted and their shape varies, so every field is
//! optional and validated: page URLs must be web pages (never a Yandex
//! results, viewer or redirect link), text has its markup removed, and every
//! value is length-capped.

use scraper::Html;
use serde_json::Value;
use url::Url;

use super::{image_url, is_http};

const MAX_TITLE_CHARS: usize = 300;
const MAX_SNIPPET_CHARS: usize = 1_000;
const MAX_ALT_CHARS: usize = 300;
const MAX_DOMAIN_CHARS: usize = 253;
const MAX_PAGE_URL_CHARS: usize = 2_000;
/// Reported sizes beyond this are noise, not pictures.
const MAX_REPORTED_SIDE: u64 = 1_000_000;

/// A result's original file and what Yandex knows about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The URL of the original file.
    pub url: Url,
    pub meta: ResultMeta,
}

/// Metadata of a search result. The Yandex results page is not part of it: the
/// page that was fetched is recorded as the item's listing URL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResultMeta {
    /// The web page that shows the picture.
    pub page_url: Option<Url>,
    pub page_title: Option<String>,
    /// The page's host, without `www.`.
    pub page_domain: Option<String>,
    /// The text around the picture on its page.
    pub snippet: Option<String>,
    pub alt: Option<String>,
    /// The size Yandex reports for the original.
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Plain text of `raw`: tags and scripts removed, entities decoded, whitespace
/// collapsed, control characters dropped, capped to `max_chars`. `None` if empty.
fn clean(raw: &str, max_chars: usize) -> Option<String> {
    let text = if raw.contains(['<', '&']) {
        let fragment = Html::parse_fragment(raw);
        fragment
            .root_element()
            .descendants()
            .filter_map(|node| {
                let text = node.value().as_text()?;
                let in_code = node
                    .parent()
                    .and_then(|parent| parent.value().as_element())
                    .is_some_and(|element| matches!(element.name(), "script" | "style"));
                (!in_code).then(|| text.to_string())
            })
            .collect::<String>()
    } else {
        raw.to_owned()
    };
    let words = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = words.chars().take(max_chars).collect();
    let capped = capped.trim_end();
    (!capped.is_empty()).then(|| capped.to_owned())
}

/// Whether a host belongs to Yandex, whose links are listings, viewers or redirectors.
fn is_yandex_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host == "ya.ru" || host.ends_with(".ya.ru") || host.split('.').any(|label| label == "yandex")
}

/// A web page that shows the picture, or `None` for anything else.
fn page_url(base: &Url, raw: &str, original: &Url) -> Option<Url> {
    if raw.len() > MAX_PAGE_URL_CHARS {
        return None;
    }
    let url = image_url(base, raw.trim())?;
    debug_assert!(is_http(&url));
    let host = url.host_str()?.to_ascii_lowercase();
    (!is_yandex_host(&host) && &url != original).then_some(url)
}

fn domain(raw: &str) -> Option<String> {
    let text = clean(raw, MAX_DOMAIN_CHARS)?.to_lowercase();
    let host = text.trim_start_matches("www.").trim_end_matches('.');
    let valid = host.contains('.')
        && !host.starts_with(['.', '-'])
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-'));
    (valid && !is_yandex_host(host)).then(|| host.to_owned())
}

fn dimension(value: &Value) -> Option<u32> {
    let number = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))?;
    (1..=MAX_REPORTED_SIDE)
        .contains(&number)
        .then_some(number as u32)
}

/// Where to look for a result's fields.
struct Sources<'a> {
    /// Objects that describe the page (`snippet`, `viewerData.snippet`, …): any key applies.
    snippets: Vec<&'a Value>,
    /// The result itself: only keys that cannot mean the picture or a Yandex link.
    owners: Vec<&'a Value>,
}

impl<'a> Sources<'a> {
    /// Every non-empty string under `snippet_keys` (in the snippets) then
    /// `owner_keys` (in the result itself), best source first.
    fn texts(
        &self,
        snippet_keys: &'static [&str],
        owner_keys: &'static [&str],
    ) -> impl Iterator<Item = &'a str> {
        let find = |objects: &[&'a Value], keys: &'static [&str]| {
            objects
                .iter()
                .flat_map(|object| {
                    let object: &'a Value = object;
                    keys.iter()
                        .filter_map(move |key| object.get(*key)?.as_str())
                })
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
        };
        let mut all = find(&self.snippets, snippet_keys);
        all.extend(find(&self.owners, owner_keys));
        all.into_iter()
    }

    fn meta(&self, base: &Url, original: &Url) -> ResultMeta {
        // The first valid value wins, so a Yandex link in one place does not
        // hide a real page link in another.
        let page = self
            .texts(
                &["url", "pageUrl", "page_url", "sourceUrl", "source_url"],
                &["pageUrl", "page_url", "sourceUrl", "source_url"],
            )
            .find_map(|raw| page_url(base, raw, original));
        let page_domain = self
            .texts(
                &["domain", "host", "hostName"],
                &["pageDomain", "page_domain"],
            )
            .find_map(domain)
            .or_else(|| domain(page.as_ref()?.host_str()?));
        let text = |snippet_keys, owner_keys, max| {
            self.texts(snippet_keys, owner_keys)
                .find_map(|text| clean(text, max))
        };
        ResultMeta {
            page_url: page,
            page_title: text(
                &["title", "pageTitle", "page_title"],
                &["pageTitle", "page_title"],
                MAX_TITLE_CHARS,
            ),
            page_domain,
            snippet: text(
                &["text", "description"],
                &["pageText", "page_text"],
                MAX_SNIPPET_CHARS,
            ),
            alt: text(&["alt"], &["alt"], MAX_ALT_CHARS),
            width: None,
            height: None,
        }
    }
}

/// The size of the `dups` entry (alternative sizes of the picture) for `original`.
fn dup_size(item: &Value, original: &Url) -> Option<(u32, u32)> {
    let dups = item
        .get("dups")
        .or_else(|| item.pointer("/viewerData/dups"))?;
    dups.as_array()?.iter().find_map(|dup| {
        let url = ["url", "origUrl"]
            .iter()
            .find_map(|key| dup.get(*key)?.as_str())?;
        if image_url(original, url).as_ref() != Some(original) {
            return None;
        }
        Some((dimension(dup.get("w")?)?, dimension(dup.get("h")?)?))
    })
}

/// Metadata of a text-search, similar-search or older (BEM) result item.
///
/// Reads `snippet.{url,title,text,domain}` (or `viewerData.snippet`), `alt`,
/// `origWidth`/`origHeight` and `dups`.
pub(super) fn from_item(item: &Value, base: &Url, original: &Url) -> ResultMeta {
    let sources = Sources {
        snippets: [item.get("snippet"), item.pointer("/viewerData/snippet")]
            .into_iter()
            .flatten()
            .filter(|snippet| snippet.is_object())
            .collect(),
        owners: [Some(item), item.get("viewerData")]
            .into_iter()
            .flatten()
            .collect(),
    };
    let mut meta = sources.meta(base, original);
    let reported = item
        .get("origWidth")
        .zip(item.get("origHeight"))
        .and_then(|(w, h)| Some((dimension(w)?, dimension(h)?)))
        .or_else(|| dup_size(item, original));
    (meta.width, meta.height) = reported.map_or((None, None), |(w, h)| (Some(w), Some(h)));
    meta
}

/// Metadata of a related-images (`rld[]`) entry, from the entry and the source
/// variant (`s[]`) that supplied the original.
pub(super) fn from_related(
    entry: &Value,
    variant: &Value,
    base: &Url,
    original: &Url,
) -> ResultMeta {
    let sources = Sources {
        snippets: [
            variant.get("snippet"),
            entry.get("snippet"),
            Some(variant),
            Some(entry),
        ]
        .into_iter()
        .flatten()
        .filter(|source| source.is_object())
        .collect(),
        owners: Vec::new(),
    };
    let mut meta = sources.meta(base, original);
    let reported = ["w", "width"]
        .iter()
        .find_map(|key| variant.get(*key))
        .zip(["h", "height"].iter().find_map(|key| variant.get(*key)))
        .and_then(|(w, h)| Some((dimension(w)?, dimension(h)?)));
    (meta.width, meta.height) = reported.map_or((None, None), |(w, h)| (Some(w), Some(h)));
    meta
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base() -> Url {
        Url::parse("https://yandex.com/images/search?text=fox").unwrap()
    }

    fn original() -> Url {
        Url::parse("https://origin.example/fox.jpg").unwrap()
    }

    #[test]
    fn serp_entities_carry_a_snippet_alt_and_size() {
        let item = json!({
            "origUrl": "https://origin.example/fox.jpg",
            "alt": "A red fox in the snow",
            "origWidth": 1920, "origHeight": "1080",
            "detailUrl": "/images/search?pos=1&img_url=x&rpt=simage",
            "snippet": {
                "title": "Red <b>fox</b> &amp; friends",
                "text": "  The fox\nlives here.  ",
                "url": "https://www.blog.example/posts/fox?a=1&amp;b=2",
                "domain": "www.Blog.example",
                "hasTitle": true
            }
        });
        let meta = from_item(&item, &base(), &original());
        assert_eq!(
            meta.page_url.unwrap().as_str(),
            "https://www.blog.example/posts/fox?a=1&b=2"
        );
        assert_eq!(meta.page_title.as_deref(), Some("Red fox & friends"));
        assert_eq!(meta.page_domain.as_deref(), Some("blog.example"));
        assert_eq!(meta.snippet.as_deref(), Some("The fox lives here."));
        assert_eq!(meta.alt.as_deref(), Some("A red fox in the snow"));
        assert_eq!((meta.width, meta.height), (Some(1920), Some(1080)));
    }

    #[test]
    fn viewer_data_snippet_is_used_when_the_entity_has_none() {
        let item = json!({
            "viewerData": {
                "snippet": {"title": "Viewer title", "url": "http://site.example/page", "domain": "site.example"},
                "alt": "Viewer alt",
                "dups": [
                    {"url": "https://origin.example/other.jpg", "w": 10, "h": 10},
                    {"url": "https://origin.example/fox.jpg", "w": 800, "h": 600}
                ]
            }
        });
        let meta = from_item(&item, &base(), &original());
        assert_eq!(meta.page_url.unwrap().as_str(), "http://site.example/page");
        assert_eq!(meta.page_title.as_deref(), Some("Viewer title"));
        assert_eq!(meta.alt.as_deref(), Some("Viewer alt"));
        assert_eq!((meta.width, meta.height), (Some(800), Some(600)));
    }

    #[test]
    fn bem_items_use_their_snippet_and_dups() {
        let item = json!({
            "img_href": "https://origin.example/fox.jpg",
            "snippet": {"title": "BEM title", "text": "BEM text", "url": "https://bem.example/p", "domain": "bem.example"},
            "dups": [{"url": "https://origin.example/fox.jpg", "w": 640, "h": 480}]
        });
        let meta = from_item(&item, &base(), &original());
        assert_eq!(meta.page_url.unwrap().as_str(), "https://bem.example/p");
        assert_eq!(meta.snippet.as_deref(), Some("BEM text"));
        assert_eq!((meta.width, meta.height), (Some(640), Some(480)));
    }

    #[test]
    fn related_entries_read_the_entry_and_the_variant() {
        let entry = json!({
            "snippet": {"title": "Related title", "url": "https://related.example/a", "domain": "related.example"},
            "s": []
        });
        let variant = json!({"iu": "https://origin.example/fox.jpg", "w": 300, "h": 200});
        let meta = from_related(&entry, &variant, &base(), &original());
        assert_eq!(meta.page_url.unwrap().as_str(), "https://related.example/a");
        assert_eq!(meta.page_title.as_deref(), Some("Related title"));
        assert_eq!(meta.page_domain.as_deref(), Some("related.example"));
        assert_eq!((meta.width, meta.height), (Some(300), Some(200)));

        // Flat fields on the variant work as well.
        let variant = json!({"iu": "https://origin.example/fox.jpg", "pageUrl": "https://flat.example/x", "title": "Flat"});
        let meta = from_related(&json!({}), &variant, &base(), &original());
        assert_eq!(meta.page_url.unwrap().as_str(), "https://flat.example/x");
        assert_eq!(meta.page_title.as_deref(), Some("Flat"));
        assert_eq!(
            meta.page_domain.as_deref(),
            Some("flat.example"),
            "derived from the page URL"
        );
    }

    #[test]
    fn page_urls_are_never_yandex_or_unsafe_links() {
        for raw in [
            "https://yandex.com/images/search?text=fox&rpt=simage&img_url=x",
            "https://yandex.ru/images/search?text=fox",
            "https://www.yandex.com.tr/gorsel/search?text=fox",
            "https://avatars.mds.yandex.net/get-images/1/2/orig",
            "https://ya.ru/clck/jsredir?from=x",
            "https://example.yandex/x",
            "javascript:alert(1)",
            "data:text/html,hi",
            "ftp://files.example/x",
            "https://user:pass@site.example/x",
            "/images/search?text=fox",
            "",
            "   ",
            "https://origin.example/fox.jpg",
        ] {
            let item = json!({"snippet": {"url": raw, "title": "t"}});
            let meta = from_item(&item, &base(), &original());
            assert_eq!(meta.page_url, None, "{raw:?}");
            assert_eq!(meta.page_title.as_deref(), Some("t"));
        }
        let long = format!("https://site.example/{}", "a".repeat(3000));
        assert_eq!(
            from_item(&json!({"snippet": {"url": long}}), &base(), &original()).page_url,
            None
        );
        // A scheme-relative link on a Yandex page resolves to https.
        let item = json!({"snippet": {"url": "//cdn.site.example/p"}});
        assert_eq!(
            from_item(&item, &base(), &original())
                .page_url
                .unwrap()
                .as_str(),
            "https://cdn.site.example/p"
        );
    }

    #[test]
    fn the_item_itself_cannot_supply_a_yandex_or_image_url_as_the_page() {
        // `url` directly on an entity is not a page link; `pageUrl` is.
        let item =
            json!({"url": "https://other.example/not-a-page", "pageUrl": "https://page.example/p"});
        assert_eq!(
            from_item(&item, &base(), &original())
                .page_url
                .unwrap()
                .as_str(),
            "https://page.example/p"
        );
        let item = json!({"url": "https://other.example/not-a-page"});
        assert_eq!(from_item(&item, &base(), &original()).page_url, None);
    }

    #[test]
    fn text_is_stripped_decoded_trimmed_and_capped() {
        assert_eq!(
            clean("<script>alert(1)</script>Safe <i>text</i>", 100).as_deref(),
            Some("Safe text")
        );
        assert_eq!(
            clean("a &lt;b&gt; &amp; &quot;c&quot; &#39;d&#39;&nbsp;e", 100).as_deref(),
            Some("a <b> & \"c\" 'd' e")
        );
        assert_eq!(
            clean("  tab\tand\u{0}ctrl\nlines  ", 100).as_deref(),
            Some("tab and ctrl lines")
        );
        assert_eq!(clean("<br><img src=x>", 100), None);
        assert_eq!(clean("   ", 100), None);
        assert_eq!(clean("абвгд", 3).as_deref(), Some("абв"));
        assert_eq!(clean("ab cd", 3).as_deref(), Some("ab"));
        let item = json!({"snippet": {"title": "t".repeat(1000), "text": "x".repeat(5000)}, "alt": "a".repeat(1000)});
        let meta = from_item(&item, &base(), &original());
        assert_eq!(meta.page_title.unwrap().chars().count(), MAX_TITLE_CHARS);
        assert_eq!(meta.snippet.unwrap().chars().count(), MAX_SNIPPET_CHARS);
        assert_eq!(meta.alt.unwrap().chars().count(), MAX_ALT_CHARS);
    }

    #[test]
    fn domains_and_sizes_are_validated() {
        assert_eq!(domain("WWW.Example.COM").as_deref(), Some("example.com"));
        assert_eq!(domain("пример.рф").as_deref(), Some("пример.рф"));
        for bad in [
            "localhost",
            "a b.example",
            "x.example/path",
            "yandex.ru",
            "<b>",
            "",
        ] {
            assert_eq!(domain(bad), None, "{bad:?}");
        }
        assert_eq!(dimension(&json!(0)), None);
        assert_eq!(dimension(&json!(-5)), None);
        assert_eq!(dimension(&json!(5_000_000)), None);
        assert_eq!(dimension(&json!("640")), Some(640));
        assert_eq!(dimension(&json!("wide")), None);
        // One reported side is not enough.
        let meta = from_item(&json!({"origWidth": 10}), &base(), &original());
        assert_eq!((meta.width, meta.height), (None, None));
        assert_eq!(
            from_item(&json!({}), &base(), &original()),
            ResultMeta::default()
        );
    }
}
