//! Router-level tests: requests go through the whole stack against a temporary database.

use std::{io::Cursor, net::SocketAddr};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use serde_json::Value;
use tower::ServiceExt;

mod staff;

use super::{AppState, Options, app};
use crate::{
    config::Config,
    db::{
        Db, Page,
        galleries::{self, Gallery, GalleryPatch, GalleryStatus, NewGallery},
        images::{self, Ai, NewImage},
        items::{self, ItemPatch, ItemStatus, ItemView, NewItem},
        tags::{self, TagSource},
    },
    media::{FileRules, MediaStore, ProcessOptions, THUMB_WIDTHS},
};

const BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120 Safari/537.36";
const SITE: &str = "https://pics.example.test";

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    state: AppState,
    app: Router,
    media: MediaStore,
    fox: Gallery,
    items: Vec<ItemView>,
}

fn base_config(dir: &std::path::Path) -> Config {
    let mut config = Config {
        data_dir: dir.to_owned(),
        ..Config::default()
    };
    config.site.base_url = SITE.into();
    config.site.name = "Pics".into();
    config.site.items_per_page = 2;
    config.server.rate_limit.pages_per_minute = 0;
    config.server.rate_limit.api_per_minute = 0;
    config.server.rate_limit.beacon_per_minute = 0;
    config
}

