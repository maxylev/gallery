//! The collecting commands of the site (`collect`, `similar`, `upload`) and the
//! operations they share with the folder archive.

use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use gallery::{
    Challenge, Config, Db, Interrupt, Progress, Report, Sink, SiteSink, Stop,
    db::galleries::{self, Gallery, NewGallery},
};
use serde::Serialize;

use crate::{
    args::{CollectArgs, Common, OnChallenge, RunArgs, SimilarArgs, UploadArgs},
    challenge::archive_interactive,
    handle_ctrl_c,
    terminal::{Destination, ProgressView, Style, SummaryContext, summary},
};

/// What to collect.
#[derive(Clone, Copy)]
pub(crate) enum Operation<'a> {
    Search {
        input: &'a str,
    },
    Similar {
        image: &'a str,
        results_url: Option<&'a str>,
    },
    Upload {
        file: &'a Path,
        results_url: Option<&'a str>,
    },
}

impl Operation<'_> {
    pub(crate) fn online(
        self,
        sink: &mut impl Sink,
        progress: impl FnMut(Progress),
        retry: impl FnMut(&Challenge) -> bool,
    ) -> Result<Report> {
        match self {
            Self::Search { input } => {
                gallery::collect_with_challenge_retry(input, sink, progress, retry)
            }
            Self::Similar { image, results_url } => {
                gallery::collect_similar(image, results_url, sink, progress, retry)
            }
            Self::Upload { file, results_url } => {
                // Show the picture's ID before searching: a saved results page
                // for it is imported with `--similar-to <ID> --from-html`.
                let picture = gallery::collect_picture(file, sink)?;
                eprintln!("gallery: the picture is image {}", picture.key);
                gallery::collect_similar(&picture.key, results_url, sink, progress, retry)
            }
        }
    }

    pub(crate) fn import(
        self,
        url: &str,
        html: PathBuf,
        sink: &mut impl Sink,
        progress: impl FnMut(Progress),
    ) -> Result<Report> {
        match self {
            Self::Search { .. } => gallery::collect_saved_page(url, html, sink, progress),
            Self::Similar { image, .. } => {
                gallery::collect_saved_similar_page(image, url, html, sink, progress)
            }
            Self::Upload { file, .. } => {
                // Already stored by the online run; this only looks up its ID.
                let picture = gallery::collect_picture(file, sink)?;
                gallery::collect_saved_similar_page(&picture.key, url, html, sink, progress)
            }
        }
    }

    /// The command that finishes this operation with a saved page.
    fn site_import_hint(self, gallery: &str) -> String {
        match self {
            Self::Search { .. } => format!(
                "gallery site collect '<results URL from the browser>' --gallery {gallery} --from-html results.html --progress"
            ),
            Self::Similar { image, .. } => format!(
                "gallery site similar --gallery {gallery} --image {image} --results-url '<results URL from the browser>' --from-html results.html --progress"
            ),
            Self::Upload { file, .. } => format!(
                "gallery site upload {} --gallery {gallery} --results-url '<results URL from the browser>' --from-html results.html --progress",
                file.display()
            ),
        }
    }
}

/// The result of a run: the gallery and its report.
#[derive(Serialize)]
struct Output<'a> {
    gallery: &'a str,
    #[serde(flatten)]
    report: &'a Report,
}

fn apply_run_args(config: &mut Config, run: &RunArgs) {
    let archive = &mut config.archive;
    if let Some(limit) = run.limit {
        archive.limit = limit;
    }
    if let Some(max_pages) = run.max_pages {
        archive.max_pages = max_pages;
    }
    if let Some(policy) = run.nonconforming {
        archive.nonconforming = policy;
    }
    if run.no_evaluation {
        config.evaluation = None;
    }
    if run.enrich {
        config.enrich.enabled = true;
        config.enrich.auto = true;
    } else if run.no_enrich {
        config.enrich.enabled = false;
    }
}

pub(crate) fn collect(common: &Common, mut config: Config, args: CollectArgs) -> Result<ExitCode> {
    apply_run_args(&mut config, &args.run);
    if let Some(domain) = args.domain {
        config.archive.domain = domain;
    }
    let search = &mut config.archive.search;
    for (target, value) in [
        (&mut search.orientation, args.orientation),
        (&mut search.kind, args.kind),
        (&mut search.color, args.color),
        (&mut search.size, args.size),
        (&mut search.format, args.format),
    ] {
        if value.is_some() {
            *target = value;
        }
    }
    config.validate()?;
    let db = Db::open(&config.data_dir)?;
    let gallery =
        gallery::gallery_for_input(&db, &config, &args.input, args.gallery.as_deref(), None)?;
    execute(
        common,
        &config,
        &db,
        &gallery,
        Operation::Search { input: &args.input },
        args.from_html.map(|html| (args.input.clone(), html)),
        args.run.on_challenge,
    )
}

