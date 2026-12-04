//! The public website: an axum application with server-rendered, indexable pages.
//!
//! Layers, outermost first: compression, request ids and tracing, the body
//! limit, the gate (host check, language prefix and negotiation, rate limits,
//! security headers, error pages), panic catching and handler timeouts, and
//! the router. Cacheable routes additionally pass the response cache.

mod admin;
mod api;
mod assets;
pub mod auth;
pub mod authz;
mod cache;
mod data;
mod files;
mod gate;
pub mod i18n;
pub mod jobs;
mod pages;
mod render;
mod security;
mod seo;
mod sitemap;
mod staff;
mod views;
mod write;

#[cfg(test)]
mod tests;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{DefaultBodyLimit, FromRequestParts},
    http::{StatusCode, header, request::Parts},
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use tokio::sync::Semaphore;
use tower_http::{
    catch_panic::CatchPanicLayer,
    compression::CompressionLayer,
    limit::RequestBodyLimitLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

pub use self::cache::{CacheBypass, RankingDependent};
use self::{
    assets::Assets,
    cache::ResponseCache,
    i18n::Catalogs,
    security::{RateLimiter, content_security_policy, host_name, is_loopback_host},
    views::Views,
};
use crate::{
    config::{Cidr, Config, LANGUAGES},
    db::Db,
    media::MediaStore,
};

/// The language of a request, set by the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lang(pub &'static str);

impl<S: Send + Sync> FromRequestParts<S> for Lang {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Lang>()
            .copied()
            .unwrap_or(Lang("en")))
    }
}

/// The address of the visitor (after trusted-proxy handling), set by the gate.
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

/// What the site knows about itself, derived from `[site]`.
#[derive(Debug, Clone)]
pub struct Site {
    /// `site.base_url` without a trailing slash.
    pub origin: String,
    pub host: String,
    pub https: bool,
    /// The base URL points at this machine: pages are `noindex` and hosts are not checked.
    pub development: bool,
    pub default_lang: &'static str,
    /// Enabled languages in configuration order.
    pub langs: Vec<&'static str>,
    pub csp: String,
    pub per_page: u32,
    pub max_page: u32,
}

fn static_lang(code: &str) -> Option<&'static str> {
    LANGUAGES.iter().copied().find(|l| *l == code)
}

impl Site {
    pub fn new(config: &Config) -> Result<Self> {
        let site = &config.site;
        let url = url::Url::parse(&site.base_url).context("site.base_url")?;
        let host = host_name(url.host_str().unwrap_or(""));
        Ok(Self {
            origin: site.origin().to_owned(),
            development: is_loopback_host(&host),
            host,
            https: url.scheme() == "https",
            default_lang: static_lang(&site.default_language).unwrap_or("en"),
            langs: site
                .languages
                .iter()
                .filter_map(|l| static_lang(l))
                .collect(),
            csp: content_security_policy(&site.csp),
            per_page: site.items_per_page,
            max_page: site.max_page_depth,
        })
    }

    /// The path prefix of a language: empty for the default.
    pub fn prefix(&self, lang: &str) -> &'static str {
        if lang == self.default_lang {
            return "";
        }
        match lang {
            "es" => "/es",
            "hi" => "/hi",
            "ar" => "/ar",
            "ja" => "/ja",
            "ko" => "/ko",
            "ru" => "/ru",
            "en" => "/en",
            _ => "",
        }
    }

    /// A root-relative URL of `path` (starting with `/`) in `lang`.
    pub fn url(&self, lang: &str, path: &str) -> String {
        let prefix = self.prefix(lang);
        if path == "/" && !prefix.is_empty() {
            format!("{prefix}/")
        } else {
            format!("{prefix}{path}")
        }
    }

    /// The absolute URL of `path` in `lang`.
    pub fn absolute(&self, lang: &str, path: &str) -> String {
        format!("{}{}", self.origin, self.url(lang, path))
    }
}

/// Test and tuning knobs that are constants in production.
#[derive(Debug, Clone)]
pub struct Options {
    /// Shards listed in one sitemap index file.
    pub max_shards_per_index: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_shards_per_index: 50_000,
        }
    }
}

