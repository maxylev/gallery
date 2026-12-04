//! Templates: the embedded set, theme overrides, template functions, and the
//! assembly of the context shared by every page.

use std::{fs, path::Path, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use minijinja::{
    AutoEscape, Environment, Error, ErrorKind, State, Value, value::Kwargs, value::Serde,
};
use serde_json::json;

use super::{
    AppState, Lang, Site, WebError,
    assets::{Assets, clean_relative},
    auth::Staff,
    authz::Principal,
    cache::RankingDependent,
    i18n::{Catalogs, format_number, is_rtl, native_name},
    seo::{self, Meta},
};
use crate::config::Config;

const TEMPLATES: [(&str, &str); 24] = [
    ("base.html", include_str!("templates/base.html")),
    ("home.html", include_str!("templates/home.html")),
    ("search.html", include_str!("templates/search.html")),
    ("galleries.html", include_str!("templates/galleries.html")),
    ("listing.html", include_str!("templates/listing.html")),
    ("images.html", include_str!("templates/images.html")),
    ("tags.html", include_str!("templates/tags.html")),
    ("tag.html", include_str!("templates/tag.html")),
    ("gallery.html", include_str!("templates/gallery.html")),
    ("image.html", include_str!("templates/image.html")),
    ("error.html", include_str!("templates/error.html")),
    (
        "partials/header.html",
        include_str!("templates/partials/header.html"),
    ),
    (
        "partials/footer.html",
        include_str!("templates/partials/footer.html"),
    ),
    (
        "partials/lang.html",
        include_str!("templates/partials/lang.html"),
    ),
    (
        "partials/card.html",
        include_str!("templates/partials/card.html"),
    ),
    (
        "partials/tile.html",
        include_str!("templates/partials/tile.html"),
    ),
    (
        "partials/pager.html",
        include_str!("templates/partials/pager.html"),
    ),
    (
        "partials/chip.html",
        include_str!("templates/partials/chip.html"),
    ),
    (
        "partials/crumbs.html",
        include_str!("templates/partials/crumbs.html"),
    ),
    (
        "partials/seo.html",
        include_str!("templates/partials/seo.html"),
    ),
    (
        "partials/staff_bar.html",
        include_str!("templates/partials/staff_bar.html"),
    ),
    (
        "admin/login.html",
        include_str!("templates/admin/login.html"),
    ),
    (
        "admin/dashboard.html",
        include_str!("templates/admin/dashboard.html"),
    ),
    (
        "admin/policy_fields.html",
        include_str!("templates/admin/policy_fields.html"),
    ),
];

/// Whether a configured file setting is a URL rather than a theme file.
fn is_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://") || value.starts_with('/')
}

fn local_file(value: &Option<String>) -> Option<String> {
    value.as_deref().filter(|v| !is_url(v)).map(str::to_owned)
}

/// `#rgb` / `#rrggbb` as (r, g, b).
fn parse_hex(color: &str) -> Option<(u8, u8, u8)> {
    let hex = color.strip_prefix('#')?;
    let digit = |s: &str| u8::from_str_radix(s, 16).ok();
    match hex.len() {
        3 => Some((
            digit(&hex[0..1])? * 17,
            digit(&hex[1..2])? * 17,
            digit(&hex[2..3])? * 17,
        )),
        6 => Some((digit(&hex[0..2])?, digit(&hex[2..4])?, digit(&hex[4..6])?)),
        _ => None,
    }
}

/// The generated `css/theme.css`: the accent color and the `[site.colors]`
/// variables. Names starting with `dark-` apply to the dark theme only.
pub fn theme_css(config: &Config) -> String {
    let site = &config.site;
    let (r, g, b) = parse_hex(&site.accent_color).unwrap_or((212, 56, 13));
    let luminance = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
    let on_accent = if luminance > 150.0 { "#111" } else { "#fff" };
    let mut css = format!(
        ":root{{--accent:{};--accent-fg:{on_accent}}}\n",
        site.accent_color
    );
    let (dark, light): (Vec<_>, Vec<_>) = site
        .colors
        .iter()
        .partition(|(name, _)| name.starts_with("dark-"));
    if !light.is_empty() {
        css.push_str(":root:root:root{");
        for (name, value) in light {
            css.push_str(&format!("--{name}:{value};"));
        }
        css.push_str("}\n");
    }
    if !dark.is_empty() {
        let body: String = dark
            .iter()
            .map(|(name, value)| format!("--{}:{value};", &name["dark-".len()..]))
            .collect();
        css.push_str(&format!(
            "@media (prefers-color-scheme:dark){{:root:root:root:not([data-theme=\"light\"]){{{body}}}}}\n:root:root:root[data-theme=\"dark\"]{{{body}}}\n"
        ));
    }
    css
}

