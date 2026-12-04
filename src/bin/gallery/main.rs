//! Command-line interface of the Yandex Images archive and gallery site.
//!
//! `gallery "query" --output DIR` fills a folder archive; `gallery site …` runs
//! the self-hosted site.

mod admin;
mod archive;
mod args;
mod challenge;
mod collect;
mod enrich;
mod exchange;
mod terminal;

use std::{
    io::{self, IsTerminal},
    process::ExitCode,
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use clap::Parser;
use gallery::{Challenge, Config, Interrupt};

use crate::{
    args::{Cli, Command, Common, SiteArgs, TopCommand},
    challenge::PROMPTING,
    terminal::CLEAR_LINE,
};

/// The first Ctrl+C asks the run to stop after the current request, which
/// keeps everything collected so far. A second one, or one at the
/// verification prompt, exits at once; completed work is already saved.
fn handle_ctrl_c(interrupt: Interrupt) {
    static PRESSES: AtomicUsize = AtomicUsize::new(0);
    let clear = if io::stderr().is_terminal() {
        CLEAR_LINE
    } else {
        ""
    };
    let installed = ctrlc::set_handler(move || {
        if PROMPTING.load(Ordering::SeqCst) || PRESSES.fetch_add(1, Ordering::SeqCst) > 0 {
            eprintln!("{clear}gallery: stopped. Completed work is saved.");
            std::process::exit(130);
        }
        interrupt.trigger();
        eprintln!(
            "{clear}gallery: stopping after the current request… (press Ctrl+C again to quit now)"
        );
    });
    if let Err(error) = installed {
        eprintln!("gallery: Ctrl+C will stop without finishing the current request: {error}");
    }
}

fn load_site_config(common: &Common) -> Result<Config> {
    let mut config = Config::load(common.config.as_deref())?;
    if let Some(dir) = &common.data_dir {
        config.data_dir = dir.clone();
        config.validate()?;
    }
    Ok(config)
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.site {
        Some(TopCommand::Site(site)) => run_site(site),
        None => archive::run(cli.archive),
    }
}

fn run_site(site: SiteArgs) -> Result<ExitCode> {
    let mut config = load_site_config(&site.common)?;
    let common = &site.common;
    match site.command {
        Command::Serve { bind, port } => serve(&mut config, bind, port),
        Command::Collect(args) => collect::collect(common, config, args),
        Command::Similar(args) => collect::similar(common, config, args),
        Command::Upload(args) => collect::upload(common, config, args),
        Command::Import { dir, gallery } => {
            exchange::import(common, &config, &dir, gallery.as_deref())
        }
        Command::Export { slug, dir } => exchange::export(common, &config, &slug, &dir),
        Command::Enrich(args) => enrich::enrich(common, config, args),
        Command::Gallery(command) => admin::gallery(common, &config, command),
        Command::User(command) => admin::user(common, &config, command),
        Command::Token(command) => admin::token(common, &config, command),
    }
}

/// Run the public website until Ctrl+C or SIGTERM. `--bind` and `--port`
/// override `server.bind` and `server.port`.
fn serve(
    config: &mut Config,
    bind: Option<std::net::IpAddr>,
    port: Option<u16>,
) -> Result<ExitCode> {
    if let Some(bind) = bind {
        config.server.bind = bind;
    }
    if let Some(port) = port {
        config.server.port = port;
    }
    config.validate()?;
    gallery::web::run(config.clone())?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("gallery: {error:#}");
            if error
                .downcast_ref::<Challenge>()
                .is_some_and(|challenge| challenge.can_import_results)
            {
                eprintln!("{}", archive::challenge_hint());
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{GalleryCommand, UserCommand};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("yandex").chain(args.iter().copied()))
    }

    /// Parse `gallery site <args>`.
    fn site(args: &[&str]) -> Result<SiteArgs, clap::Error> {
        let args: Vec<_> = std::iter::once("site")
            .chain(args.iter().copied())
            .collect();
        match parse(&args)?.site {
            Some(TopCommand::Site(site)) => Ok(site),
            None => panic!("expected a site command"),
        }
    }

    #[test]
    fn a_plain_query_is_the_folder_archive() {
        let cli = parse(&[
            "red fox",
            "--output",
            "foxes",
            "--offline",
            "--limit",
            "5",
            "--max-pages",
            "3",
            "--domain",
            "yandex.ru",
            "--json",
            "--progress",
            "--no-evaluation",
            "--nonconforming",
            "discard",
            "--orientation",
            "vertical",
            "--on-challenge",
            "stop",
        ])
        .unwrap();
        assert!(cli.site.is_none());
        let archive = cli.archive;
        assert_eq!(archive.input.as_deref(), Some("red fox"));
        assert_eq!(
            archive.output.as_deref(),
            Some(std::path::Path::new("foxes"))
        );
        assert!(archive.offline && archive.json && archive.progress && archive.no_evaluation);
        assert_eq!(archive.limit, Some(5));
        assert!(parse(&["x", "--offline", "--no-offline"]).is_err());
        assert!(parse(&[]).is_err(), "a query or an operation is required");
    }

    #[test]
    fn enrichment_flags_and_command_parse() {
        let archive = parse(&["x", "--enrich"]).unwrap().archive;
        assert!(archive.enrich && !archive.no_enrich);
        assert!(parse(&["x", "--no-enrich"]).unwrap().archive.no_enrich);
        assert!(parse(&["x", "--enrich", "--no-enrich"]).is_err());
        let site = site(&[
            "enrich",
            "--gallery",
            "foxes",
            "--limit",
            "3",
            "--retry-failed",
        ])
        .unwrap();
        let Command::Enrich(args) = site.command else {
            panic!("expected enrich");
        };
        assert_eq!(args.gallery.as_deref(), Some("foxes"));
        assert_eq!(
            (args.limit, args.retry_failed, args.all),
            (Some(3), true, false)
        );
        let Command::Enrich(all) = self::site(&["enrich", "--all"]).unwrap().command else {
            panic!("expected enrich");
        };
        assert!(all.all && all.gallery.is_none());
        assert!(self::site(&["enrich"]).is_err());
        assert!(self::site(&["enrich", "--all", "--gallery", "x"]).is_err());
        let Command::Collect(collect) =
            self::site(&["collect", "fox", "--enrich"]).unwrap().command
        else {
            panic!("expected collect");
        };
        assert!(collect.run.enrich);
    }

    #[test]
    fn archive_operations_need_no_query() {
        let render = parse(&["--render-existing", "-o", "a"]).unwrap().archive;
        assert!(render.render_existing && render.input.is_none());
        assert!(parse(&["--render-existing", "query"]).is_err());
        let similar = parse(&["--similar-to", "test", "--output", "."])
            .unwrap()
            .archive;
        assert_eq!(similar.similar_to.as_deref(), Some("test"));
        assert!(similar.input.is_none());
        assert!(parse(&["--similar-to", "test", "--from-html", "test.html"]).is_err());
        let saved = parse(&[
            "https://yandex.com/images/search?text=x",
            "--from-html",
            "a.html",
        ])
        .unwrap()
        .archive;
        assert!(saved.from_html.is_some());
    }

    #[test]
    fn serve_needs_no_input_and_rejects_archive_inputs() {
        let args = parse(&["--serve", "--output", "a"]).unwrap().archive;
        assert!(args.serve && args.input.is_none());
        assert_eq!(args.port, None);
        assert!(parse(&["--serve", "query"]).is_err());
        let port_only = parse(&["query", "--port", "1"]).unwrap().archive;
        assert!(archive::check_flags(&port_only).is_err());
        let bind_only = parse(&["query", "--bind", "0.0.0.0"]).unwrap().archive;
        assert!(archive::check_flags(&bind_only).is_err());
        let served = parse(&["--serve", "--port", "0", "--bind", "0.0.0.0"])
            .unwrap()
            .archive;
        assert!(archive::check_flags(&served).is_ok());
    }

    #[test]
    fn similar_to_file_needs_no_query_and_excludes_other_inputs() {
        let args = parse(&["--similar-to-file", "fox.jpg", "-o", "a"])
            .unwrap()
            .archive;
        assert_eq!(
            args.similar_to_file.as_deref(),
            Some(std::path::Path::new("fox.jpg"))
        );
        assert!(parse(&["--similar-to-file", "a.jpg", "query"]).is_err());
        assert!(parse(&["--similar-to-file", "a.jpg", "--serve"]).is_err());
    }

    #[test]
    fn the_site_commands_live_under_site() {
        for args in [
            &["serve"][..],
            &["collect", "red fox"],
            &["similar", "--gallery", "g", "--image", "abc"],
            &["upload", "fox.jpg"],
            &["import", "folder"],
            &["export", "slug", "folder"],
            &["gallery", "list"],
            &["user", "list"],
            &["token", "list"],
        ] {
            assert!(site(args).is_ok(), "{args:?}");
        }
        // The site commands are not top-level commands, and a query cannot be mixed with them.
        assert!(parse(&["site"]).is_err());
        assert!(parse(&["--limit", "3", "site", "serve"]).is_err());
        let serve = site(&["serve", "--bind", "0.0.0.0", "--port", "9"]).unwrap();
        assert!(matches!(
            serve.command,
            Command::Serve { port: Some(9), .. }
        ));
    }

    #[test]
    fn import_and_export_take_a_folder() {
        let Command::Import { dir, gallery } = site(&["import", "archive", "--gallery", "foxes"])
            .unwrap()
            .command
        else {
            panic!("expected import")
        };
        assert_eq!(dir, std::path::Path::new("archive"));
        assert_eq!(gallery.as_deref(), Some("foxes"));
        let Command::Export { slug, dir } = site(&["export", "foxes", "out"]).unwrap().command
        else {
            panic!("expected export")
        };
        assert_eq!((slug.as_str(), dir.as_path()), ("foxes", "out".as_ref()));
        assert!(site(&["import"]).is_err());
        assert!(site(&["export", "foxes"]).is_err());
    }

    #[test]
    fn collect_takes_a_query_gallery_and_limits() {
        let cli = site(&[
            "collect",
            "red fox",
            "--gallery",
            "foxes",
            "--limit",
            "5",
            "--progress",
        ])
        .unwrap();
        assert!(cli.common.progress);
        let Command::Collect(args) = cli.command else {
            panic!("expected collect")
        };
        assert_eq!(
            (args.input.as_str(), args.gallery.as_deref(), args.run.limit),
            ("red fox", Some("foxes"), Some(5))
        );
        assert!(site(&["collect"]).is_err());
    }

    #[test]
    fn common_options_work_before_and_after_the_subcommand() {
        let before = site(&["--config", "a.toml", "--json", "gallery", "list"]).unwrap();
        let after = site(&[
            "gallery",
            "list",
            "--config",
            "a.toml",
            "--json",
            "--data-dir",
            "d",
        ])
        .unwrap();
        assert!(before.common.json && after.common.json);
        assert_eq!(
            after.common.data_dir.as_deref(),
            Some(std::path::Path::new("d"))
        );
        assert_eq!(before.common.config, after.common.config);
    }

    #[test]
    fn similar_and_upload_need_their_targets() {
        assert!(site(&["similar", "--gallery", "g"]).is_err());
        assert!(site(&["similar", "--gallery", "g", "--image", "abc"]).is_ok());
        assert!(
            site(&[
                "similar",
                "--gallery",
                "g",
                "--image",
                "abc",
                "--from-html",
                "p.html"
            ])
            .is_err()
        );
        assert!(site(&["upload", "fox.jpg", "--gallery", "g"]).is_ok());
        assert!(site(&["upload"]).is_err());
    }

    #[test]
    fn user_options_describe_a_scoped_moderator() {
        let cli = site(&[
            "user",
            "add",
            "alice",
            "--role",
            "moderator",
            "--password-stdin",
            "--actions",
            "edit,move",
            "--galleries",
            "own",
            "--added-after",
            "2026-12-01",
            "--max-jobs-per-day",
            "10",
        ])
        .unwrap();
        let Command::User(UserCommand::Add {
            name,
            role,
            password_stdin,
            policy,
        }) = cli.command
        else {
            panic!("expected user add")
        };
        assert_eq!(
            (name.as_str(), role.as_str(), password_stdin),
            ("alice", "moderator", true)
        );
        assert_eq!(policy.actions.unwrap(), ["edit", "move"]);
        assert_eq!(policy.max_jobs_per_day, Some(10));
        assert!(site(&["user", "add", "bob", "--role", "root"]).is_err());
        assert!(site(&["user", "edit", "bob", "--disable", "--enable"]).is_err());
    }

    #[test]
    fn serve_validates_the_configuration_before_listening() {
        let mut config = Config::default();
        config.site.items_per_page = 0;
        let error = serve(&mut config, None, Some(0)).unwrap_err();
        assert!(error.to_string().contains("items_per_page"), "{error:#}");
    }

    #[test]
    fn gallery_edit_tags_can_be_replaced_or_cleared() {
        let cli = site(&["gallery", "edit", "g", "--tags", "a,b"]).unwrap();
        let Command::Gallery(GalleryCommand::Edit { tags, .. }) = cli.command else {
            panic!("edit")
        };
        assert_eq!(tags.unwrap(), ["a", "b"]);
        let cli = site(&["gallery", "edit", "g", "--tags"]).unwrap();
        let Command::Gallery(GalleryCommand::Edit { tags, .. }) = cli.command else {
            panic!("edit")
        };
        assert_eq!(tags.unwrap(), Vec::<String>::new());
        assert!(site(&["gallery", "delete", "g"]).is_ok());
    }
}
