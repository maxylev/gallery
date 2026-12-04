//! The self-contained offline gallery: one HTML file with inline CSS, a hashed
//! inline script, and the archive data embedded as inert JSON. It is read-only
//! and needs no server: it opens from disk and loads nothing remote.

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    config::{DEFAULT_LIMIT, DEFAULT_MAX_PAGES},
    enrich::Enriched,
};

pub(crate) const HTML_NAME: &str = "index.html";

const TEMPLATE: &str = include_str!("gallery/page.html");
// Each stylesheet and script is a plain file under `gallery/`, joined at
// compile time. The scripts share one function scope, in this order: later
// files may call earlier ones, and code that runs at load must not depend on
// files that come after it.
const STYLE: &str = concat!(
    include_str!("gallery/css/tokens.css"),
    include_str!("gallery/css/base.css"),
    include_str!("gallery/css/header.css"),
    include_str!("gallery/css/grid.css"),
    include_str!("gallery/css/viewer.css"),
    include_str!("gallery/css/dialogs.css"),
    include_str!("gallery/css/responsive.css"),
);
const SCRIPT: &str = concat!(
    "(() => {\n'use strict';\n",
    include_str!("gallery/js/util.js"),
    include_str!("gallery/js/data.js"),
    include_str!("gallery/js/theme.js"),
    include_str!("gallery/js/filters.js"),
    include_str!("gallery/js/grid.js"),
    include_str!("gallery/js/router.js"),
    include_str!("gallery/js/viewer.js"),
    include_str!("gallery/js/main.js"),
    "})();\n",
);
const LOGO: &str = include_str!("../docs/public/logo.svg");

/// Everything the gallery script needs, serialized into the page.
#[derive(Serialize)]
pub(crate) struct Page<'a> {
    pub(crate) source: &'a str,
    /// The search text the archive was made for; the fallback title of images.
    pub(crate) query: Option<String>,
    /// Unix seconds when this file was written.
    pub(crate) generated: u64,
    /// The archive was still running when this file was written.
    pub(crate) live: bool,
    pub(crate) items: Vec<Item<'a>>,
    /// Seed image ID to related image IDs, restricted to locally available files.
    pub(crate) similar: BTreeMap<&'a str, Vec<&'a str>>,
}

#[derive(Serialize)]
pub(crate) struct Item<'a> {
    pub(crate) id: &'a str,
    /// A validated relative path, or `None` when no local file is available.
    pub(crate) path: Option<&'a str>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) status: &'static str,
    pub(crate) format: &'a str,
    pub(crate) kind: &'static str,
    pub(crate) bytes: usize,
    /// The Yandex results page that listed the image.
    pub(crate) listing_url: Option<&'a str>,
    /// The original file.
    pub(crate) url: &'a str,
    /// The web page that shows the image.
    pub(crate) page_url: Option<&'a str>,
    pub(crate) page_title: Option<&'a str>,
    pub(crate) page_domain: Option<&'a str>,
    pub(crate) snippet: Option<&'a str>,
    pub(crate) alt: Option<&'a str>,
    pub(crate) notes: Vec<&'a str>,
    pub(crate) evaluation: Option<String>,
    /// AI title, alt text, description and tags, when the archive has them.
    pub(crate) ai: Option<&'a Enriched>,
    /// Only for local files whose original can be reverse-searched.
    pub(crate) command: Option<String>,
}

/// The command that archives Yandex similar results for one local image.
pub(crate) fn similar_command(id: &str) -> String {
    format!(
        "gallery --similar-to {id} --output . --offline --progress \
         --max-pages {DEFAULT_MAX_PAGES} --limit {DEFAULT_LIMIT}"
    )
}

pub(crate) fn render(page: &Page<'_>) -> anyhow::Result<String> {
    let script = SCRIPT.replace("\r\n", "\n");
    let script_hash = script_hash(&script);
    let query = page.query.clone();
    let title = escape(query.as_deref().unwrap_or("Image archive"));
    let document_title = if query.is_some() {
        format!("{title} · Image archive")
    } else {
        title.clone()
    };
    let data = script_safe_json(&serde_json::to_string(page)?);
    let favicon = favicon();
    fill(TEMPLATE, |key| {
        Some(match key {
            "document_title" => &document_title,
            "title" => &title,
            "style" => STYLE,
            "script" => &script,
            "script_hash" => &script_hash,
            "data" => &data,
            "favicon" => &favicon,
            _ => return None,
        })
    })
}