pub struct Inner {
    pub config: Config,
    pub site: Site,
    pub db: Db,
    pub media: MediaStore,
    pub catalogs: Arc<Catalogs>,
    pub env: minijinja::Environment<'static>,
    pub assets: Arc<Assets>,
    pub cache: ResponseCache,
    /// Which stored pictures belong to a public gallery (media access).
    pub visibility: files::Visibility,
    pub views: Views,
    pub pages_limit: RateLimiter,
    pub api_limit: RateLimiter,
    pub beacon_limit: RateLimiter,
    pub trusted: Vec<Cidr>,
    pub options: Options,
    pub auth: auth::AuthState,
    pub jobs: jobs::Jobs,
}

/// Shared application state.
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl std::ops::Deref for AppState {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    pub fn new(config: Config, db: Db) -> Result<Self> {
        Self::with_options(config, db, Options::default())
    }

    pub fn with_options(config: Config, db: Db, options: Options) -> Result<Self> {
        config.validate()?;
        let site = Site::new(&config)?;
        let theme = config.site.theme_dir.as_deref();
        let catalogs = Arc::new(Catalogs::load(&config.site.default_language, theme)?);
        let assets = Arc::new(render::load_assets(&config)?);
        let env = render::build_env(&config, &site, catalogs.clone(), assets.clone())?;
        let limits = &config.server.rate_limit;
        Ok(Self(Arc::new(Inner {
            site,
            media: MediaStore::new(db.dir()),
            catalogs,
            env,
            assets,
            cache: ResponseCache::new(config.server.cache.max_entries),
            visibility: files::Visibility::new(),
            views: Views::new(&config.views),
            pages_limit: RateLimiter::new(limits.pages_per_minute, limits.burst),
            api_limit: RateLimiter::new(limits.api_per_minute, limits.burst),
            beacon_limit: RateLimiter::new(limits.beacon_per_minute, limits.burst),
            trusted: config.server.trusted_networks()?,
            options,
            auth: auth::AuthState::new(),
            jobs: jobs::Jobs::new(),
            db,
            config,
        })))
    }

    /// Run blocking database work off the async threads.
    pub async fn blocking<T, F>(&self, f: F) -> Result<T, WebError>
    where
        T: Send + 'static,
        F: FnOnce(&Db) -> Result<T> + Send + 'static,
    {
        let db = self.db.clone();
        match tokio::task::spawn_blocking(move || f(&db)).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(WebError::Internal(error)),
            Err(error) => Err(WebError::Internal(error.into())),
        }
    }
}