/// The embedded static files plus the theme's.
pub fn load_assets(config: &Config) -> Result<Assets> {
    let site = &config.site;
    let extra: Vec<String> = [&site.custom_css, &site.logo, &site.favicon, &site.og_image]
        .into_iter()
        .filter_map(local_file)
        .collect();
    let theme = site.theme_dir.as_deref();
    anyhow::ensure!(
        extra.is_empty() || theme.is_some(),
        "site.custom_css, logo, favicon and og_image name files in site.theme_dir, which is not set"
    );
    // A file named relative to the theme is looked up in `static/` as well.
    let extra: Vec<String> = extra
        .into_iter()
        .map(|name| match (theme, clean_relative(&name)) {
            (Some(dir), Some(clean)) if !dir.join(&clean).is_file() => format!("static/{clean}"),
            _ => name,
        })
        .collect();
    Assets::load(
        theme,
        &extra,
        &[("css/theme.css", theme_css(config).into_bytes())],
    )
}

/// The path of a configured theme file inside the assets (as `Assets::url` takes it).
fn theme_asset(assets: &Assets, name: &str) -> Option<String> {
    let clean = clean_relative(name)?;
    [clean.clone(), format!("static/{clean}")]
        .into_iter()
        .find(|path| assets.get(path).is_some())
        .and_then(|path| assets.url(&path))
}

fn template_names(dir: &Path, base: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            template_names(&entry.path(), base, out)?;
        } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "html") {
            out.push(
                entry
                    .path()
                    .strip_prefix(base)?
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
    Ok(())
}

fn lang_of(state: &State) -> String {
    state
        .lookup("lang")
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "en".into())
}

pub fn build_env(
    config: &Config,
    _site: &Site,
    catalogs: Arc<Catalogs>,
    assets: Arc<Assets>,
) -> Result<Environment<'static>> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::Html);
    // Escape only what HTML needs; the built-in escaper also rewrites `/`, which
    // makes every URL in the page hard to read.
    env.set_formatter(|out, state, value| {
        if matches!(state.auto_escape(), AutoEscape::Html)
            && !value.is_safe()
            && let Some(text) = value.as_str()
        {
            let mut rest = text;
            while let Some(at) = rest.find(['&', '<', '>', '"', '\'']) {
                out.write_str(&rest[..at])?;
                out.write_str(match rest.as_bytes()[at] {
                    b'&' => "&amp;",
                    b'<' => "&lt;",
                    b'>' => "&gt;",
                    b'"' => "&quot;",
                    _ => "&#39;",
                })?;
                rest = &rest[at + 1..];
            }
            return out.write_str(rest).map_err(Into::into);
        }
        minijinja::escape_formatter(out, state, value)
    });
    let theme_templates = config
        .site
        .theme_dir
        .as_deref()
        .map(|d| d.join("templates"));
    let mut sources: Vec<(String, String)> = TEMPLATES
        .iter()
        .map(|(name, source)| ((*name).to_owned(), (*source).to_owned()))
        .collect();
    if let Some(dir) = theme_templates.filter(|d| d.is_dir()) {
        let mut names = Vec::new();
        template_names(&dir, &dir, &mut names)?;
        for name in names {
            let source = fs::read_to_string(dir.join(&name))
                .with_context(|| format!("read theme template {name}"))?;
            sources.retain(|(existing, _)| *existing != name);
            sources.push((name, source));
        }
    }
    for (name, source) in sources {
        env.add_template_owned(name.clone(), source)
            .with_context(|| format!("template {name}"))?;
    }
    env.add_function(
        "t",
        move |state: &State, key: String, kwargs: Kwargs| -> Result<String, Error> {
            let lang = lang_of(state);
            let count: Option<i64> = kwargs.get("count")?;
            let mut args: Vec<(String, String)> = Vec::new();
            let names: Vec<String> = kwargs.args().map(str::to_owned).collect();
            for name in names {
                if name == "count" {
                    continue;
                }
                let value: Value = kwargs.get(&name)?;
                args.push((name, value.to_string()));
            }
            let args: Vec<(&str, String)> =
                args.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            Ok(catalogs.t_count(&lang, &key, count, &args))
        },
    );
    let asset_source = assets.clone();
    env.add_function("asset", move |path: String| -> Result<String, Error> {
        asset_source.url(&path).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidOperation,
                format!("no static file {path}"),
            )
        })
    });
    env.add_function("num", |state: &State, n: i64| -> String {
        format_number(&lang_of(state), n)
    });
    Ok(env)
}

