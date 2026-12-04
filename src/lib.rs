//! Collect images from Yandex Images into a folder archive or a self-hosted
//! gallery site.
//!
//! The default is a folder: originals, an `index.json` and a self-contained
//! offline gallery (`index.html`) that opens from disk.
//!
//! ```no_run
//! use gallery::{Config, archive};
//!
//! let config = Config::from_toml("[archive]\nlimit = 25\noffline = true")?;
//! let report = archive("Macro photography nature", &config)?;
//! println!("Saved {} originals", report.saved);
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! The same collection can fill a gallery of the site, which keeps its data in
//! SQLite and content-addressed media files:
//!
//! ```no_run
//! use gallery::{Config, Db, SiteSink, collect, gallery_for_input};
//!
//! let config = Config::default();
//! let db = Db::open(&config.data_dir)?;
//! let gallery = gallery_for_input(&db, &config, "Macro photography nature", None, None)?;
//! let mut sink = SiteSink::new(&db, &config, &gallery);
//! let report = collect("Macro photography nature", &mut sink)?;
//! println!("Saved {} images", report.saved);
//! # Ok::<(), anyhow::Error>(())
//! ```

mod archive;
pub mod config;
pub mod db;
mod discovery;
pub mod enrich;
pub mod evaluation;
mod gallery;
mod interrupt;
pub mod llm;
pub mod media;
pub mod net;
pub mod slug;
mod storage;
mod transport;
pub mod util;
pub mod web;

pub use archive::{
    Challenge, Disposition, Origin, Outcome, Picture, Progress, Recorded, Report, Seed, Sink,
    SiteSink, Stop, archive, archive_saved_page, archive_saved_similar_page, archive_similar,
    archive_similar_to_file, archive_with_challenge_retry, archive_with_progress, collect,
    collect_picture, collect_saved_page, collect_saved_similar_page, collect_similar,
    collect_similar_to_file, collect_with_challenge_retry, collect_with_progress,
    create_gallery_for_input, gallery_for_input, generate_offline, import_picture,
};
pub use config::{Config, Rejection, SearchFilters};
pub use db::Db;
pub use discovery::{Candidate, ResultMeta, SUPPORTED_DOMAINS};
pub use interrupt::Interrupt;
pub use media::FileRules;
pub use storage::{
    ExportReport, FolderSink, ImportReport, Manage, Managed, export_gallery, import_folder,
};
