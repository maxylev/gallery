//! Page metadata: title, description, canonical and alternate URLs, OpenGraph,
//! Twitter cards and JSON-LD.

use serde_json::{Value, json};

use super::{AppState, data::excerpt, i18n::og_locale};

/// The image shown when a page is shared.
#[derive(Debug, Clone)]
pub struct OgImage {
    /// Absolute URL.
    pub url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub alt: Option<String>,
}

/// What a page says about itself.
#[derive(Debug, Clone)]
pub struct Meta {
    /// The complete `<title>`.
    pub title: String,
    pub description: String,
    /// Unprefixed path with query; `None` for pages without a canonical URL.
    pub canonical: Option<String>,
    pub indexable: bool,
    /// Also tell crawlers not to follow links (staff pages).
    pub nofollow: bool,
    pub og_type: &'static str,
    pub image: Option<OgImage>,
    pub jsonld: Vec<Value>,
    pub prev: Option<String>,
    pub next: Option<String>,
}

impl Meta {
    pub fn new(title: String, description: &str, canonical: Option<String>) -> Self {
        Self {
            title,
            description: excerpt(description, 160),
            canonical,
            indexable: true,
            nofollow: false,
            og_type: "website",
            image: None,
            jsonld: Vec::new(),
            prev: None,
            next: None,
        }
    }

    /// A page that search engines should not index (but may follow).
    pub fn noindex(title: String, description: &str) -> Self {
        Self {
            indexable: false,
            ..Self::new(title, description, None)
        }
    }
}

impl Meta {
    /// A staff page: `noindex, nofollow`.
    pub fn private(title: String, description: &str) -> Self {
        Self {
            nofollow: true,
            ..Self::noindex(title, description)
        }
    }
}

/// JSON for an inline `<script type="application/ld+json">`: `<`, `>`, `&` and
/// the line separators are escaped so the text can never end the element.
pub fn ld_script(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// The `<head>` data of a page, ready for the template.
pub fn head(s: &AppState, lang: &str, meta: &Meta) -> Value {
    let site = &s.site;
    let indexable = meta.indexable && !site.development;
    let robots = if indexable {
        "index, follow, max-image-preview:large"
    } else if site.development || meta.nofollow {
        "noindex, nofollow"
    } else {
        "noindex, follow"
    };
    let canonical = meta
        .canonical
        .as_deref()
        .filter(|_| meta.indexable)
        .map(|path| site.absolute(lang, path));
    let alternates: Vec<Value> = match (&meta.canonical, meta.indexable) {
        (Some(path), true) if site.langs.len() > 1 => site
            .langs
            .iter()
            .map(|l| json!({"lang": l, "href": site.absolute(l, path)}))
            .collect(),
        _ => Vec::new(),
    };
    let x_default = meta
        .canonical
        .as_deref()
        .filter(|_| meta.indexable && site.langs.len() > 1)
        .map(|path| site.absolute(site.default_lang, path));
    let other_locales: Vec<&str> = site
        .langs
        .iter()
        .filter(|l| **l != lang)
        .map(|l| og_locale(l))
        .collect();
    let twitter = s
        .config
        .site
        .twitter
        .as_deref()
        .map(|handle| format!("@{}", handle.trim_start_matches('@')));
    let image = meta.image.as_ref().map(|image| {
        json!({"url": image.url, "width": image.width, "height": image.height, "alt": image.alt})
    });
    json!({
        "title": meta.title,
        "description": meta.description,
        "robots": robots,
        "canonical": canonical,
        "alternates": alternates,
        "x_default": x_default,
        "og_type": meta.og_type,
        "og_locale": og_locale(lang),
        "og_locales": other_locales,
        "image": image,
        "twitter": twitter,
        "prev": meta.prev.as_deref().map(|p| site.absolute(lang, p)),
        "next": meta.next.as_deref().map(|p| site.absolute(lang, p)),
        "jsonld": meta.jsonld.iter().map(ld_script).collect::<Vec<_>>(),
    })
}

/// `WebSite` with a sitelinks search box.
pub fn website_ld(s: &AppState, lang: &str, name: &str, description: &str) -> Value {
    json!({
        "@context": "https://schema.org",
        "@type": "WebSite",
        "name": name,
        "description": description,
        "url": s.site.absolute(lang, "/"),
        "inLanguage": lang,
        "potentialAction": {
            "@type": "SearchAction",
            "target": {
                "@type": "EntryPoint",
                "urlTemplate": format!("{}?q={{search_term_string}}", s.site.absolute(lang, "/search")),
            },
            "query-input": "required name=search_term_string",
        },
    })
}

/// `BreadcrumbList` from (name, path) pairs; the last item has no link need but gets one.
pub fn breadcrumbs_ld(s: &AppState, lang: &str, crumbs: &[(String, String)]) -> Value {
    let items: Vec<Value> = crumbs
        .iter()
        .enumerate()
        .map(|(i, (name, path))| {
            json!({
                "@type": "ListItem",
                "position": i + 1,
                "name": name,
                "item": s.site.absolute(lang, path),
            })
        })
        .collect();
    json!({"@context": "https://schema.org", "@type": "BreadcrumbList", "itemListElement": items})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_ld_cannot_close_the_script_element() {
        let text = ld_script(&json!({"name": "</script><script>alert(1)</script> & \u{2028}"}));
        assert!(!text.contains("</"));
        assert!(!text.contains('<'));
        assert!(!text.contains('&'));
        assert!(!text.contains('\u{2028}'));
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert!(parsed["name"].as_str().unwrap().starts_with("</script>"));
    }
}
