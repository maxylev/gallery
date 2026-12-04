//! `robots.txt`, the sitemap index and the fixed-id-range sitemap shards.
//!
//! Shard `n` of `galleries`, `images` or `tags` lists the rows whose id lies in
//! `[n * 50000, (n + 1) * 50000)`, so shards never change membership. The
//! index lists `pages.xml` and every non-empty shard; beyond
//! `Options::max_shards_per_index` entries, further indexes are served as
//! `/sitemaps/index-{k}.xml` and all of them are named in `robots.txt`.
//! Responses go through the response cache like any other page.

use axum::{
    extract::{Path, State},
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use rusqlite::Connection;

use super::{
    AppState, WebError,
    data::{gallery_path, item_path, tag_path},
    i18n::rfc3339,
};
use crate::{
    db::sitemap::{self, shard_of},
    media,
};

const NAMESPACE: &str = "http://www.sitemaps.org/schemas/sitemap/0.9";
const IMAGE_NAMESPACE: &str = "http://www.google.com/schemas/sitemap-image/1.1";

fn xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && !matches!(c, '\n' | '\t' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

fn xml_response(body: String) -> Response {
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
}

fn tags_shard_has_rows(conn: &Connection, n: i64) -> anyhow::Result<bool> {
    let (start, end) = sitemap::shard_range(n);
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM tags WHERE id >= ?1 AND id < ?2 AND gallery_count > 0)",
        [start, end],
        |row| row.get(0),
    )?)
}

/// The names of all non-empty shards, `pages` first.
fn shard_names(conn: &Connection) -> anyhow::Result<Vec<String>> {
    let mut names = vec!["pages".to_owned()];
    for n in 0..=shard_of(sitemap::max_gallery_id(conn)?) {
        if sitemap::galleries_shard_has_rows(conn, n)? {
            names.push(format!("galleries-{n}"));
        }
    }
    for n in 0..=shard_of(sitemap::max_item_id(conn)?) {
        if sitemap::items_shard_has_rows(conn, n)? {
            names.push(format!("images-{n}"));
        }
    }
    for n in 0..=shard_of(sitemap::max_tag_id(conn)?) {
        if tags_shard_has_rows(conn, n)? {
            names.push(format!("tags-{n}"));
        }
    }
    Ok(names)
}

fn development_note(s: &AppState) -> String {
    if s.site.development {
        format!(
            "<!-- site.base_url ({}) points at this machine; set it to the public address so that search engines can use these URLs. -->\n",
            xml(&s.site.origin)
        )
    } else {
        String::new()
    }
}

fn index_document(s: &AppState, names: &[String]) -> String {
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{}<sitemapindex xmlns=\"{NAMESPACE}\">\n",
        development_note(s)
    );
    for name in names {
        out.push_str(&format!(
            "<sitemap><loc>{}/sitemaps/{name}.xml</loc></sitemap>\n",
            xml(&s.site.origin)
        ));
    }
    out.push_str("</sitemapindex>\n");
    out
}

/// The index files: `/sitemap.xml` and `/sitemaps/index-{k}.xml`, each holding one chunk of `names`.
fn chunks(s: &AppState, names: Vec<String>) -> Vec<Vec<String>> {
    let size = s.options.max_shards_per_index.max(1);
    names.chunks(size).map(<[String]>::to_vec).collect()
}

/// `/sitemap.xml`
pub async fn index(State(s): State<AppState>) -> Result<Response, WebError> {
    let names = s.blocking(|db| db.read(shard_names)).await?;
    let chunk = chunks(&s, names).into_iter().next().unwrap_or_default();
    Ok(xml_response(index_document(&s, &chunk)))
}