pub(crate) fn similar(common: &Common, mut config: Config, args: SimilarArgs) -> Result<ExitCode> {
    apply_run_args(&mut config, &args.run);
    config.validate()?;
    let db = Db::open(&config.data_dir)?;
    let gallery = db
        .read(|conn| galleries::get_by_slug(conn, &args.gallery))?
        .with_context(|| format!("there is no gallery {:?}", args.gallery))?;
    let import = args.from_html.zip(args.results_url.clone());
    execute(
        common,
        &config,
        &db,
        &gallery,
        Operation::Similar {
            image: &args.image,
            results_url: args.results_url.as_deref(),
        },
        import.map(|(html, url)| (url, html)),
        args.run.on_challenge,
    )
}

pub(crate) fn upload(common: &Common, mut config: Config, args: UploadArgs) -> Result<ExitCode> {
    apply_run_args(&mut config, &args.run);
    config.validate()?;
    let db = Db::open(&config.data_dir)?;
    let title = args
        .file
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or_else(|| "Uploaded pictures".into());
    let gallery = db.write(|tx| {
        if let Some(slug) = &args.gallery
            && let Some(existing) = galleries::get_by_slug(tx, slug)?
        {
            return Ok(existing);
        }
        galleries::create(
            tx,
            &NewGallery {
                slug: args.gallery.clone(),
                ..NewGallery::new(title)
            },
        )
    })?;
    let import = args.from_html.zip(args.results_url.clone());
    execute(
        common,
        &config,
        &db,
        &gallery,
        Operation::Upload {
            file: &args.file,
            results_url: args.results_url.as_deref(),
        },
        import.map(|(html, url)| (url, html)),
        args.run.on_challenge,
    )
}

/// Run `operation` against `sink`: online (prompting at a challenge when
/// asked to and possible) or from a saved results page. Shows progress on
/// stderr when `show_progress` is set.
pub(crate) fn drive<S: Sink>(
    sink: &mut S,
    operation: Operation<'_>,
    import: Option<(String, PathBuf)>,
    on_challenge: OnChallenge,
    show_progress: bool,
) -> Result<Report> {
    let mut view = show_progress.then(ProgressView::new);
    let progress = |event: Progress| {
        if let Some(view) = view.as_mut() {
            view.event(event);
        }
    };
    let result = if let Some((url, html)) = import {
        operation.import(&url, html, sink, progress)
    } else {
        let terminal = io::stdin().is_terminal() && io::stderr().is_terminal();
        let prompt = match on_challenge {
            OnChallenge::Auto => terminal,
            OnChallenge::Prompt => {
                if !terminal {
                    bail!("--on-challenge prompt requires terminal input and stderr");
                }
                true
            }
            OnChallenge::Stop => false,
        };
        if prompt {
            archive_interactive(operation, sink, progress)
        } else {
            operation.online(sink, progress, |_| false)
        }
    };
    if let Some(view) = view.as_mut() {
        view.clear();
    }
    result
}

fn execute(
    common: &Common,
    config: &Config,
    db: &Db,
    gallery: &Gallery,
    operation: Operation<'_>,
    import: Option<(String, PathBuf)>,
    on_challenge: OnChallenge,
) -> Result<ExitCode> {
    let interrupt = Interrupt::new();
    handle_ctrl_c(interrupt.clone());
    let mut sink = SiteSink::new(db, config, gallery).with_interrupt(interrupt);
    let report = match drive(&mut sink, operation, import, on_challenge, common.progress) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("gallery: {error:#}");
            if error
                .downcast_ref::<Challenge>()
                .is_some_and(|challenge| challenge.can_import_results)
            {
                eprintln!(
                    "In the browser, use Save Page As (HTML only) on the results, then run:\n  {}\n\
                     Keep the same --data-dir and --config options, if you used them.",
                    operation.site_import_hint(&gallery.slug)
                );
            }
            return Ok(ExitCode::FAILURE);
        }
    };
    if let Some(next) = &report.next_page {
        eprintln!("gallery: next results page to open and save in your browser:\n  {next}");
    }
    if common.json || !io::stdout().is_terminal() {
        let output = Output {
            gallery: &gallery.slug,
            report: &report,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        let context = SummaryContext {
            limit: config.archive.limit,
            destination: Destination::Gallery {
                slug: &gallery.slug,
                data_dir: &config.data_dir,
            },
        };
        print!("{}", summary(&report, &context, Style::for_stream(true)));
    }
    Ok(if report.stop == Stop::Interrupted {
        ExitCode::from(130)
    } else {
        ExitCode::SUCCESS
    })
}