/// What a handler can fail with; each maps to a status and, through the gate,
/// to a localized error page.
#[derive(Debug)]
pub enum WebError {
    BadRequest,
    NotFound,
    Gone,
    /// A permanent redirect to a root-relative URL (with the language prefix already applied).
    Moved(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for WebError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest => StatusCode::BAD_REQUEST.into_response(),
            Self::NotFound => StatusCode::NOT_FOUND.into_response(),
            Self::Gone => StatusCode::GONE.into_response(),
            Self::Moved(to) => {
                (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, to)]).into_response()
            }
            Self::Internal(error) => {
                tracing::error!("request failed: {error:#}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }
}

/// The complete application as a router.
pub fn app(state: AppState) -> Router {
    let request_timeout = Duration::from_secs(state.config.server.request_timeout_secs);

    let cached = Router::new()
        .route("/", get(pages::home))
        .route("/search", get(pages::search))
        .route("/galleries", get(pages::galleries))
        .route("/images", get(pages::images))
        .route("/tags", get(pages::tags))
        .route("/tags/{tag}", get(pages::tag))
        .route("/g/{slug}", get(pages::gallery))
        .route("/g/{slug}/{item}", get(pages::image))
        .route("/robots.txt", get(sitemap::robots))
        .route("/sitemap.xml", get(sitemap::index))
        .route("/sitemaps/{name}", get(sitemap::shard))
        .route("/manifest.webmanifest", get(files::manifest))
        .route("/api/v1/galleries", get(api::galleries))
        .route("/api/v1/galleries/{slug}", get(api::gallery))
        .route("/api/v1/galleries/{slug}/items", get(api::items))
        .route("/api/v1/galleries/{slug}/items/{key}", get(api::item))
        .route("/api/v1/search", get(api::search))
        .route("/api/v1/tags", get(api::tags))
        .route("/api/v1/suggest", get(api::suggest))
        .route_layer(from_fn_with_state(state.clone(), gate::cached));

    let admin = state.config.server.admin_path.clone();
    let max_image = state.config.archive.max_image_bytes();
    let big_body = (max_image + 1024 * 1024).max(write::IMPORT_MAX_BYTES + 1024 * 1024);

    let small = Router::new()
        .merge(cached)
        .route("/media/{*path}", get(files::media))
        .route("/thumbs/{*path}", get(files::thumb))
        .route("/static/{fingerprint}/{*path}", get(files::static_file))
        .route("/favicon.ico", get(files::favicon))
        .route("/healthz", get(files::healthz))
        .route("/lang/{code}", get(gate::switch_language))
        .route(
            "/v",
            post(pages::beacon).layer(RequestBodyLimitLayer::new(64)),
        )
        // Staff: login, dashboard, users and tokens.
        .route(
            &format!("{admin}/login"),
            get(auth::login_form).post(auth::login),
        )
        .route(&format!("{admin}/logout"), post(auth::logout))
        .route(&admin, get(admin::dashboard_slash))
        .route(&format!("{admin}/"), get(admin::dashboard))
        .route(&format!("{admin}/users"), post(admin::user_create))
        .route(&format!("{admin}/users/{{id}}"), post(admin::user_update))
        .route(
            &format!("{admin}/users/{{id}}/password"),
            post(admin::user_password),
        )
        .route(&format!("{admin}/tokens"), post(admin::token_create))
        .route(
            &format!("{admin}/tokens/{{id}}/revoke"),
            post(admin::token_revoke),
        )
        // The write API.
        .route("/api/v1/whoami", get(write::whoami))
        .route("/api/v1/admin/status", get(write::admin_status))
        .route("/api/v1/galleries", post(write::create_gallery))
        .route(
            "/api/v1/galleries/{slug}",
            patch(write::edit_gallery).delete(write::delete_gallery),
        )
        .route(
            "/api/v1/galleries/{slug}/collect",
            post(write::collect_more),
        )
        .route(
            "/api/v1/galleries/{slug}/export",
            get(write::export_gallery),
        )
        .route(
            "/api/v1/galleries/{slug}/enrich",
            post(write::enrich_gallery),
        )
        .route("/api/v1/galleries/{slug}/items/bulk", post(write::bulk))
        .route(
            "/api/v1/galleries/{slug}/items/{key}",
            patch(write::edit_item).delete(write::delete_item),
        )
        .route(
            "/api/v1/galleries/{slug}/items/{key}/similar",
            post(write::similar),
        )
        .route(
            "/api/v1/galleries/{slug}/items/{key}/enrich",
            post(write::enrich_item),
        )
        .route("/api/v1/jobs", get(write::list_jobs))
        .route("/api/v1/jobs/{id}", get(write::job_detail))
        .route("/api/v1/jobs/{id}/stop", post(write::stop_job))
        .route("/api/v1/jobs/{id}/continue", post(write::continue_job))
        .route("/api/v1/jobs/{id}/retry", post(write::retry_job))
        .route("/api/v1/jobs/{id}/cancel", post(write::cancel_job))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(RequestBodyLimitLayer::new(64 * 1024))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            request_timeout,
        ));

    // Uploads and saved results pages are larger and may take longer.
    let big = Router::new()
        .route("/api/v1/uploads", post(write::upload))
        .route("/api/v1/jobs/{id}/import", post(write::import_results))
        .layer(DefaultBodyLimit::max(big_body))
        .layer(RequestBodyLimitLayer::new(big_body))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            request_timeout.max(Duration::from_secs(300)),
        ));

    let routes = Router::new()
        .merge(small)
        .merge(big)
        .layer(from_fn_with_state(state.clone(), auth::authenticate))
        .layer(CatchPanicLayer::new())
        .with_state(state.clone());

    Router::new()
        .fallback_service(routes)
        .layer(from_fn_with_state(state.clone(), gate::gate))
        .layer(RequestBodyLimitLayer::new(big_body))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(CompressionLayer::new().gzip(true).br(true))
}