/// A gallery's title: the search text, or the name of an uploaded picture.
pub(crate) fn gallery_title(source: &str) -> Option<String> {
    query_title(source).or_else(|| {
        let name = source.strip_prefix("upload:")?;
        let name = percent_decode(name);
        Some(format!("Similar to {}", name.trim()))
    })
}

/// Decode `%XX` escapes; invalid sequences are kept as they are.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push(u8::try_from(high * 16 + low).expect("two hex digits fit a byte"));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The search text of a Yandex results URL.
pub(crate) fn query_title(source: &str) -> Option<String> {
    Url::parse(source).ok().and_then(|url| {
        url.query_pairs()
            .find(|(key, value)| key == "text" && !value.trim().is_empty())
            .map(|(_, text)| text.trim().chars().take(120).collect())
    })
}

/// The CSP hash for an inline script.
pub(crate) fn script_hash(script: &str) -> String {
    STANDARD.encode(Sha256::digest(script.as_bytes()))
}

/// Replace each `{{key}}` in a template with `value(key)`.
pub(crate) fn fill<'a>(
    template: &str,
    value: impl Fn(&str) -> Option<&'a str>,
) -> anyhow::Result<String> {
    let mut html = String::with_capacity(template.len() * 2);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let (before, after) = rest.split_at(start);
        let end = after
            .find("}}")
            .ok_or_else(|| anyhow::anyhow!("unterminated template placeholder"))?;
        let key = &after[2..end];
        html.push_str(before);
        html.push_str(value(key).ok_or_else(|| anyhow::anyhow!("unknown placeholder {key}"))?);
        rest = &after[end + 2..];
    }
    html.push_str(rest);
    Ok(html)
}

/// The project logo as an attribute-safe SVG data URI.
pub(crate) fn favicon() -> String {
    let svg: String = LOGO
        .lines()
        .map(str::trim)
        .collect::<String>()
        .replace('"', "'")
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('<', "%3C")
        .replace('>', "%3E");
    format!("data:image/svg+xml,{svg}")
}

pub(crate) fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