/// `/sitemaps/{name}.xml`
pub async fn shard(
    State(s): State<AppState>,
    Path(file): Path<String>,
) -> Result<Response, WebError> {
    let Some(name) = file.strip_suffix(".xml") else {
        return Err(WebError::NotFound);
    };
    let (kind, number) = match name.split_once('-') {
        Some((kind, number))
            if !number.is_empty()
                && number.len() <= 12
                && number.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (kind, number.parse::<i64>().map_err(|_| WebError::NotFound)?)
        }
        None if name == "pages" => ("pages", 0),
        _ => return Err(WebError::NotFound),
    };
    let origin = s.site.origin.clone();
    let note = development_note(&s);
    let header = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{note}");
    let body = match kind {
        "pages" => {
            let mut out = format!("{header}<urlset xmlns=\"{NAMESPACE}\">\n");
            for path in ["/", "/galleries", "/images", "/tags"] {
                out.push_str(&format!(
                    "<url><loc>{}</loc></url>\n",
                    xml(&format!("{origin}{path}"))
                ));
            }
            out.push_str("</urlset>\n");
            out
        }
        "galleries" => {
            let rows = s
                .blocking(move |db| db.read(|c| sitemap::galleries(c, number)))
                .await?;
            if rows.is_empty() {
                return Err(WebError::NotFound);
            }
            let mut out = format!("{header}<urlset xmlns=\"{NAMESPACE}\">\n");
            for row in rows {
                out.push_str(&format!(
                    "<url><loc>{}</loc><lastmod>{}</lastmod></url>\n",
                    xml(&format!("{origin}{}", gallery_path(&row.slug))),
                    rfc3339(row.updated_at)
                ));
            }
            out.push_str("</urlset>\n");
            out
        }
        "images" => {
            let rows = s
                .blocking(move |db| db.read(|c| sitemap::items(c, number)))
                .await?;
            if rows.is_empty() {
                return Err(WebError::NotFound);
            }
            let mut out = format!(
                "{header}<urlset xmlns=\"{NAMESPACE}\" xmlns:image=\"{IMAGE_NAMESPACE}\">\n"
            );
            for row in rows {
                let Some(extension) = media::extension(&row.mime) else {
                    continue;
                };
                let Ok(original) = media::original_path(&row.sha256, extension) else {
                    continue;
                };
                let title = row.title.as_deref().filter(|t| !t.trim().is_empty());
                let path = item_path(&row.gallery_slug, &row.key, title);
                out.push_str(&format!(
                    "<url><loc>{}</loc><lastmod>{}</lastmod><image:image><image:loc>{}</image:loc>",
                    xml(&format!("{origin}{path}")),
                    rfc3339(row.added_at),
                    xml(&format!("{origin}/{original}")),
                ));
                if let Some(title) = title {
                    out.push_str(&format!("<image:title>{}</image:title>", xml(title)));
                }
                out.push_str("</image:image></url>\n");
            }
            out.push_str("</urlset>\n");
            out
        }
        "tags" => {
            let rows = s
                .blocking(move |db| db.read(|c| sitemap::tags(c, number)))
                .await?;
            if rows.is_empty() {
                return Err(WebError::NotFound);
            }
            let mut out = format!("{header}<urlset xmlns=\"{NAMESPACE}\">\n");
            for row in rows {
                out.push_str(&format!(
                    "<url><loc>{}</loc></url>\n",
                    xml(&format!("{origin}{}", tag_path(&row.slug)))
                ));
            }
            out.push_str("</urlset>\n");
            out
        }
        "index" => {
            let names = s.blocking(|db| db.read(shard_names)).await?;
            let chunk = chunks(&s, names)
                .into_iter()
                .nth(usize::try_from(number).unwrap_or(usize::MAX))
                .filter(|_| number >= 1)
                .ok_or(WebError::NotFound)?;
            index_document(&s, &chunk)
        }
        _ => return Err(WebError::NotFound),
    };
    Ok(xml_response(body))
}

/// `/robots.txt`
pub async fn robots(State(s): State<AppState>) -> Result<Response, WebError> {
    let mut out = String::new();
    if s.site.development {
        out.push_str(
            "# site.base_url points at this machine, so crawling is disabled.\n# Set site.base_url to the public address to allow it.\nUser-agent: *\nDisallow: /\n",
        );
    } else {
        out.push_str("User-agent: *\nAllow: /\n");
        out.push_str("Disallow: /api/\nDisallow: /v\nDisallow: /lang/\n");
        for lang in &s.site.langs {
            let prefix = s.site.prefix(lang);
            out.push_str(&format!("Disallow: {prefix}/search\n"));
        }
        for line in &s.config.site.robots_extra {
            out.push_str(line.trim());
            out.push('\n');
        }
    }
    let names = s.blocking(|db| db.read(shard_names)).await?;
    let count = chunks(&s, names).len().max(1);
    out.push_str(&format!("\nSitemap: {}/sitemap.xml\n", s.site.origin));
    for k in 1..count {
        out.push_str(&format!(
            "Sitemap: {}/sitemaps/index-{k}.xml\n",
            s.site.origin
        ));
    }
    let mut response = out.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_text_is_escaped() {
        assert_eq!(xml("a&b<c>\"d'\u{1}"), "a&amp;b&lt;c&gt;&quot;d&apos;");
    }
}
