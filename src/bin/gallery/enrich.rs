//! `gallery site enrich`: AI text for the pictures of the site.

use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use gallery::{
    Config, Db, Interrupt,
    db::{
        galleries,
        jobs::{self, JobKind},
    },
    enrich::{SiteProgress, SiteScope, run_site},
    media::MediaStore,
};

use crate::{
    args::{Common, EnrichArgs},
    handle_ctrl_c,
    terminal::CLEAR_LINE,
};

pub(crate) fn enrich(common: &Common, config: Config, args: EnrichArgs) -> Result<ExitCode> {
    if !config.enrich.enabled {
        bail!("AI text is off: set `enabled = true` in [enrich] (or YANDEX_ENRICH__ENABLED=true)");
    }
    let db = Db::open(&config.data_dir)?;
    let gallery = match &args.gallery {
        Some(slug) => Some(
            db.read(|conn| galleries::get_by_slug(conn, slug))?
                .with_context(|| format!("there is no gallery {slug:?}"))?,
        ),
        None => None,
    };
    let scope = SiteScope {
        gallery_id: gallery.as_ref().map(|gallery| gallery.id),
        retry_failed: args.retry_failed,
    };
    let media = MediaStore::new(&config.data_dir);
    let interrupt = Interrupt::new();
    handle_ctrl_c(interrupt.clone());
    let show = common.progress || io::stderr().is_terminal();
    let clear = if io::stderr().is_terminal() {
        CLEAR_LINE
    } else {
        ""
    };
    let report = run_site(
        &db,
        &media,
        &config,
        &scope,
        args.limit,
        &interrupt,
        &mut |event: SiteProgress| {
            if show {
                let outcome = event.error.as_deref().map_or_else(
                    || "done".to_owned(),
                    |reason| format!("failed: {}", reason.chars().take(80).collect::<String>()),
                );
                if clear.is_empty() {
                    eprintln!(
                        "gallery: enriched {}/{} ({outcome})",
                        event.handled, event.total
                    );
                } else {
                    eprint!(
                        "{clear}gallery: enriched {}/{} ({outcome})",
                        event.handled, event.total
                    );
                    let _ = io::stderr().flush();
                }
            }
        },
    )?;
    if show && !clear.is_empty() {
        eprint!("{clear}");
    }
    // Jobs that were only waiting for this work are finished with it, unless
    // the run did not get through everything.
    if report.stopped.is_none() && args.limit.is_none() {
        db.write_quiet(|tx| {
            jobs::complete_queued(tx, JobKind::Enrich, scope.gallery_id)?;
            Ok(())
        })?;
    }
    if common.json || !io::stdout().is_terminal() {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "AI text written for {} image(s); {} failed.",
            report.done, report.failed
        );
        for warning in &report.warnings {
            println!("  {warning}");
        }
        match report.stopped {
            Some("rate_limited") => {
                println!(
                    "Stopped: the provider's rate limit was reached. Run the command again later."
                )
            }
            Some(_) => println!("Stopped early; finished work is saved."),
            None => {}
        }
    }
    Ok(match report.stopped {
        Some("interrupted") => ExitCode::from(130),
        Some(_) => ExitCode::FAILURE,
        None => ExitCode::SUCCESS,
    })
}
