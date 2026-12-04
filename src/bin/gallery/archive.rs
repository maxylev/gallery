//! The default mode: collect into a folder archive with an optional offline gallery.

use std::{
    io::{self, IsTerminal},
    process::ExitCode,
};

use anyhow::{Context, Result};
use gallery::{Config, FolderSink, Interrupt, Stop};

use crate::{
    args::ArchiveArgs,
    collect::{Operation, drive},
    handle_ctrl_c,
    terminal::{Destination, Style, SummaryContext, summary},
};

/// The configuration file (if any), then the command line on top of `[archive]`.
pub(crate) fn load_config(cli: &mut ArchiveArgs) -> Result<Config> {
    let mut config = Config::load(cli.config.as_deref())?;
    let archive = &mut config.archive;
    if let Some(output) = cli.output.take() {
        archive.output = output;
    }
    if let Some(domain) = cli.domain.take() {
        archive.domain = domain;
    }
    if let Some(limit) = cli.limit {
        archive.limit = limit;
    }
    if let Some(max_pages) = cli.max_pages {
        archive.max_pages = max_pages;
    }
    if cli.offline || cli.no_offline {
        archive.offline = cli.offline;
    }
    if let Some(policy) = cli.nonconforming {
        archive.nonconforming = policy;
    }
    for (target, value) in [
        (&mut archive.search.orientation, cli.orientation.take()),
        (&mut archive.search.kind, cli.kind.take()),
        (&mut archive.search.color, cli.color.take()),
        (&mut archive.search.size, cli.size.take()),
        (&mut archive.search.format, cli.format.take()),
    ] {
        if value.is_some() {
            *target = value;
        }
    }
    if cli.no_evaluation {
        config.evaluation = None;
    }
    if cli.enrich {
        config.enrich.enabled = true;
        config.enrich.auto = true;
    } else if cli.no_enrich {
        config.enrich.enabled = false;
    }
    config.validate()?;
    Ok(config)
}

// clap counts a boolean flag as always present, so `requires = "serve"` cannot express this.
pub(crate) fn check_flags(cli: &ArchiveArgs) -> Result<()> {
    anyhow::ensure!(cli.serve || cli.port.is_none(), "--port requires --serve");
    anyhow::ensure!(cli.serve || cli.bind.is_none(), "--bind requires --serve");
    Ok(())
}

pub(crate) fn run(mut cli: ArchiveArgs) -> Result<ExitCode> {
    check_flags(&cli)?;
    let output_arg = cli.output.clone();
    let mut config = load_config(&mut cli)?;
    if cli.serve {
        // `--serve --output DIR` is `site serve --data-dir DIR`.
        if let Some(dir) = output_arg {
            config.data_dir = dir;
            config.validate()?;
        }
        return crate::serve(&mut config, cli.bind, cli.port);
    }
    let output = config.archive.output.clone();
    if cli.render_existing {
        FolderSink::generate_offline(&output)?;
        if io::stdout().is_terminal() && !cli.json {
            println!("Gallery rebuilt: {}", output.join("index.html").display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let interrupt = Interrupt::new();
    handle_ctrl_c(interrupt.clone());
    let (operation, mut sink) = if let Some(file) = cli.similar_to_file.as_deref() {
        let sink = FolderSink::for_file(&config, file)?;
        (
            Operation::Upload {
                file,
                results_url: None,
            },
            sink,
        )
    } else if let Some(image) = cli.similar_to.as_deref() {
        let sink = FolderSink::open_existing(&config)?;
        (
            Operation::Similar {
                image,
                results_url: cli.input.as_deref(),
            },
            sink,
        )
    } else {
        let input = cli
            .input
            .as_deref()
            .context("expected a text query or Yandex Images URL")?;
        (
            Operation::Search { input },
            FolderSink::for_input(&config, input)?,
        )
    };
    sink = sink.with_interrupt(interrupt);
    let import = match cli.from_html.clone() {
        Some(html) => Some((
            cli.input
                .clone()
                .context("expected the browser's results URL")?,
            html,
        )),
        None => None,
    };
    let result = drive(&mut sink, operation, import, cli.on_challenge, cli.progress);
    // The folder lock is released before the summary, so another run can start.
    drop(sink);
    let report = result?;
    if let Some(next) = &report.next_page {
        eprintln!("gallery: next results page to open and save in your browser:\n  {next}");
    }
    if cli.json || !io::stdout().is_terminal() {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let context = SummaryContext {
            limit: config.archive.limit,
            destination: Destination::Folder {
                output: &output,
                offline: config.archive.offline,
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

/// What to do after a failed archive run: the saved-page route.
pub(crate) fn challenge_hint() -> &'static str {
    "In the browser, use Save Page As (HTML only) on the results, then run:\n  \
     gallery '<results URL from the browser>' --from-html results.html --progress --offline\n\
     Keep the same --output and --config options, if you used them. For similar\n\
     images, add --similar-to with the image ID (for a picture from your\n\
     computer, the ID printed when it was added)."
}