/// Flush counters periodically until `shutdown` resolves, then once more.
async fn flusher(state: AppState, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let every = Duration::from_secs(state.config.views.flush_interval_secs);
    let mut ticker = tokio::time::interval(every);
    ticker.tick().await;
    loop {
        let stop = tokio::select! {
            _ = ticker.tick() => false,
            _ = shutdown.changed() => true,
        };
        let flushed = state.clone().flush_views().await;
        if let Err(error) = flushed {
            tracing::warn!("flushing views failed: {error:#}");
        }
        if stop {
            break;
        }
    }
}

impl AppState {
    /// Write waiting view counters; rankings are re-rendered afterwards.
    pub async fn flush_views(&self) -> Result<usize> {
        let state = self.clone();
        let applied = tokio::task::spawn_blocking(move || state.views.flush(&state.db)).await??;
        if applied > 0 {
            self.cache.bump_epoch();
        }
        Ok(applied)
    }
}

/// Serve `state` on `listener` until `shutdown` resolves.
pub async fn serve(
    state: AppState,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    use hyper_util::{
        rt::{TokioExecutor, TokioIo, TokioTimer},
        server::{conn::auto::Builder, graceful::GracefulShutdown},
    };
    use tower::ServiceExt;

    let router = app(state.clone());
    state.jobs.start(&state, Arc::new(jobs::PipelineExecutor))?;
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let flush_task = tokio::spawn(flusher(state.clone(), stop_rx));
    let connections = Arc::new(Semaphore::new(state.config.server.max_connections));
    let graceful = GracefulShutdown::new();
    let header_timeout = Duration::from_secs(10);
    tokio::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            permit = connections.clone().acquire_owned() => permit?,
            () = &mut shutdown => break,
        };
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    tracing::warn!("accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let service = hyper::service::service_fn(
            move |mut request: hyper::Request<hyper::body::Incoming>| {
                request
                    .extensions_mut()
                    .insert(axum::extract::ConnectInfo::<SocketAddr>(peer));
                router.clone().oneshot(request)
            },
        );
        let mut builder = Builder::new(TokioExecutor::new());
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(header_timeout)
            .keep_alive(true);
        builder.http2().timer(TokioTimer::new());
        let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
        let connection = graceful.watch(connection.into_owned());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = connection.await {
                tracing::debug!("connection closed: {error}");
            }
        });
    }
    drop(listener);
    // Let in-flight requests finish, but not forever.
    let _ = tokio::time::timeout(Duration::from_secs(10), graceful.shutdown()).await;
    let _ = stop_tx.send(true);
    let _ = flush_task.await;
    // Running jobs are interrupted and queued again for the next start.
    let jobs = state.jobs.clone();
    let _ = tokio::task::spawn_blocking(move || jobs.shutdown()).await;
    Ok(())
}

/// Resolve when the process is asked to stop (Ctrl+C or SIGTERM).
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

/// Open the data directory and serve the site until Ctrl+C or SIGTERM.
/// Prints the listening address on standard output.
pub fn run(config: Config) -> Result<()> {
    let level = match std::env::var("YANDEX_LOG").as_deref() {
        Ok("debug") => tracing::Level::DEBUG,
        Ok("trace") => tracing::Level::TRACE,
        Ok("warn") => tracing::Level::WARN,
        Ok("error") => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    let _ = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .try_init();
    let db = Db::open(&config.data_dir)?;
    let state = AppState::new(config, db)?;
    let site = &state.site;
    if site.development {
        tracing::warn!(
            "site.base_url ({}) points at this machine: pages are marked noindex and robots.txt disallows everything. Set site.base_url to the public address to be indexed.",
            site.origin
        );
    }
    let address = SocketAddr::new(state.config.server.bind, state.config.server.port);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start the async runtime")?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("listen on {address}"))?;
        let local = listener.local_addr()?;
        println!("Serving on http://{local}");
        serve(state, listener, shutdown_signal()).await
    })
}
