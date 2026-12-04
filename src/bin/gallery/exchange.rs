//! `site import` and `site export`: move galleries between folders and the site.

use std::{
    io::{self, IsTerminal},
    path::Path,
    process::ExitCode,
};

use anyhow::Result;
use gallery::{Config, Db, ExportReport, ImportReport};

use crate::args::Common;

fn json(common: &Common) -> bool {
    common.json || !io::stdout().is_terminal()
}

pub(crate) fn import(
    common: &Common,
    config: &Config,
    dir: &Path,
    gallery: Option<&str>,
) -> Result<ExitCode> {
    let db = Db::open(&config.data_dir)?;
    let report = gallery::import_folder(&db, config, dir, gallery)?;
    if json(common) {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", describe_import(&report));
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn export(common: &Common, config: &Config, slug: &str, dir: &Path) -> Result<ExitCode> {
    let db = Db::open(&config.data_dir)?;
    let report = gallery::export_gallery(&db, config, slug, dir)?;
    if json(common) {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", describe_export(&report, dir));
    }
    Ok(ExitCode::SUCCESS)
}

fn describe_import(report: &ImportReport) -> String {
    let mut out = format!(
        "Imported into gallery {}: {} kept, {} in review, {} already there, {} similar links.\n",
        report.gallery, report.saved, report.review, report.duplicates, report.similar_links
    );
    if report.discarded + report.aliases > 0 {
        out.push_str(&format!(
            "Remembered {} discarded and {} duplicate URLs so they are not fetched again.\n",
            report.discarded, report.aliases
        ));
    }
    if report.skipped > 0 {
        out.push_str(&format!("Skipped {} entries:\n", report.skipped));
        for warning in &report.warnings {
            out.push_str(&format!("  ! {warning}\n"));
        }
    }
    out
}

fn describe_export(report: &ExportReport, dir: &Path) -> String {
    format!(
        "Exported gallery {} to {}: {} kept, {} in review, {} similar links.\nOpen {} in a browser.\n",
        report.gallery,
        dir.display(),
        report.saved,
        report.review,
        report.similar_links,
        dir.join("index.html").display()
    )
}
