//! The command-line grammar.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum, builder::PossibleValuesParser};
use gallery::{
    Rejection, SUPPORTED_DOMAINS,
    db::{galleries::GalleryStatus, users::Role},
};

/// `gallery "query" --output DIR` archives into a folder; `gallery site …` runs the site.
#[derive(Debug, Parser)]
#[command(
    version,
    about,
    propagate_version = true,
    args_conflicts_with_subcommands = true
)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) archive: ArchiveArgs,
    #[command(subcommand)]
    pub(crate) site: Option<TopCommand>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum TopCommand {
    /// The self-hosted gallery site: serve, collect, import, export and manage it.
    Site(SiteArgs),
}

/// The folder archive: the default mode, with `index.json` and an optional offline gallery.
#[derive(Debug, Args)]
pub(crate) struct ArchiveArgs {
    /// Text query or a Yandex Images search, viewer, or similar-results URL.
    #[arg(required_unless_present_any = ["render_existing", "similar_to", "similar_to_file", "serve"])]
    pub(crate) input: Option<String>,
    /// Read an explicit TOML configuration file.
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,
    /// Archive directory (default: archive.output, or yandex-archive).
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,
    /// Yandex domain for text queries and generated similar searches.
    #[arg(long, value_parser = PossibleValuesParser::new(SUPPORTED_DOMAINS))]
    pub(crate) domain: Option<String>,
    /// Maximum number of distinct new original URLs attempted (default: 100).
    #[arg(short, long)]
    pub(crate) limit: Option<usize>,
    /// Maximum result pages loaded (default: 2).
    #[arg(long)]
    pub(crate) max_pages: Option<usize>,
    /// Show page and download progress on stderr.
    #[arg(long)]
    pub(crate) progress: bool,
    /// Print the final report as JSON, even in a terminal (the default when stdout is redirected).
    #[arg(long)]
    pub(crate) json: bool,
    /// Generate a local HTML gallery, with no network dependencies.
    #[arg(long, conflicts_with = "no_offline")]
    pub(crate) offline: bool,
    /// Override offline = true from a TOML configuration.
    #[arg(long)]
    pub(crate) no_offline: bool,
    /// Run the site (shorthand for `gallery site serve`; --output names its data directory).
    #[arg(long, conflicts_with_all = ["input", "similar_to", "similar_to_file", "render_existing", "from_html"])]
    pub(crate) serve: bool,
    /// Address for --serve to listen on (default: 127.0.0.1; use 0.0.0.0 in a container).
    #[arg(long, value_name = "IP")]
    pub(crate) bind: Option<std::net::IpAddr>,
    /// Port for --serve (default: 8787; 0 picks a free port).
    #[arg(long)]
    pub(crate) port: Option<u16>,
    /// Regenerate an existing gallery from its JSON index, without using the network.
    #[arg(long, conflicts_with_all = ["input", "no_offline", "similar_to", "similar_to_file"])]
    pub(crate) render_existing: bool,
    /// Import one results page saved as HTML in your browser; INPUT is its final URL.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "render_existing",
        requires = "input"
    )]
    pub(crate) from_html: Option<PathBuf>,
    /// Archive related images for a local image ID; optionally supply Yandex's similar-results URL.
    #[arg(long, value_name = "IMAGE_ID")]
    pub(crate) similar_to: Option<String>,
    /// Find images similar to a picture on your computer; it is added to --output.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["input", "similar_to", "from_html"])]
    pub(crate) similar_to_file: Option<PathBuf>,
    /// How to handle verification during HTTP archiving.
    #[arg(long, value_enum, default_value = "auto")]
    pub(crate) on_challenge: OnChallenge,
    /// Yandex search orientation (e.g. vertical).
    #[arg(long)]
    pub(crate) orientation: Option<String>,
    /// Yandex search image kind (e.g. photo).
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Yandex search color (e.g. orange).
    #[arg(long)]
    pub(crate) color: Option<String>,
    /// Yandex search image size (e.g. large).
    #[arg(long)]
    pub(crate) size: Option<String>,
    /// Yandex search file format (e.g. png).
    #[arg(long)]
    pub(crate) format: Option<String>,
    /// Where locally nonconforming images go.
    #[arg(long, value_enum)]
    pub(crate) nonconforming: Option<Rejection>,
    /// Disable remote evaluation enabled in TOML.
    #[arg(long)]
    pub(crate) no_evaluation: bool,
    /// Write AI titles, alt texts, descriptions and tags for new images (needs the `[llm]` key).
    #[arg(long, conflicts_with = "no_enrich")]
    pub(crate) enrich: bool,
    /// Turn off the AI text enabled in TOML.
    #[arg(long)]
    pub(crate) no_enrich: bool,
}