/// A navigation trail: name and unprefixed path; the last entry is the current page.
#[derive(Debug, Clone)]
pub struct Crumb {
    pub name: String,
    pub path: String,
}

/// Everything a page template needs besides the shared context.
pub struct PageSpec {
    pub template: &'static str,
    pub meta: Meta,
    pub crumbs: Vec<Crumb>,
    /// Page-specific values, merged into the template context.
    pub data: serde_json::Value,
    /// The view-counter target of the page (`g:<id>` or `i:<id>`).
    pub view: Option<String>,
    pub status: StatusCode,
    pub ranking: bool,
    /// The staff member viewing the page, who gets the staff tools.
    pub staff: Option<Principal>,
    /// Page data for the staff tools (capabilities, items).
    pub staff_page: Option<serde_json::Value>,
}

impl PageSpec {
    pub fn new(template: &'static str, meta: Meta, data: serde_json::Value) -> Self {
        Self {
            template,
            meta,
            crumbs: Vec::new(),
            data,
            view: None,
            status: StatusCode::OK,
            ranking: false,
            staff: None,
            staff_page: None,
        }
    }

    /// Show the staff tools to `staff`, if it is a staff member.
    pub fn staffed(mut self, staff: &Staff) -> Self {
        self.staff = staff.0.clone();
        self
    }
}

impl AppState {
    /// Render a template with the given context.
    pub fn render(&self, template: &str, context: &serde_json::Value) -> Result<String> {
        let template = self.env.get_template(template)?;
        Ok(template.render(Value::from(Serde(context)))?)
    }

    fn asset_url(&self, value: &Option<String>) -> Option<String> {
        let value = value.as_deref()?;
        if is_url(value) {
            Some(value.to_owned())
        } else {
            theme_asset(&self.assets, value)
        }
    }