// JSON is valid inside a non-executed <script> block as long as it cannot
// close the element or open a comment; escaping these keeps the JSON equivalent.
fn script_safe_json(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Extract the embedded archive data from a rendered page.
#[cfg(test)]
pub(crate) fn embedded_data(html: &str) -> serde_json::Value {
    let (_, data) = html
        .split_once(r#"<script id="archive-data" type="application/json">"#)
        .expect("archive data block");
    let (data, _) = data.split_once("</script>").expect("closed data block");
    serde_json::from_str(data).expect("valid archive data")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn page<'a>(source: &'a str, note: &'a str) -> Page<'a> {
        Page {
            source,
            query: gallery_title(source),
            generated: 0,
            live: false,
            items: vec![Item {
                id: "a",
                path: Some("images/a.png"),
                width: 2,
                height: 1,
                status: "keep",
                format: "png",
                kind: "still",
                bytes: 3,
                listing_url: Some(source),
                url: "https://example.com/a.png",
                page_url: Some("https://example.com/page"),
                page_title: Some("A page"),
                page_domain: Some("example.com"),
                snippet: Some("Around the image"),
                alt: Some("An alt text"),
                notes: vec![note],
                evaluation: None,
                ai: None,
                command: Some(similar_command("a")),
            }],
            similar: BTreeMap::new(),
        }
    }

    #[test]
    fn data_cannot_break_out_of_its_script_block() {
        let html = render(&page(
            "https://example.com/?text=%3C%2Fscript%3E",
            "</script><script>alert(1)</script>\u{2028}",
        ))
        .unwrap();
        assert!(!html.contains("<script>alert"));
        assert_eq!(html.matches("</script>").count(), 2);
        assert!(html.contains("<title>&lt;/script&gt; · Image archive</title>"));
        let data = embedded_data(&html);
        assert_eq!(
            data["items"][0]["notes"][0],
            "</script><script>alert(1)</script>\u{2028}"
        );
    }

    #[test]
    fn the_gallery_is_read_only_and_loads_nothing_remote() {
        let html = render(&page("https://example.com/", "")).unwrap();
        // The only URL-like text outside the embedded data is the SVG namespace;
        // every other link comes from the data at run time.
        let (before, after) = html
            .split_once(r#"<script id="archive-data" type="application/json">"#)
            .unwrap();
        let after = after.split_once("</script>").unwrap().1;
        let code = format!("{before}{after}");
        let mut rest = code.as_str();
        while let Some(start) = rest.find("http") {
            let tail = &rest[start..];
            if tail.starts_with("http://") || tail.starts_with("https://") {
                assert!(
                    tail.starts_with("http://www.w3.org/2000/svg"),
                    "unexpected URL: {}",
                    &tail[..tail.len().min(60)]
                );
            }
            rest = &rest[start + 4..];
        }
        assert!(html.contains("default-src 'none'"));
        assert!(
            !html.contains("connect-src"),
            "the page may not make requests"
        );
        for server_only in [
            "fetch(",
            "XMLHttpRequest",
            "X-Archive-Token",
            "yandex-server",
            "api/",
            "<form",
            "<dialog id=\"similar-dialog\"",
            "id=\"upload\"",
            "<link rel=\"stylesheet\"",
            "<script src",
            "@import",
        ] {
            assert!(!html.contains(server_only), "{server_only}");
        }
        // Local files are referenced by relative paths only.
        assert!(html.contains("img-src 'self' file: data: blob:"));
    }

    #[test]
    fn the_viewer_separates_the_source_page_from_the_yandex_listing() {
        let html = render(&page("https://example.com/?text=fox", "")).unwrap();
        let data = embedded_data(&html);
        let item = &data["items"][0];
        assert_eq!(item["page_url"], "https://example.com/page");
        assert_eq!(item["listing_url"], "https://example.com/?text=fox");
        assert_eq!(data["query"], "fox");
        // The script shows the page and the listing as separate links, and the
        // viewer's source button opens the page, never the listing.
        let script = SCRIPT;
        assert!(script.contains("'Source page', item.page_url"));
        assert!(script.contains("'Found on Yandex', item.listing_url"));
        assert!(script.contains("source.href = item.page_url"));
        assert!(!script.contains("item.source"));
        for field in ["page_title", "page_domain", "snippet", "alt"] {
            assert!(script.contains(&format!("item.{field}")), "{field}");
        }
    }

    #[test]
    fn upload_names_decode_into_a_title() {
        assert_eq!(
            gallery_title("upload:Red%20fox%C3%A9.png").as_deref(),
            Some("Similar to Red foxé.png")
        );
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
        assert_eq!(gallery_title("https://example.com/"), None);
    }

    #[test]
    fn only_the_hashed_script_can_execute() {
        let html = render(&page("https://example.com/", "")).unwrap();
        let (header, script) = html
            .split_once(r#"<script type="text/javascript">"#)
            .unwrap();
        let (script, _) = script.split_once("</script>").unwrap();
        let digest = STANDARD.encode(Sha256::digest(script.as_bytes()));
        assert!(header.contains(&format!("script-src 'sha256-{digest}'")));
        assert_eq!(html.matches("<script").count(), 2);
        assert_eq!(
            html.matches(r#"<script id="archive-data" type="application/json">"#)
                .count(),
            1
        );
        assert!(!html.contains("{{"));
        let icon = html
            .split(r#"<link rel="icon" type="image/svg+xml" href=""#)
            .nth(1)
            .unwrap();
        let icon = icon.split('"').next().unwrap();
        assert!(icon.starts_with("data:image/svg+xml,%3Csvg"));
        assert!(!icon.contains(['<', '>', '&']));
    }
}