/// `gallery site …`.
#[derive(Debug, Args)]
pub(crate) struct SiteArgs {
    #[command(flatten)]
    pub(crate) common: Common,
    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Options every site command accepts.
#[derive(Debug, Args)]
pub(crate) struct Common {
    /// Read this TOML configuration file (see config.example.toml).
    #[arg(long, global = true, value_name = "FILE")]
    pub(crate) config: Option<PathBuf>,
    /// The data directory (default: `data_dir` from the configuration, or `data`).
    #[arg(long, global = true, value_name = "DIR")]
    pub(crate) data_dir: Option<PathBuf>,
    /// Print results as JSON, even in a terminal (the default when stdout is redirected).
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Show page and download progress on stderr.
    #[arg(long, global = true)]
    pub(crate) progress: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Run the web server.
    Serve {
        /// Address to listen on (default: server.bind).
        #[arg(long, value_name = "IP")]
        bind: Option<std::net::IpAddr>,
        /// Port to listen on (default: server.port; 0 picks a free port).
        #[arg(long)]
        port: Option<u16>,
    },
    /// Collect images for a text query or a Yandex Images URL into a gallery.
    Collect(CollectArgs),
    /// Collect images similar to a picture of a gallery.
    Similar(SimilarArgs),
    /// Add a picture from your computer to a gallery and collect similar images.
    Upload(UploadArgs),
    /// Publish a folder archive (made by `gallery "query" --output DIR`) as a gallery.
    Import {
        /// The archive folder (a version 1 or 2 `index.json`).
        dir: PathBuf,
        /// Import into this gallery (created if it does not exist); default: a new gallery.
        #[arg(long, value_name = "SLUG")]
        gallery: Option<String>,
    },
    /// Write a gallery as a folder archive with an offline gallery page.
    Export {
        /// The gallery to export.
        slug: String,
        /// The folder to write; it must not hold an archive yet.
        dir: PathBuf,
    },
    /// Write AI titles, alt texts, descriptions and tags for images that have none.
    Enrich(EnrichArgs),
    /// List, show, edit and delete galleries.
    #[command(subcommand)]
    Gallery(GalleryCommand),
    /// Manage staff accounts.
    #[command(subcommand)]
    User(UserCommand),
    /// Manage API tokens.
    #[command(subcommand)]
    Token(TokenCommand),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum OnChallenge {
    /// Prompt in a terminal; otherwise stop without waiting.
    Auto,
    /// Require a terminal and prompt when challenged.
    Prompt,
    /// Always stop without prompting.
    Stop,
}

/// Limits and filters shared by the collecting commands.
#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Maximum number of distinct new original URLs attempted (default: archive.limit).
    #[arg(short, long)]
    pub(crate) limit: Option<usize>,
    /// Maximum result pages loaded (default: archive.max_pages).
    #[arg(long)]
    pub(crate) max_pages: Option<usize>,
    /// How to handle verification during HTTP collection.
    #[arg(long, value_enum, default_value = "auto")]
    pub(crate) on_challenge: OnChallenge,
    /// Where locally nonconforming images go.
    #[arg(long, value_enum)]
    pub(crate) nonconforming: Option<Rejection>,
    /// Disable the `[evaluation]` check enabled in the configuration.
    #[arg(long)]
    pub(crate) no_evaluation: bool,
    /// Mark new images for AI text and queue the enrichment job (needs `[enrich]`).
    #[arg(long, conflicts_with = "no_enrich")]
    pub(crate) enrich: bool,
    /// Turn off the AI text enabled in the configuration.
    #[arg(long)]
    pub(crate) no_enrich: bool,
}

#[derive(Debug, Args)]
pub(crate) struct CollectArgs {
    /// Text query or a Yandex Images search, viewer, or similar-results URL.
    pub(crate) input: String,
    /// Collect into this gallery (created if it does not exist); default: a new gallery.
    #[arg(long, value_name = "SLUG")]
    pub(crate) gallery: Option<String>,
    /// Yandex domain for text queries and generated similar searches.
    #[arg(long, value_parser = PossibleValuesParser::new(SUPPORTED_DOMAINS))]
    pub(crate) domain: Option<String>,
    /// Import one results page saved as HTML in your browser; INPUT is its final URL.
    #[arg(long, value_name = "FILE")]
    pub(crate) from_html: Option<PathBuf>,
    /// Yandex search orientation (e.g. vertical).
    #[arg(long)]
    pub(crate) orientation: Option<String>,
    /// Yandex search image kind (e.g. photo).
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Yandex search color (e.g. orange).
    #[arg(long)]
    pub(crate) color: Option<String>,
    /// Yandex search image size (e.g. large).
    #[arg(long)]
    pub(crate) size: Option<String>,
    /// Yandex search file format (e.g. png).
    #[arg(long)]
    pub(crate) format: Option<String>,
    #[command(flatten)]
    pub(crate) run: RunArgs,
}

#[derive(Debug, Args)]
pub(crate) struct EnrichArgs {
    /// Only the images of this gallery.
    #[arg(
        long,
        value_name = "SLUG",
        conflicts_with = "all",
        required_unless_present = "all"
    )]
    pub(crate) gallery: Option<String>,
    /// Every gallery.
    #[arg(long)]
    pub(crate) all: bool,
    /// Stop after this many images.
    #[arg(short, long)]
    pub(crate) limit: Option<usize>,
    /// Also try the images whose earlier attempt failed.
    #[arg(long)]
    pub(crate) retry_failed: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SimilarArgs {
    /// The gallery that holds the picture.
    #[arg(long, value_name = "SLUG")]
    pub(crate) gallery: String,
    /// The picture's key (shown in its URL and by `gallery show`).
    #[arg(long, value_name = "KEY")]
    pub(crate) image: String,
    /// Use this Yandex viewer or similar-results URL instead of searching.
    #[arg(long, value_name = "URL")]
    pub(crate) results_url: Option<String>,
    /// Import the similar-results page saved as HTML in your browser; needs --results-url.
    #[arg(long, value_name = "FILE", requires = "results_url")]
    pub(crate) from_html: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) run: RunArgs,
}