fn png(seed: u8, width: u32, height: u32) -> Vec<u8> {
    let picture = RgbImage::from_fn(width, height, |x, y| {
        Rgb([seed, (x % 251) as u8, (y % 251) as u8])
    });
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(picture)
        .write_to(&mut out, ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

/// Store a real picture and add it to `gallery`.
fn add_picture(
    db: &Db,
    media: &MediaStore,
    gallery: &Gallery,
    seed: u8,
    (width, height): (u32, u32),
    status: ItemStatus,
) -> ItemView {
    let options = ProcessOptions {
        max_pixels: 100_000_000,
        reencode: false,
    };
    let processed =
        crate::media::process(&png(seed, width, height), &FileRules::default(), options).unwrap();
    media.save(&processed, options.max_pixels).unwrap();
    db.write(|tx| {
        let (image, _) = images::insert(
            tx,
            &NewImage {
                sha256: processed.sha256.clone(),
                mime: processed.info.mime.to_owned(),
                width,
                height,
                bytes: processed.bytes.len() as i64,
                kind: crate::media::ImageType::Still,
            },
        )?;
        let mut new = NewItem::new(
            gallery.id,
            image.id,
            format!("https://img.example.net/{seed}.png"),
        );
        new.status = status;
        new.page_url = Some(format!("https://blog.example.org/post/{seed}"));
        new.page_domain = Some("blog.example.org".into());
        new.page_title = Some(format!("Post number {seed}"));
        new.snippet = Some(format!("Snippet about picture {seed}"));
        Ok(items::insert(tx, &new)?.view().clone())
    })
    .unwrap()
}

fn fixture_with(tweak: impl FnOnce(&mut Config), options: Options) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(dir.path());
    tweak(&mut config);
    let db = Db::open(dir.path()).unwrap();
    let media = MediaStore::new(dir.path());
    let fox = db
        .write(|tx| {
            let mut new = NewGallery::new("Red Fox");
            new.description = "Foxes in the snow and the forest, photographed in winter.".into();
            let gallery = galleries::create(tx, &new)?;
            tags::set_gallery_tags(tx, gallery.id, &["Fox".into(), "Snow".into()])?;
            Ok(gallery)
        })
        .unwrap();
    let mut items_added = Vec::new();
    for seed in 0..5u8 {
        let size = if seed == 0 { (800, 600) } else { (100, 80) };
        items_added.push(add_picture(&db, &media, &fox, seed, size, ItemStatus::Keep));
    }
    // Titles: staff, AI, page title (default), alt, and nothing but the page title removed.
    db.write(|tx| {
        items::update(
            tx,
            items_added[0].item.id,
            &ItemPatch {
                title: Some(Some("A fox in the snow".into())),
                description: Some(Some("A red fox walks through fresh snow.".into())),
                tags: Some(vec!["fox".into(), "winter".into()]),
                ..ItemPatch::default()
            },
        )?;
        images::set_ai(
            tx,
            items_added[1].image.id,
            &Ai {
                status: images::AiStatus::Done,
                title: Some("Fox under a tree".into()),
                ..Ai::default()
            },
        )?;
        tx.execute(
            "UPDATE items SET page_title = NULL WHERE id = ?1",
            [items_added[3].item.id],
        )?;
        tx.execute(
            "UPDATE items SET alt = 'Fox sleeping' WHERE id = ?1",
            [items_added[3].item.id],
        )?;
        tx.execute(
            "UPDATE items SET page_title = NULL, snippet = NULL WHERE id = ?1",
            [items_added[4].item.id],
        )?;
        Ok(())
    })
    .unwrap();
    add_picture(&db, &media, &fox, 9, (100, 80), ItemStatus::Review);
    let state = AppState::with_options(config, db, options).unwrap();
    let app = app(state.clone());
    Fixture {
        dir,
        state,
        app,
        media,
        fox,
        items: items_added,
    }
}

fn fixture() -> Fixture {
    fixture_with(|_| {}, Options::default())
}

async fn send(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    let mut has_host = false;
    let mut has_agent = false;
    for (name, value) in headers {
        has_host |= name.eq_ignore_ascii_case("host");
        has_agent |= name.eq_ignore_ascii_case("user-agent");
        builder = builder.header(*name, *value);
    }
    if !has_host {
        builder = builder.header(header::HOST, "pics.example.test");
    }
    if !has_agent {
        builder = builder.header(header::USER_AGENT, BROWSER);
    }
    let mut request = builder.body(Body::from(body.to_owned())).unwrap();
    request.extensions_mut().insert(ConnectInfo::<SocketAddr>(
        "203.0.113.5:4000".parse().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: to_bytes(body, 64 * 1024 * 1024).await.unwrap().to_vec(),
    }
}

async fn get(app: &Router, path: &str) -> Reply {
    send(app, Method::GET, path, &[], "").await
}

async fn get_with(app: &Router, path: &str, headers: &[(&str, &str)]) -> Reply {
    send(app, Method::GET, path, headers, "").await
}

fn ld_blocks(html: &str) -> Vec<Value> {
    html.split("<script type=\"application/ld+json\">")
        .skip(1)
        .map(|rest| serde_json::from_str(rest.split("</script>").next().unwrap()).unwrap())
        .collect()
}

fn assert_no_inline_code(html: &str) {
    assert!(!html.contains(" style=\""), "inline style attribute");
    assert!(!html.contains("<style"), "inline style element");
    for chunk in html.split("<script").skip(1) {
        let tag = chunk.split('>').next().unwrap();
        assert!(
            tag.contains("src=")
                || tag.contains("application/ld+json")
                || tag.contains("application/json"),
            "inline script: <script{tag}>"
        );
    }
    assert!(!html.contains(" onclick="));
}

fn key_path(fx: &Fixture, index: usize) -> String {
    format!("/g/{}/{}", fx.fox.slug, fx.items[index].item.key)
}

#[tokio::test]
async fn the_home_page_is_a_search_box_with_complete_metadata() {
    let fx = fixture();
    let reply = get(&fx.app, "/").await;
    assert_eq!(reply.status, StatusCode::OK);
    let html = reply.text();
    assert!(html.contains("<html lang=\"en\" dir=\"ltr\">"));
    assert!(html.contains(
        "<form class=\"search search-hero\" role=\"search\" action=\"/search\" method=\"get\">"
    ));
    assert!(html.contains("name=\"q\""));
    assert!(html.contains("<title>Pics</title>"));
    assert!(html.contains(&format!("<link rel=\"canonical\" href=\"{SITE}/\">")));
    for lang in ["en", "es", "hi", "ar", "ja", "ko", "ru"] {
        assert!(
            html.contains(&format!("hreflang=\"{lang}\"")),
            "hreflang {lang}"
        );
    }
    assert!(html.contains("hreflang=\"x-default\" href=\"https://pics.example.test/\""));
    assert!(html.contains("href=\"https://pics.example.test/es/\""));
    assert!(html.contains("property=\"og:site_name\" content=\"Pics\""));
    assert!(html.contains("name=\"twitter:card\""));
    assert!(html.contains("content=\"index, follow"));
    let ld = ld_blocks(&html);
    assert_eq!(ld[0]["@type"], "WebSite");
    assert_eq!(ld[0]["potentialAction"]["@type"], "SearchAction");
    assert_no_inline_code(&html);
    assert!(reply.header("vary").contains("Accept-Language"));
    assert_eq!(reply.header("content-language"), "en");
}

#[tokio::test]
async fn security_headers_are_on_every_kind_of_response() {
    let fx = fixture();
    for path in ["/", "/g/nope", "/api/v1/tags", "/robots.txt", "/healthz"] {
        let reply = get(&fx.app, path).await;
        let csp = reply.header("content-security-policy");
        assert!(csp.contains("default-src 'self'"), "{path}: {csp}");
        assert!(!csp.contains("unsafe-inline"), "{path}");
        assert!(csp.contains("frame-ancestors 'none'"));
        assert_eq!(reply.header("x-content-type-options"), "nosniff", "{path}");
        assert_eq!(
            reply.header("referrer-policy"),
            "strict-origin-when-cross-origin"
        );
        assert!(reply.headers.contains_key("permissions-policy"));
        assert!(
            reply
                .header("strict-transport-security")
                .contains("max-age"),
            "https base_url"
        );
    }
}

#[tokio::test]
async fn csp_extras_are_merged_into_the_directives() {
    let fx = fixture_with(
        |c| {
            c.site.csp.insert(
                "script-src".into(),
                vec!["'self'".into(), "https://stats.example".into()],
            );
            c.site
                .csp
                .insert("connect-src".into(), vec!["https://stats.example".into()]);
        },
        Options::default(),
    );
    let reply = get(&fx.app, "/").await;
    let csp = reply.header("content-security-policy");
    assert!(
        csp.contains("; script-src 'self' https://stats.example;"),
        "{csp}"
    );
    assert!(
        csp.ends_with("; connect-src https://stats.example"),
        "{csp}"
    );
    for directive in ["script-src", "connect-src", "default-src", "img-src"] {
        assert_eq!(csp.matches(&format!("{directive} ")).count(), 1, "{csp}");
    }
}

#[tokio::test]
async fn gallery_pages_are_paginated_and_carry_metadata() {
    let fx = fixture();
    let reply = get(&fx.app, "/g/red-fox").await;
    assert_eq!(reply.status, StatusCode::OK);
    let html = reply.text();
    assert!(html.contains("<h1>Red Fox</h1>"));
    assert!(html.contains(&format!(
        "<link rel=\"canonical\" href=\"{SITE}/g/red-fox\">"
    )));
    assert!(html.contains("rel=\"next\" href=\"https://pics.example.test/g/red-fox?page=2\""));
    assert!(!html.contains("rel=\"prev\" href"));
    assert!(html.contains("property=\"og:image\" content=\"https://pics.example.test/thumbs/"));
    assert!(html.contains("property=\"og:image:width\""));
    assert!(html.contains("og:type\" content=\"website\""));
    // Tiles: dimensions against layout shift, srcset, lazy loading after the first row.
    assert!(html.contains("srcset=\"/thumbs/"));
    assert!(html.contains("width=\"320\" height=\"240\""));
    assert!(html.contains("fetchpriority=\"high\""));
    assert!(html.contains("decoding=\"async\""));
    assert!(html.contains("data-viewer"));
    assert!(html.contains("data-view=\"g:"));
    let ld = ld_blocks(&html);
    assert_eq!(ld[0]["@type"][1], "ImageGallery");
    assert_eq!(ld[0]["mainEntity"]["@type"], "ItemList");
    assert_eq!(ld[0]["mainEntity"]["numberOfItems"], 5);
    assert_eq!(ld[1]["@type"], "BreadcrumbList");
    assert_no_inline_code(&html);

    let second = get(&fx.app, "/g/red-fox?page=2").await.text();
    assert!(second.contains("rel=\"prev\" href=\"https://pics.example.test/g/red-fox\""));
    assert!(second.contains("rel=\"next\" href=\"https://pics.example.test/g/red-fox?page=3\""));
    assert!(second.contains("canonical\" href=\"https://pics.example.test/g/red-fox?page=2\""));
    let third = get(&fx.app, "/g/red-fox?page=3").await.text();
    assert!(!third.contains("rel=\"next\" href"));
    assert_eq!(
        get(&fx.app, "/g/red-fox?page=4").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&fx.app, "/g/red-fox?page=abc").await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(&fx.app, "/g/red-fox?page=0").await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(&fx.app, "/g/red-fox?page=99999").await.status,
        StatusCode::NOT_FOUND
    );
    // The review item is never listed.
    assert!(!html.contains("Post number 9"));
}

#[tokio::test]
async fn hidden_galleries_and_review_items_are_not_public() {
    let fx = fixture();
    let (hidden, review_key) = {
        let db = &fx.state.db;
        let hidden = db
            .write(|tx| {
                let mut new = NewGallery::new("Secret");
                new.status = GalleryStatus::Hidden;
                galleries::create(tx, &new)
            })
            .unwrap();
        let item = add_picture(db, &fx.media, &hidden, 40, (100, 80), ItemStatus::Keep);
        let review = db
            .read(|c| items::list(c, fx.fox.id, Some(ItemStatus::Review), Page::first(5)))
            .unwrap()
            .items[0]
            .item
            .key
            .clone();
        let _ = item;
        (hidden, review)
    };
    assert_eq!(
        get(&fx.app, &format!("/g/{}", hidden.slug)).await.status,
        StatusCode::NOT_FOUND
    );
    let item_key = fx
        .state
        .db
        .read(|c| items::list(c, hidden.id, None, Page::first(1)))
        .unwrap()
        .items[0]
        .item
        .key
        .clone();
    assert_eq!(
        get(&fx.app, &format!("/g/{}/{item_key}", hidden.slug))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&fx.app, &format!("/g/red-fox/{review_key}"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&fx.app, &format!("/api/v1/galleries/{}", hidden.slug))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let sitemap = get(&fx.app, "/sitemaps/galleries-0.xml").await.text();
    assert!(!sitemap.contains("secret"));
    let search = get(&fx.app, "/search?q=secret").await.text();
    assert!(!search.contains("/g/secret"));
}

#[tokio::test]
async fn image_pages_redirect_to_the_canonical_url_and_describe_the_image() {
    let fx = fixture();
    let bare = key_path(&fx, 0);
    let reply = get(&fx.app, &bare).await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    let canonical = format!("{bare}-a-fox-in-the-snow");
    assert_eq!(reply.header("location"), canonical);
    assert_eq!(
        get(&fx.app, &format!("{bare}-wrong-words"))
            .await
            .header("location"),
        canonical
    );
    let spanish = get(&fx.app, &format!("/es{bare}")).await;
    assert_eq!(spanish.header("location"), format!("/es{canonical}"));

    let reply = get(&fx.app, &canonical).await;
    assert_eq!(reply.status, StatusCode::OK);
    let html = reply.text();
    assert!(html.contains("<h1>A fox in the snow</h1>"));
    assert!(html.contains("<title>A fox in the snow – Pics</title>"));
    assert!(html.contains("fetchpriority=\"high\""));
    assert!(html.contains("width=\"800\" height=\"600\""));
    assert!(html.contains("A red fox walks through fresh snow."));
    assert!(html.contains(
        "href=\"https://blog.example.org/post/0\" rel=\"nofollow noopener ugc\" target=\"_blank\""
    ));
    assert!(html.contains("blog.example.org"));
    assert!(html.contains("Post number 0"));
    assert!(html.contains("Snippet about picture 0"));
    assert!(html.contains("download>Download original"));
    assert!(html.contains("rel=\"next\" class=\"neighbor"));
    assert!(html.contains("<a class=\"chip\" href=\"/tags/fox\">Fox</a>"));
    assert!(html.contains("og:type\" content=\"article\""));
    assert!(html.contains(&format!("canonical\" href=\"{SITE}{canonical}\"")));
    assert!(html.contains("data-view=\"i:"));
    let ld = ld_blocks(&html);
    let image = &ld[0];
    assert_eq!(image["@type"], "ImageObject");
    for field in [
        "contentUrl",
        "thumbnailUrl",
        "caption",
        "width",
        "height",
        "encodingFormat",
        "isPartOf",
        "keywords",
    ] {
        assert!(!image[field].is_null(), "{field}");
    }
    assert_eq!(image["encodingFormat"], "image/png");
    assert!(
        image["contentUrl"]
            .as_str()
            .unwrap()
            .starts_with("https://pics.example.test/media/")
    );
    assert_eq!(ld[1]["@type"], "BreadcrumbList");
    assert_eq!(ld[1]["itemListElement"].as_array().unwrap().len(), 4);
    assert_no_inline_code(&html);
    assert_eq!(
        get(&fx.app, "/g/red-fox/ffffffffffff").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&fx.app, "/g/red-fox/not-a-key").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn titles_fall_back_from_staff_to_ai_to_page_to_alt_to_the_gallery() {
    let fx = fixture();
    let title_of = |html: &str| -> String {
        html.split("<h1>")
            .nth(1)
            .unwrap()
            .split("</h1>")
            .next()
            .unwrap()
            .to_owned()
    };
    let expected = [
        "A fox in the snow",
        "Fox under a tree",
        "Post number 2",
        "Fox sleeping",
        "Red Fox #5",
    ];
    for (index, want) in expected.iter().enumerate() {
        let item = &fx.items[index].item;
        let path = format!("/api/v1/galleries/red-fox/items/{}", item.key);
        let json = get(&fx.app, &path).await.json();
        let page_path = json["item"]["path"].as_str().unwrap().to_owned();
        let html = get(&fx.app, &page_path).await.text();
        assert_eq!(title_of(&html), *want, "item {index}");
    }
}

#[tokio::test]
async fn media_is_served_only_for_validated_paths() {
    let fx = fixture();
    let image = &fx.items[0].image;
    let original = image.media_path().unwrap();
    let reply = get(&fx.app, &format!("/{original}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), "image/png");
    assert_eq!(
        reply.header("cache-control"),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(
        reply.header("content-security-policy"),
        "default-src 'none'; sandbox"
    );
    assert_eq!(reply.header("x-content-type-options"), "nosniff");
    assert_eq!(reply.header("cross-origin-resource-policy"), "same-site");
    assert_eq!(reply.header("etag"), format!("\"{}\"", image.sha256));
    assert!(reply.headers.contains_key(header::LAST_MODIFIED));
    assert_eq!(&reply.body[..4], b"\x89PNG");

    let not_modified = get_with(
        &fx.app,
        &format!("/{original}"),
        &[("if-none-match", &format!("\"{}\"", image.sha256))],
    )
    .await;
    assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);
    let partial = get_with(&fx.app, &format!("/{original}"), &[("range", "bytes=0-7")]).await;
    assert_eq!(partial.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(partial.body.len(), 8);
    assert_eq!(partial.header("accept-ranges"), "bytes");

    let thumb = get(
        &fx.app,
        &format!("/{}", image.thumb_path(THUMB_WIDTHS[0]).unwrap()),
    )
    .await;
    assert_eq!(thumb.status, StatusCode::OK);
    assert_eq!(thumb.header("content-type"), "image/jpeg");
    assert_eq!(
        thumb.header("content-security-policy"),
        "default-src 'none'; sandbox"
    );

    let sha = &image.sha256;
    let bad = [
        "/media/../yandex.db".to_owned(),
        "/media/%2e%2e/yandex.db".to_owned(),
        "/media/..%2fyandex.db".to_owned(),
        format!("/media/{}/{}/../../../yandex.db", &sha[..2], &sha[2..4]),
        format!("/media/{}/{}/{sha}.svg", &sha[..2], &sha[2..4]),
        format!("/media/{}/{}/{sha}.png.bak", &sha[..2], &sha[2..4]),
        format!("/media/00/00/{sha}.png"),
        format!(
            "/media/{}/{}/{}.png",
            &sha[..2],
            &sha[2..4],
            sha.to_uppercase()
        ),
        format!("/media/{}/{}/{sha}.PNG", &sha[..2], &sha[2..4]),
        format!("/thumbs/{}/{}/{sha}-100.jpg", &sha[..2], &sha[2..4]),
        format!("/thumbs/{}/{}/{sha}-320.png", &sha[..2], &sha[2..4]),
        format!("/thumbs/{}/{}/{sha}-0320.jpg", &sha[..2], &sha[2..4]),
        "/media/".to_owned(),
        "/thumbs/..".to_owned(),
        "/media/ab/cd/ef".to_owned(),
    ];
    for path in bad {
        let reply = get(&fx.app, &path).await;
        assert!(
            reply.status == StatusCode::NOT_FOUND || reply.status == StatusCode::BAD_REQUEST,
            "{path} -> {}",
            reply.status
        );
        assert!(!reply.text().contains("SQLite"), "{path}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_in_the_media_tree_are_never_followed() {
    let fx = fixture();
    let secret = fx.dir.path().join("secret.txt");
    std::fs::write(&secret, "top secret").unwrap();
    let sha = "ab".repeat(32);
    let dirs = fx.dir.path().join("media/ab/ab");
    std::fs::create_dir_all(&dirs).unwrap();
    std::os::unix::fs::symlink(&secret, dirs.join(format!("{sha}.png"))).unwrap();
    let reply = get(&fx.app, &format!("/media/ab/ab/{sha}.png")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(!reply.text().contains("top secret"));
    // A symlinked directory is refused too.
    let sha = "cd".repeat(32);
    let target = fx.dir.path().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join(format!("{sha}.png")), "leak").unwrap();
    std::fs::create_dir_all(fx.dir.path().join("media/cd")).unwrap();
    std::os::unix::fs::symlink(&target, fx.dir.path().join("media/cd/cd")).unwrap();
    let reply = get(&fx.app, &format!("/media/cd/cd/{sha}.png")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn static_files_are_fingerprinted_and_immutable() {
    let fx = fixture();
    let html = get(&fx.app, "/").await.text();
    let css = html
        .split("href=\"")
        .map(|s| s.split('"').next().unwrap())
        .find(|h| h.ends_with("css/site.css"))
        .unwrap()
        .to_owned();
    let reply = get(&fx.app, &css).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("cache-control"),
        "public, max-age=31536000, immutable"
    );
    assert!(reply.header("content-type").starts_with("text/css"));
    // An old fingerprint redirects to the current file; an unknown file is 404.
    let stale = css.replacen(fx.state.assets.fingerprint(), "000000000000", 1);
    let redirect = get(&fx.app, &stale).await;
    assert_eq!(redirect.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redirect.header("location"), css);
    let unknown = format!("/static/{}/js/nope.js", fx.state.assets.fingerprint());
    assert_eq!(get(&fx.app, &unknown).await.status, StatusCode::NOT_FOUND);
    for path in [
        "js/theme.js",
        "js/app.js",
        "js/suggest.js",
        "js/viewer.js",
        "img/logo.svg",
        "css/theme.css",
    ] {
        let url = fx.state.assets.url(path).unwrap();
        assert_eq!(get(&fx.app, &url).await.status, StatusCode::OK, "{path}");
    }
    let favicon = get(&fx.app, "/favicon.ico").await;
    assert_eq!(favicon.status, StatusCode::OK);
    assert_eq!(favicon.header("content-type"), "image/svg+xml");
    let manifest = get(&fx.app, "/manifest.webmanifest").await.json();
    assert_eq!(manifest["name"], "Pics");
}

#[tokio::test]
async fn robots_and_sitemaps_follow_the_contract() {
    let fx = fixture();
    let robots = get(&fx.app, "/robots.txt").await.text();
    assert!(robots.contains("User-agent: *\nAllow: /\n"));
    for line in [
        "Disallow: /api/",
        "Disallow: /v\n",
        "Disallow: /search",
        "Disallow: /es/search",
    ] {
        assert!(robots.contains(line), "{line}\n{robots}");
    }
    assert!(
        !robots.contains("admin"),
        "robots.txt must not reveal the admin path\n{robots}"
    );
    assert!(robots.contains(&format!("Sitemap: {SITE}/sitemap.xml")));

    let index = get(&fx.app, "/sitemap.xml").await;
    assert_eq!(index.status, StatusCode::OK);
    assert!(index.header("content-type").starts_with("application/xml"));
    let index = index.text();
    for name in ["pages", "galleries-0", "images-0", "tags-0"] {
        assert!(
            index.contains(&format!("<loc>{SITE}/sitemaps/{name}.xml</loc>")),
            "{name}\n{index}"
        );
    }
    let galleries = get(&fx.app, "/sitemaps/galleries-0.xml").await.text();
    assert!(galleries.contains(&format!("<loc>{SITE}/g/red-fox</loc><lastmod>")));
    let images = get(&fx.app, "/sitemaps/images-0.xml").await.text();
    assert!(images.contains("xmlns:image="));
    assert!(images.contains(&format!(
        "<loc>{SITE}/g/red-fox/{}-a-fox-in-the-snow</loc>",
        fx.items[0].item.key
    )));
    assert!(images.contains(&format!("<image:loc>{SITE}/media/")));
    assert!(images.contains("<image:title>A fox in the snow</image:title>"));
    assert!(
        !images.contains("Post number 9"),
        "review items are not listed"
    );
    assert_eq!(images.matches("<url>").count(), 5);
    let tags = get(&fx.app, "/sitemaps/tags-0.xml").await.text();
    assert!(tags.contains(&format!("<loc>{SITE}/tags/fox</loc>")));
    let pages = get(&fx.app, "/sitemaps/pages.xml").await.text();
    assert!(pages.contains(&format!("<loc>{SITE}/galleries</loc>")));
    for path in [
        "/sitemaps/galleries-9.xml",
        "/sitemaps/images-x.xml",
        "/sitemaps/other-0.xml",
        "/sitemaps/galleries-0",
        "/sitemaps/index-1.xml",
        "/sitemaps/index-0.xml",
    ] {
        assert_eq!(
            get(&fx.app, path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert!(
        get(&fx.app, "/sitemaps/galleries-0.xml")
            .await
            .headers
            .contains_key("etag")
    );
}

#[tokio::test]
async fn sitemap_indexes_split_and_far_shards_are_listed() {
    let fx = fixture_with(
        |_| {},
        Options {
            max_shards_per_index: 2,
        },
    );
    // Rows far apart in id land in different fixed-range shards.
    fx.state
        .db
        .write(|tx| {
            tx.execute(
                "INSERT INTO galleries (id, slug, title, status, item_count, created_at, updated_at)
                 VALUES (120000, 'far', 'Far', 'public', 1, 0, 0)",
                [],
            )?;
            tx.execute(
                "UPDATE items SET id = 60000 WHERE id = ?1",
                [fx.items[4].item.id],
            )?;
            Ok(())
        })
        .unwrap();
    fx.state.cache.refresh(&fx.state.db);
    let first = get(&fx.app, "/sitemap.xml").await.text();
    assert_eq!(first.matches("<sitemap>").count(), 2, "{first}");
    let second = get(&fx.app, "/sitemaps/index-1.xml").await.text();
    assert_eq!(second.matches("<sitemap>").count(), 2, "{second}");
    let third = get(&fx.app, "/sitemaps/index-2.xml").await.text();
    assert_eq!(third.matches("<sitemap>").count(), 2, "{third}");
    assert_eq!(
        get(&fx.app, "/sitemaps/index-3.xml").await.status,
        StatusCode::NOT_FOUND
    );
    let all = format!("{first}{second}{third}");
    for name in [
        "pages",
        "galleries-0",
        "galleries-2",
        "images-0",
        "images-1",
        "tags-0",
    ] {
        assert!(all.contains(&format!("/sitemaps/{name}.xml")), "{name}");
    }
    let far = get(&fx.app, "/sitemaps/galleries-2.xml").await.text();
    assert!(far.contains("/g/far"));
    assert!(
        !get(&fx.app, "/sitemaps/galleries-0.xml")
            .await
            .text()
            .contains("/g/far")
    );
    assert!(
        get(&fx.app, "/sitemaps/images-1.xml")
            .await
            .text()
            .contains(&fx.items[4].item.key)
    );
    let robots = get(&fx.app, "/robots.txt").await.text();
    assert!(robots.contains(&format!("Sitemap: {SITE}/sitemap.xml")));
    assert!(robots.contains(&format!("Sitemap: {SITE}/sitemaps/index-1.xml")));
    assert!(robots.contains(&format!("Sitemap: {SITE}/sitemaps/index-2.xml")));
}

#[tokio::test]
async fn a_local_base_url_disables_indexing() {
    let fx = fixture_with(
        |c| c.site.base_url = "http://localhost:8787".into(),
        Options::default(),
    );
    let robots = get_with(&fx.app, "/robots.txt", &[("host", "localhost:8787")])
        .await
        .text();
    assert!(robots.contains("User-agent: *\nDisallow: /\n"), "{robots}");
    let html = get_with(&fx.app, "/", &[("host", "192.168.1.9:8787")]).await;
    assert_eq!(html.status, StatusCode::OK, "no host check in development");
    assert!(html.text().contains("content=\"noindex, nofollow\""));
    let sitemap = get_with(&fx.app, "/sitemap.xml", &[("host", "localhost")])
        .await
        .text();
    assert!(sitemap.contains("<!-- site.base_url"));
}

#[tokio::test]
async fn languages_are_prefixed_and_negotiated() {
    let fx = fixture();
    // Browsers with a preference are sent to the prefixed URL.
    let reply = get_with(
        &fx.app,
        "/g/red-fox?page=2",
        &[("accept-language", "es-MX,es;q=0.9,en;q=0.5")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert_eq!(reply.header("location"), "/es/g/red-fox?page=2");
    assert!(reply.header("vary").contains("Accept-Language"));
    assert!(reply.header("vary").contains("Cookie"));
    let home = get_with(&fx.app, "/", &[("accept-language", "ru")]).await;
    assert_eq!(home.header("location"), "/ru/");
    // The default language, unknown languages and equal preferences stay put.
    for accept in ["en-US,en;q=0.9", "fr", "en;q=0.9,es;q=0.1", "*"] {
        let reply = get_with(&fx.app, "/", &[("accept-language", accept)]).await;
        assert_eq!(reply.status, StatusCode::OK, "{accept}");
    }
    // Bots, non-GET requests and a language cookie are never redirected.
    let bot = get_with(
        &fx.app,
        "/",
        &[
            ("accept-language", "es"),
            (
                "user-agent",
                "Googlebot/2.1 (+http://www.google.com/bot.html)",
            ),
        ],
    )
    .await;
    assert_eq!(bot.status, StatusCode::OK);
    let post = send(&fx.app, Method::POST, "/", &[("accept-language", "es")], "").await;
    assert_ne!(post.status, StatusCode::FOUND);
    let cookie = get_with(
        &fx.app,
        "/",
        &[("accept-language", "es"), ("cookie", "lang=en")],
    )
    .await;
    assert_eq!(cookie.status, StatusCode::OK);
    let cookie_es = get_with(&fx.app, "/galleries", &[("cookie", "lang=es")]).await;
    assert_eq!(cookie_es.header("location"), "/es/galleries");
    // Redirects only apply to pages.
    assert_eq!(
        get_with(&fx.app, "/robots.txt", &[("accept-language", "es")])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        get_with(&fx.app, "/api/v1/tags", &[("accept-language", "es")])
            .await
            .status,
        StatusCode::OK
    );

    // Prefixed pages are rendered in their language with the right direction.
    let es = get(&fx.app, "/es/").await;
    assert_eq!(es.status, StatusCode::OK);
    let html = es.text();
    assert!(html.contains("<html lang=\"es\" dir=\"ltr\">"));
    assert!(html.contains("Buscar"));
    assert!(html.contains(&format!("<link rel=\"canonical\" href=\"{SITE}/es/\">")));
    assert!(html.contains("og:locale\" content=\"es_ES\""));
    assert!(!es.headers.contains_key("vary") || !es.header("vary").contains("Accept-Language"));
    let ar = get(&fx.app, "/ar/galleries").await.text();
    assert!(ar.contains("<html lang=\"ar\" dir=\"rtl\">"));
    assert!(ar.contains("المعارض"));
    let ja_gallery = get(&fx.app, "/ja/g/red-fox").await.text();
    assert!(ja_gallery.contains("5枚の画像"));
    assert!(ja_gallery.contains("href=\"/ja/tags/fox\""));
    assert!(ja_gallery.contains(&format!("hreflang=\"ru\" href=\"{SITE}/ru/g/red-fox\"")));
    let ru = get(&fx.app, "/ru/g/red-fox").await.text();
    assert!(ru.contains("5 изображений"));
    // The default language has one URL only.
    let en = get(&fx.app, "/en/g/red-fox?page=2").await;
    assert_eq!(en.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(en.header("location"), "/g/red-fox?page=2");
    assert_eq!(get(&fx.app, "/fr/").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn disabled_languages_have_no_urls() {
    let fx = fixture_with(
        |c| c.site.languages = vec!["en".into(), "es".into()],
        Options::default(),
    );
    assert_eq!(get(&fx.app, "/ja/").await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&fx.app, "/es/").await.status, StatusCode::OK);
    let html = get(&fx.app, "/").await.text();
    assert!(!html.contains("hreflang=\"ja\""));
    assert_eq!(get(&fx.app, "/lang/ja").await.status, StatusCode::NOT_FOUND);
    let single = fixture_with(|c| c.site.languages = vec!["en".into()], Options::default());
    let reply = get_with(&single.app, "/", &[("accept-language", "es")]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.text().contains("hreflang"));
}

#[tokio::test]
async fn the_language_switcher_sets_a_cookie_and_never_redirects_off_site() {
    let fx = fixture();
    let reply = get(&fx.app, "/lang/es?next=/g/red-fox%3Fpage%3D2").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.header("location"), "/es/g/red-fox?page=2");
    assert!(reply.header("set-cookie").starts_with("lang=es; Path=/"));
    assert!(reply.header("set-cookie").contains("Secure"));
    let back = get(&fx.app, "/lang/en?next=/es/galleries").await;
    assert_eq!(back.header("location"), "/galleries");
    assert!(back.header("set-cookie").starts_with("lang=en"));
    for evil in [
        "//evil.example",
        "https://evil.example",
        "/%5Cevil.example",
        "javascript:alert(1)",
        "evil.example",
    ] {
        let reply = get(&fx.app, &format!("/lang/ru?next={evil}")).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{evil}");
        assert_eq!(reply.header("location"), "/ru/", "{evil}");
    }
    let html = get(&fx.app, "/g/red-fox").await.text();
    assert!(html.contains("href=\"/lang/es?next=%2Fg%2Fred-fox\""));
}

#[tokio::test]
async fn error_pages_are_localized_and_not_indexed() {
    let fx = fixture();
    let reply = get(&fx.app, "/es/g/missing").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let html = reply.text();
    assert!(html.contains("Página no encontrada"));
    assert!(html.contains("<html lang=\"es\""));
    assert!(html.contains("noindex"));
    assert_eq!(reply.header("content-type"), "text/html; charset=utf-8");
    let english = get(&fx.app, "/nothing/here").await;
    assert_eq!(english.status, StatusCode::NOT_FOUND);
    assert!(english.text().contains("Page not found"));
    let api = get(&fx.app, "/api/v1/galleries/missing").await;
    assert_eq!(api.status, StatusCode::NOT_FOUND);
    assert_eq!(api.json()["error"]["status"], 404);
}

#[tokio::test]
async fn responses_are_cached_validated_and_invalidated_by_writes() {
    let fx = fixture();
    let first = get(&fx.app, "/g/red-fox").await;
    assert_eq!(first.status, StatusCode::OK);
    let etag = first.header("etag").to_owned();
    assert!(!etag.is_empty());
    assert_eq!(
        first.header("cache-control"),
        "public, max-age=60, stale-while-revalidate=600"
    );
    assert!(fx.state.cache.len() >= 1);
    let second = get(&fx.app, "/g/red-fox").await;
    assert_eq!(second.header("etag"), etag);
    assert_eq!(second.body, first.body);
    let revalidated = get_with(&fx.app, "/g/red-fox", &[("if-none-match", &etag)]).await;
    assert_eq!(revalidated.status, StatusCode::NOT_MODIFIED);
    assert!(revalidated.body.is_empty());
    assert_eq!(revalidated.header("etag"), etag);
    // Reordered or empty query parameters share the entry.
    let a = get(&fx.app, "/search?q=fox&tag=").await;
    let b = get(&fx.app, "/search?tag=&q=fox").await;
    assert_eq!(a.header("etag"), b.header("etag"));
    // HEAD has no body but the same validators.
    let head = send(&fx.app, Method::HEAD, "/g/red-fox", &[], "").await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty());

    // A write invalidates; the next request shows the change.
    fx.state
        .db
        .write(|tx| {
            galleries::update(
                tx,
                fx.fox.id,
                &GalleryPatch {
                    title: Some("Arctic Fox".into()),
                    ..GalleryPatch::default()
                },
            )
        })
        .unwrap();
    fx.state.cache.refresh(&fx.state.db);
    let after = get(&fx.app, "/g/red-fox").await;
    assert!(after.text().contains("<h1>Arctic Fox</h1>"));
    assert_ne!(after.header("etag"), etag);
    let stale = get_with(&fx.app, "/g/red-fox", &[("if-none-match", &etag)]).await;
    assert_eq!(
        stale.status,
        StatusCode::OK,
        "an old ETag no longer validates"
    );
}

#[tokio::test]
async fn a_request_extension_bypasses_the_cache() {
    let fx = fixture();
    let mut request = Request::builder()
        .uri("/g/red-fox")
        .header(header::HOST, "pics.example.test")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(super::CacheBypass);
    let response = fx.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    assert!(!response.headers().contains_key("etag"));
    assert_eq!(fx.state.cache.len(), 0);
}

#[tokio::test]
async fn views_are_counted_deduplicated_and_flushed_without_invalidating_pages() {
    let fx = fixture();
    let id = fx.fox.id;
    let beacon = |body: String, agent: &'static str| {
        let app = fx.app.clone();
        async move { send(&app, Method::POST, "/v", &[("user-agent", agent)], &body).await }
    };
    assert_eq!(
        beacon(format!("g:{id}"), BROWSER).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        beacon(format!("g:{id}"), BROWSER).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        beacon(format!("i:{}", fx.items[0].item.id), BROWSER)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    // Bots, junk and unknown targets change nothing.
    beacon(format!("g:{id}"), "Googlebot/2.1").await;
    beacon("g:abc".into(), BROWSER).await;
    beacon("x:1".into(), BROWSER).await;
    assert_eq!(
        beacon("g:1".repeat(40), BROWSER).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(fx.state.views.pending(), 2);
    let generation = fx.state.db.generation().unwrap();
    let page = get(&fx.app, "/g/red-fox").await;
    let epoch = fx.state.cache.epoch();
    assert_eq!(fx.state.flush_views().await.unwrap(), 2);
    assert_eq!(
        fx.state.db.generation().unwrap(),
        generation,
        "counting does not bump the content generation"
    );
    assert_eq!(fx.state.cache.epoch(), epoch + 1);
    let (gallery_views, item_views): (i64, i64) = fx
        .state
        .db
        .read(|c| {
            Ok((
                galleries::get(c, id)?.unwrap().view_count,
                items::get(c, fx.items[0].item.id)?.unwrap().item.view_count,
            ))
        })
        .unwrap();
    assert_eq!((gallery_views, item_views), (1, 1));
    // Content pages stay cached across a flush.
    assert_eq!(
        get(&fx.app, "/g/red-fox").await.header("etag"),
        page.header("etag")
    );
}

#[tokio::test]
async fn rankings_are_rebuilt_after_a_views_flush() {
    let fx = fixture();
    let other = fx
        .state
        .db
        .write(|tx| galleries::create(tx, &NewGallery::new("Blue Whale")))
        .unwrap();
    add_picture(
        &fx.state.db,
        &fx.media,
        &other,
        70,
        (100, 80),
        ItemStatus::Keep,
    );
    fx.state.cache.refresh(&fx.state.db);
    let order = |html: &str| {
        (
            html.find("Red Fox").unwrap(),
            html.find("Blue Whale").unwrap(),
        )
    };
    let before = get(&fx.app, "/galleries?sort=popular").await.text();
    let (fox, whale) = order(&before);
    assert!(whale < fox, "equal views: the newer gallery first");
    let reply = send(
        &fx.app,
        Method::POST,
        "/v",
        &[],
        &format!("g:{}", fx.fox.id),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    fx.state.flush_views().await.unwrap();
    let after = get(&fx.app, "/galleries?sort=popular").await.text();
    let (fox, whale) = order(&after);
    assert!(fox < whale, "the viewed gallery now ranks first");
}

#[tokio::test]
async fn rate_limits_answer_429_with_retry_after() {
    let fx = fixture_with(
        |c| {
            c.server.rate_limit.pages_per_minute = 1;
            c.server.rate_limit.api_per_minute = 1;
            c.server.rate_limit.beacon_per_minute = 1;
            c.server.rate_limit.burst = 0;
        },
        Options::default(),
    );
    assert_eq!(get(&fx.app, "/").await.status, StatusCode::OK);
    let limited = get(&fx.app, "/").await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.header("retry-after").parse::<u64>().unwrap() >= 1);
    assert!(limited.text().contains("Too many requests"));
    let limited_es = get(&fx.app, "/es/galleries").await;
    assert_eq!(limited_es.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited_es.text().contains("Demasiadas solicitudes"));
    // Separate buckets: the API has its own, and static files and health checks have none.
    assert_eq!(get(&fx.app, "/api/v1/tags").await.status, StatusCode::OK);
    let api = get(&fx.app, "/api/v1/tags").await;
    assert_eq!(api.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(api.header("retry-after").parse::<u64>().is_ok());
    assert_eq!(api.json()["error"]["status"], 429);
    assert_eq!(
        send(&fx.app, Method::POST, "/v", &[], "g:1").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&fx.app, Method::POST, "/v", &[], "g:1").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    for _ in 0..3 {
        assert_eq!(get(&fx.app, "/healthz").await.status, StatusCode::OK);
        let css = fx.state.assets.url("css/site.css").unwrap();
        assert_eq!(get(&fx.app, &css).await.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn forwarded_for_only_counts_from_trusted_proxies() {
    let fx = fixture_with(
        |c| {
            c.server.rate_limit.pages_per_minute = 1;
            c.server.rate_limit.burst = 0;
            c.server.trusted_proxies = vec!["203.0.113.0/24".into()];
        },
        Options::default(),
    );
    // The peer (203.0.113.5) is trusted, so each forwarded client has its own bucket.
    for client in ["198.51.100.1", "198.51.100.2"] {
        let reply = get_with(&fx.app, "/", &[("x-forwarded-for", client)]).await;
        assert_eq!(reply.status, StatusCode::OK, "{client}");
    }
    let again = get_with(&fx.app, "/", &[("x-forwarded-for", "198.51.100.1")]).await;
    assert_eq!(again.status, StatusCode::TOO_MANY_REQUESTS);

    let untrusted = fixture_with(
        |c| {
            c.server.rate_limit.pages_per_minute = 1;
            c.server.rate_limit.burst = 0;
        },
        Options::default(),
    );
    assert_eq!(
        get_with(&untrusted.app, "/", &[("x-forwarded-for", "198.51.100.1")])
            .await
            .status,
        StatusCode::OK
    );
    let spoofed = get_with(&untrusted.app, "/", &[("x-forwarded-for", "198.51.100.2")]).await;
    assert_eq!(
        spoofed.status,
        StatusCode::TOO_MANY_REQUESTS,
        "a spoofed header does not buy a new bucket"
    );
}

#[tokio::test]
async fn other_hosts_are_sent_to_the_canonical_address() {
    let fx = fixture();
    let reply = get_with(&fx.app, "/g/red-fox?page=2", &[("host", "evil.example")]).await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), format!("{SITE}/g/red-fox?page=2"));
    let post = send(
        &fx.app,
        Method::POST,
        "/v",
        &[("host", "evil.example")],
        "g:1",
    )
    .await;
    assert_eq!(post.status, StatusCode::MISDIRECTED_REQUEST);
    // Loopback is always fine, for health checks and local use.
    assert_eq!(
        get_with(&fx.app, "/healthz", &[("host", "evil.example")])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        get_with(&fx.app, "/", &[("host", "127.0.0.1:8787")])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        get_with(&fx.app, "/", &[("host", "Pics.Example.Test:443")])
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn search_lists_galleries_without_being_indexed() {
    let fx = fixture();
    let reply = get(&fx.app, "/search?q=fox").await;
    assert_eq!(reply.status, StatusCode::OK);
    let html = reply.text();
    assert!(html.contains("content=\"noindex, follow\""));
    assert!(!html.contains("rel=\"canonical\""));
    // Unset filters render as empty inputs, never as the Rust `None`.
    assert!(!html.contains("value=\"None\""));
    assert!(html.contains("name=\"tag\" maxlength=\"60\" value=\"\""));
    assert!(html.contains("<h1 id=\"page-title\">Results for “fox”</h1>"));
    assert!(html.contains("<a href=\"/g/red-fox\">Red Fox</a>"));
    assert!(html.contains("1 gallery found"));
    assert!(html.contains("<a class=\"chip\" href=\"/tags/snow\">Snow</a>"));
    assert!(html.contains("5 images"));
    let none = get(&fx.app, "/search?q=zebra").await.text();
    assert!(none.contains("Nothing was found for “zebra”."));
    assert!(
        get(&fx.app, "/search")
            .await
            .text()
            .contains("Type a word or phrase")
    );
    let filtered = get(&fx.app, "/search?q=fox&min_images=10").await.text();
    assert!(filtered.contains("Nothing was found"));
    assert!(filtered.contains(
        "name=\"min_images\" min=\"1\" max=\"1000000\" inputmode=\"numeric\" value=\"10\""
    ));
    let tagged = get(
        &fx.app,
        "/search?q=fox&tag=snow&sort=popular&since=year&min_images=2",
    )
    .await
    .text();
    assert!(tagged.contains("/g/red-fox"));
    assert_eq!(
        get(&fx.app, "/search?q=fox&sort=bogus").await.status,
        StatusCode::BAD_REQUEST
    );
    for sort in ["relevance", "new", "popular", "largest", "updated"] {
        assert_eq!(
            get(&fx.app, &format!("/search?q=fox&sort={sort}"))
                .await
                .status,
            StatusCode::OK,
            "{sort}"
        );
    }
    // Hostile text is escaped and long text is bounded.
    let hostile = get(&fx.app, "/search?q=%3Cscript%3Ealert(1)%3C%2Fscript%3E")
        .await
        .text();
    assert!(!hostile.contains("<script>alert"));
    assert!(hostile.contains("&lt;script&gt;"));
    let long = "a".repeat(5000);
    let reply = get(&fx.app, &format!("/search?q={long}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.text().contains(&"a".repeat(201)));
    assert_no_inline_code(&html);
}

#[tokio::test]
async fn ranking_pages_list_galleries_images_and_tags() {
    let fx = fixture();
    let hub = get(&fx.app, "/galleries").await;
    assert_eq!(hub.status, StatusCode::OK);
    let html = hub.text();
    for heading in [
        "Newest galleries",
        "Most viewed galleries",
        "Recently updated",
        "Most viewed images",
        "Popular tags",
    ] {
        assert!(html.contains(heading), "{heading}");
    }
    assert!(html.contains("href=\"/galleries?sort=new\""));
    assert!(html.contains("href=\"/images?sort=popular\""));
    assert!(html.contains("href=\"/tags\""));
    assert!(html.contains("canonical\" href=\"https://pics.example.test/galleries\""));
    for sort in ["new", "popular", "trending", "updated", "largest"] {
        let reply = get(&fx.app, &format!("/galleries?sort={sort}")).await;
        assert_eq!(reply.status, StatusCode::OK, "{sort}");
        assert!(reply.text().contains(&format!(
            "canonical\" href=\"https://pics.example.test/galleries?sort={sort}\""
        )));
    }
    assert!(
        get(&fx.app, "/galleries?sort=new")
            .await
            .text()
            .contains("Red Fox")
    );
    assert_eq!(
        get(&fx.app, "/galleries?sort=nope").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&fx.app, "/galleries?sort=new&page=2").await.status,
        StatusCode::NOT_FOUND
    );

    let images = get(&fx.app, "/images").await;
    assert_eq!(images.status, StatusCode::OK);
    assert!(images.text().contains("Most viewed images"));
    let newest = get(&fx.app, "/images?sort=new").await.text();
    assert!(newest.contains("Newest images"));
    assert!(newest.contains("tile-caption"));
    assert_eq!(
        get(&fx.app, "/images?sort=x").await.status,
        StatusCode::NOT_FOUND
    );

    let tags_page = get(&fx.app, "/tags").await.text();
    assert!(tags_page.contains("href=\"/tags/fox\""));
    let tag = get(&fx.app, "/tags/snow").await;
    assert_eq!(tag.status, StatusCode::OK);
    let html = tag.text();
    assert!(html.contains("Tag: Snow"));
    assert!(html.contains("/g/red-fox"));
    assert_eq!(
        get(&fx.app, "/tags/unknown").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_json_api_is_read_only_and_documented_in_shape() {
    let fx = fixture();
    let list = get(&fx.app, "/api/v1/galleries?sort=new&page=1&per_page=5").await;
    assert_eq!(list.status, StatusCode::OK);
    assert!(list.header("content-type").starts_with("application/json"));
    assert!(!list.headers.contains_key("access-control-allow-origin"));
    let json = list.json();
    assert_eq!(
        (
            json["page"].clone(),
            json["per_page"].clone(),
            json["has_more"].clone()
        ),
        (1.into(), 5.into(), false.into())
    );
    let gallery = &json["items"][0];
    for field in [
        "id",
        "slug",
        "path",
        "url",
        "title",
        "description",
        "image_count",
        "view_count",
        "created_at",
        "updated_at",
        "cover",
        "tags",
    ] {
        assert!(gallery.get(field).is_some(), "{field}");
    }
    assert_eq!(gallery["url"], format!("{SITE}/g/red-fox"));
    assert_eq!(
        get(&fx.app, "/api/v1/galleries?sort=nope").await.status,
        StatusCode::BAD_REQUEST
    );

    let one = get(&fx.app, "/api/v1/galleries/red-fox").await.json();
    assert_eq!(one["title"], "Red Fox");
    let items = get(&fx.app, "/api/v1/galleries/red-fox/items?page=2")
        .await
        .json();
    assert_eq!(items["items"].as_array().unwrap().len(), 2);
    assert_eq!(items["has_more"], true);
    let first = &items["items"][0];
    for field in [
        "id", "key", "path", "url", "title", "alt", "width", "height", "mime", "thumb", "original",
        "source", "tags", "gallery",
    ] {
        assert!(first.get(field).is_some(), "{field}");
    }
    let key = &fx.items[0].item.key;
    let detail = get(&fx.app, &format!("/api/v1/galleries/red-fox/items/{key}"))
        .await
        .json();
    assert_eq!(detail["item"]["title"], "A fox in the snow");
    assert_eq!(detail["prev"], Value::Null);
    assert_eq!(detail["next"]["key"], fx.items[1].item.key.as_str());
    assert_eq!(detail["index"], 1);
    assert_eq!(detail["total"], 5);
    assert!(detail["similar"].is_array());
    assert_eq!(
        get(&fx.app, "/api/v1/galleries/red-fox/items/ffffffffffff")
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    let tags = get(&fx.app, "/api/v1/tags").await.json();
    assert_eq!(tags["items"][0]["slug"], "fox");
    let suggest = get(&fx.app, "/api/v1/suggest?q=re").await.json();
    assert_eq!(suggest["galleries"][0]["title"], "Red Fox");
    let tag_suggest = get(&fx.app, "/api/v1/suggest?q=sn").await.json();
    assert_eq!(tag_suggest["tags"][0]["name"], "Snow");
    assert_eq!(
        get(&fx.app, "/api/v1/suggest?q=").await.json()["galleries"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let search = get(&fx.app, "/api/v1/search?q=fox").await.json();
    assert_eq!(search["items"][0]["slug"], "red-fox");
    let write = send(&fx.app, Method::POST, "/api/v1/galleries", &[], "{}").await;
    // Writes need a session or a token: anonymous callers get a JSON 401.
    assert_eq!(write.status, StatusCode::UNAUTHORIZED);
    assert_eq!(write.json()["code"], "unauthenticated");
}

#[tokio::test]
async fn similar_images_come_from_links_then_from_shared_tags() {
    let fx = fixture();
    let seed = &fx.items[0];
    fx.state
        .db
        .write(|tx| {
            tags::set_item_tags(tx, fx.items[2].item.id, TagSource::Staff, &["fox".into()])?;
            tags::set_item_tags(
                tx,
                fx.items[3].item.id,
                TagSource::Staff,
                &["winter".into()],
            )?;
            items::link_similar(tx, fx.fox.id, seed.item.id, fx.items[1].item.id)?;
            Ok(())
        })
        .unwrap();
    fx.state.cache.refresh(&fx.state.db);
    let json = get(
        &fx.app,
        &format!("/api/v1/galleries/red-fox/items/{}", seed.item.key),
    )
    .await
    .json();
    let keys: Vec<&str> = json["similar"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys[0], fx.items[1].item.key);
    assert!(keys.contains(&fx.items[2].item.key.as_str()));
    assert!(keys.contains(&fx.items[3].item.key.as_str()));
    assert!(!keys.contains(&seed.item.key.as_str()));
}

#[tokio::test]
async fn trusted_html_and_theme_files_customize_the_site() {
    let theme = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(theme.path().join("templates/partials")).unwrap();
    std::fs::create_dir_all(theme.path().join("static/css")).unwrap();
    std::fs::create_dir_all(theme.path().join("locales")).unwrap();
    std::fs::write(
        theme.path().join("templates/partials/footer.html"),
        "<footer id=\"mine\">{{ t(\"custom.bye\") }} {{ site.name }}</footer>",
    )
    .unwrap();
    std::fs::write(
        theme.path().join("locales/en.toml"),
        "[custom]\nbye = \"Bye bye\"\n[nav]\ngalleries = \"Collections\"\n",
    )
    .unwrap();
    std::fs::write(theme.path().join("custom.css"), "body{outline:0}").unwrap();
    std::fs::write(theme.path().join("static/share.png"), png(1, 4, 4)).unwrap();
    let theme_path = theme.path().to_owned();
    let fx = fixture_with(
        move |c| {
            c.site.theme_dir = Some(theme_path);
            c.site.custom_css = Some("custom.css".into());
            c.site.og_image = Some("share.png".into());
            c.site.twitter = Some("@pics".into());
            c.site.tagline = "Pictures of things".into();
            c.site.head_html = Some("<meta name=\"x-operator\" content=\"yes\">".into());
            c.site.footer_html = Some("<p id=\"operator\">Contact us</p>".into());
            c.site.accent_color = "#2255cc".into();
            c.site.colors.insert("bg".into(), "#fafaf5".into());
        },
        Options::default(),
    );
    let html = get(&fx.app, "/").await.text();
    assert!(html.contains("Collections"));
    assert!(html.contains("<meta name=\"x-operator\" content=\"yes\">"));
    assert!(html.contains("Pictures of things"));
    assert!(html.contains("name=\"twitter:site\" content=\"@pics\""));
    assert!(html.contains("og:image\" content=\"https://pics.example.test/static/"));
    assert!(html.contains("custom.css"));
    let theme_css_url = fx.state.assets.url("css/theme.css").unwrap();
    let css = get(&fx.app, &theme_css_url).await.text();
    assert!(
        css.contains("--accent:#2255cc") && css.contains("--bg:#fafaf5"),
        "{css}"
    );
    // The footer override only applies to templates that include it; the gallery page does.
    let gallery = get(&fx.app, "/g/red-fox").await.text();
    assert!(gallery.contains("<footer id=\"mine\">Bye bye Pics</footer>"));
    let page = get(&fx.app, "/es/galleries").await.text();
    assert!(
        page.contains("Bye bye"),
        "new keys fall back to the default language"
    );
}

#[tokio::test]
async fn html_pages_are_well_formed_enough() {
    let fx = fixture();
    let item = key_path(&fx, 0);
    let canonical = get(&fx.app, &item).await.header("location").to_owned();
    for path in [
        "/",
        "/search?q=fox",
        "/galleries",
        "/images",
        "/tags",
        "/tags/fox",
        "/g/red-fox",
        canonical.as_str(),
        "/ar/",
        "/ja/g/red-fox",
        "/es/nope",
    ] {
        let reply = get(&fx.app, path).await;
        let html = reply.text();
        assert!(html.starts_with("<!doctype html>"), "{path}");
        for tag in ["html", "head", "body", "main", "title", "footer"] {
            assert_eq!(
                html.matches(&format!("<{tag}>")).count()
                    + html.matches(&format!("<{tag} ")).count(),
                1,
                "{path}: <{tag}>"
            );
            assert_eq!(
                html.matches(&format!("</{tag}>")).count(),
                1,
                "{path}: </{tag}>"
            );
        }
        assert_eq!(
            html.matches("<header class=\"site-header").count(),
            1,
            "{path}: site header"
        );
        assert_eq!(html.matches("<h1").count(), 1, "{path}: exactly one h1");
        assert!(html.contains("name=\"viewport\""));
        assert!(html.contains("<a class=\"skip\" href=\"#main\">"));
        assert_no_inline_code(&html);
        for img in html.split("<img ").skip(1) {
            let tag = img.split('>').next().unwrap();
            assert!(
                tag.contains(" alt=") || tag.starts_with("alt="),
                "{path}: img without alt: {tag}"
            );
        }
    }
}

#[tokio::test]
async fn health_check_answers_ok() {
    let fx = fixture();
    let reply = get(&fx.app, "/healthz").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "ok");
}

#[tokio::test]
async fn only_the_first_row_of_tiles_loads_eagerly() {
    let fx = fixture_with(|c| c.site.items_per_page = 10, Options::default());
    let html = get(&fx.app, "/g/red-fox").await.text();
    assert_eq!(html.matches("fetchpriority=\"high\"").count(), 4);
    assert_eq!(html.matches("loading=\"lazy\"").count(), 1);
}