    /// The template context shared by all pages.
    fn context(&self, lang: &str, spec: &PageSpec) -> serde_json::Value {
        let site = &self.config.site;
        let url = |path: &str| self.site.url(lang, path);
        let cfg = &self.config.site;
        let mut css = vec![
            self.assets.url("css/site.css"),
            self.assets.url("css/theme.css"),
        ];
        if let Some(custom) = &site.custom_css {
            css.push(if is_url(custom) {
                Some(custom.clone())
            } else {
                theme_asset(&self.assets, custom)
            });
        }
        let crumbs: Vec<serde_json::Value> = spec
            .crumbs
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let last = i + 1 == spec.crumbs.len();
                json!({"name": c.name, "href": (!last).then(|| url(&c.path))})
            })
            .collect();
        let langs: Vec<serde_json::Value> = self
            .site
            .langs
            .iter()
            .map(|code| {
                json!({
                    "code": code,
                    "name": native_name(code),
                    "current": *code == lang,
                    "href": format!("/lang/{code}?next={{next}}"),
                })
            })
            .collect();
        let mut ctx = json!({
            "lang": lang,
            "dir": if is_rtl(lang) { "rtl" } else { "ltr" },
            "p": self.site.prefix(lang),
            "home": url("/"),
            "nav": {
                "galleries": url("/galleries"),
                "images": url("/images"),
                "tags": url("/tags"),
                "search": url("/search"),
            },
            "site": {
                "name": site.name,
                "tagline": site.tagline,
                "twitter": site.twitter,
                "multilingual": self.site.langs.len() > 1,
            },
            "head": seo::head(self, lang, &spec.meta),
            "css": css.into_iter().flatten().collect::<Vec<_>>(),
            "theme_js": self.assets.url("js/theme.js"),
            "app_js": self.assets.url("js/app.js"),
            "icon": self.asset_url(&cfg.favicon).unwrap_or_else(|| self.assets.url("img/logo.svg").unwrap_or_default()),
            "logo": self.asset_url(&cfg.logo).unwrap_or_else(|| self.assets.url("img/logo.svg").unwrap_or_default()),
            "head_html": site.head_html,
            "footer_html": site.footer_html,
            "year": crate::web::i18n::iso_date(crate::util::now())[..4].to_owned(),
            "staff": spec.staff.as_ref().map_or(serde_json::Value::Null, |principal| {
                self.staff_value(lang, principal, spec.staff_page.clone())
            }),
            "view": spec.view,
            "crumbs": crumbs,
            "langs": langs,
        });
        if let (Some(base), Some(extra)) = (ctx.as_object_mut(), spec.data.as_object()) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        ctx
    }

    /// Render a full page response.
    pub fn page(&self, lang: Lang, spec: PageSpec) -> Result<Response, WebError> {
        let mut context = self.context(lang.0, &spec);
        self.fill_language_links(&mut context, &spec);
        let body = self.render(spec.template, &context)?;
        let mut response = (
            spec.status,
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CONTENT_LANGUAGE, lang.0),
            ],
            body,
        )
            .into_response();
        if spec.ranking {
            response.extensions_mut().insert(RankingDependent);
        }
        Ok(response)
    }

    /// The language switcher links need the path of the current page.
    fn fill_language_links(&self, context: &mut serde_json::Value, spec: &PageSpec) {
        let next = spec
            .meta
            .canonical
            .clone()
            .or_else(|| context["next_path"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "/".into());
        let encoded = super::data::pct(&next);
        if let Some(langs) = context["langs"].as_array_mut() {
            for entry in langs {
                if let Some(href) = entry["href"].as_str() {
                    entry["href"] = json!(href.replace("{next}", &encoded));
                }
            }
        }
    }

    /// A localized error page with the given status.
    pub fn error_page(&self, lang: &str, status: StatusCode, retry_after: Option<u64>) -> Response {
        let lang = self
            .site
            .langs
            .iter()
            .copied()
            .find(|l| *l == lang)
            .unwrap_or(self.site.default_lang);
        let code = match status.as_u16() {
            400 => "e400",
            404 | 405 => "e404",
            410 => "e410",
            421 => "e421",
            429 => "e429",
            _ => "e500",
        };
        let title = self.catalogs.t(lang, &format!("error.{code}.title"), &[]);
        let text = self.catalogs.t(lang, &format!("error.{code}.text"), &[]);
        let retry = retry_after.map(|seconds| {
            self.catalogs
                .t(lang, "error.retry", &[("seconds", seconds.to_string())])
        });
        let meta = Meta::noindex(
            self.catalogs.t(
                lang,
                "meta.title_with_site",
                &[
                    ("title", title.clone()),
                    ("site", self.config.site.name.clone()),
                ],
            ),
            &text,
        );
        let mut spec = PageSpec::new(
            "error.html",
            meta,
            json!({"status": status.as_u16(), "error_title": title, "error_text": text, "retry": retry}),
        );
        spec.status = status;
        match self.page(Lang(lang_static(lang)), spec) {
            Ok(mut response) => {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response
            }
            Err(error) => {
                tracing::error!("rendering the error page failed: {error:?}");
                (status, "error").into_response()
            }
        }
    }
}

fn lang_static(lang: &str) -> &'static str {
    crate::config::LANGUAGES
        .iter()
        .copied()
        .find(|l| *l == lang)
        .unwrap_or("en")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_css_carries_the_accent_and_colors() {
        let mut config = Config::default();
        config.site.accent_color = "#ffcc00".into();
        config.site.colors.insert("bg".into(), "#fafafa".into());
        config
            .site
            .colors
            .insert("dark-bg".into(), "#101010".into());
        let css = theme_css(&config);
        assert!(css.contains("--accent:#ffcc00;--accent-fg:#111"), "{css}");
        assert!(css.contains(":root:root:root{--bg:#fafafa;}"), "{css}");
        assert!(
            css.contains("[data-theme=\"dark\"]{--bg:#101010;}"),
            "{css}"
        );
        config.site.accent_color = "#102030".into();
        assert!(theme_css(&config).contains("--accent-fg:#fff"));
    }
}