#[derive(Debug, Args)]
pub(crate) struct UploadArgs {
    /// A picture on your computer.
    pub(crate) file: PathBuf,
    /// Add it to this gallery (created if it does not exist); default: a new gallery.
    #[arg(long, value_name = "SLUG")]
    pub(crate) gallery: Option<String>,
    /// Import the similar-results page saved as HTML in your browser; needs --results-url.
    #[arg(long, value_name = "FILE", requires = "results_url")]
    pub(crate) from_html: Option<PathBuf>,
    /// The Yandex similar-results URL of the saved page.
    #[arg(long, value_name = "URL")]
    pub(crate) results_url: Option<String>,
    #[command(flatten)]
    pub(crate) run: RunArgs,
}

#[derive(Debug, Subcommand)]
pub(crate) enum GalleryCommand {
    /// List galleries.
    List {
        /// new, popular, trending, updated or largest.
        #[arg(long, default_value = "new")]
        sort: String,
        /// Only galleries with this tag.
        #[arg(long)]
        tag: Option<String>,
        /// The page of results, from 1.
        #[arg(long, default_value_t = 1)]
        page: u32,
        /// Galleries per page.
        #[arg(long, default_value_t = 50)]
        per_page: u32,
    },
    /// Show a gallery's details.
    Show { slug: String },
    /// Change a gallery.
    Edit {
        slug: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// public or hidden.
        #[arg(long, value_parser = parse_status)]
        status: Option<GalleryStatus>,
        /// Replace the tags with this comma-separated list (empty removes them all).
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        tags: Option<Vec<String>>,
        /// Use this image (its key) as the cover.
        #[arg(long, value_name = "KEY")]
        cover: Option<String>,
    },
    /// Delete a gallery with all its images.
    Delete {
        slug: String,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
    },
}

fn parse_status(text: &str) -> Result<GalleryStatus, String> {
    text.parse()
        .map_err(|error: anyhow::Error| error.to_string())
}

fn parse_role(text: &str) -> Result<Role, String> {
    text.parse()
        .map_err(|error: anyhow::Error| error.to_string())
}

/// What a moderator may do.
#[derive(Debug, Args, Default)]
pub(crate) struct PolicyArgs {
    /// Comma-separated: create, collect, upload, edit, move, delete, export, jobs.
    #[arg(long, value_delimiter = ',', num_args = 0..)]
    pub(crate) actions: Option<Vec<String>>,
    /// Which galleries: `own`, `all`, or a comma-separated list of slugs.
    #[arg(long)]
    pub(crate) galleries: Option<String>,
    /// Only items added on or after this UTC date (YYYY-MM-DD, or `none`).
    #[arg(long, value_name = "DATE")]
    pub(crate) added_after: Option<String>,
    /// Only items added before this UTC date (YYYY-MM-DD, or `none`).
    #[arg(long, value_name = "DATE")]
    pub(crate) added_before: Option<String>,
    /// Collection jobs per day (0 for no limit).
    #[arg(long, value_name = "N")]
    pub(crate) max_jobs_per_day: Option<u32>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum UserCommand {
    /// Add a staff account.
    Add {
        name: String,
        /// admin or moderator.
        #[arg(long, value_parser = parse_role, default_value = "moderator")]
        role: Role,
        /// Read the password from one line of standard input.
        #[arg(long)]
        password_stdin: bool,
        #[command(flatten)]
        policy: PolicyArgs,
    },
    /// List staff accounts.
    List,
    /// Change an account.
    Edit {
        name: String,
        #[arg(long, value_parser = parse_role)]
        role: Option<Role>,
        /// Set a new password from one line of standard input.
        #[arg(long)]
        password_stdin: bool,
        #[command(flatten)]
        policy: PolicyArgs,
        /// Block the account and end its sessions.
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
        #[arg(long)]
        enable: bool,
    },
    /// Delete an account with its sessions and tokens.
    Remove {
        name: String,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum TokenCommand {
    /// Create an API token; it is shown once.
    Create {
        /// The account the token acts as.
        user: String,
        /// A label to recognize the token by.
        #[arg(long)]
        name: String,
        /// Make the token expire after this many days.
        #[arg(long, value_name = "DAYS")]
        expires_in_days: Option<u32>,
    },
    /// List tokens (never their secrets).
    List {
        /// Only tokens of this account.
        #[arg(long)]
        user: Option<String>,
    },
    /// Revoke a token by its ID.
    Revoke { id: i64 },
}
