//! Human-friendly progress on stderr and the final run summary.

use std::{
    env,
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    path::Path,
};

use gallery::{Outcome, Progress, Report, Stop};
use url::Url;

/// ANSI styling, enabled only for terminals and when `NO_COLOR` is unset.
#[derive(Clone, Copy)]
pub(crate) struct Style(bool);

impl Style {
    pub(crate) fn for_stream(is_terminal: bool) -> Self {
        Self(is_terminal && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()))
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    fn green(self, text: &str) -> String {
        self.paint("32", text)
    }

    fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }

    fn red(self, text: &str) -> String {
        self.paint("31", text)
    }
}

/// Clears an in-place status line before other text is written to stderr.
pub(crate) const CLEAR_LINE: &str = "\r\x1b[2K";

#[derive(Default)]
struct Tally {
    saved: usize,
    review: usize,
    discarded: usize,
    duplicates: usize,
    unavailable: usize,
}

/// Renders [`Progress`] events: one redrawn status line in a terminal, or
/// one plain line per event when stderr is redirected.
pub(crate) struct ProgressView {
    live: bool,
    style: Style,
    status_shown: bool,
    page: usize,
    max_pages: usize,
    attempt: usize,
    limit: usize,
    tally: Tally,
}

impl ProgressView {
    pub(crate) fn new() -> Self {
        let live = io::stderr().is_terminal();
        Self {
            live,
            style: Style::for_stream(live),
            status_shown: false,
            page: 0,
            max_pages: 0,
            attempt: 0,
            limit: 0,
            tally: Tally::default(),
        }
    }

    pub(crate) fn event(&mut self, event: Progress) {
        match event {
            Progress::ReadingSavedPage => {
                self.page = 1;
                self.max_pages = 1;
                self.status("reading the saved results page…");
            }
            Progress::FetchingPage { page, max_pages } => {
                self.page = page;
                self.max_pages = max_pages;
                self.status(&format!("fetching results page {page}/{max_pages}…"));
            }
            Progress::FetchingOriginal { attempt, limit, .. } => {
                self.attempt = attempt;
                self.limit = limit;
                if self.live {
                    let line = self.bar();
                    self.status(&line);
                }
            }
            Progress::OriginalDone {
                attempt,
                limit,
                outcome,
            } => {
                let (counter, label) = match outcome {
                    Outcome::Saved => (&mut self.tally.saved, "saved"),
                    Outcome::Review => (&mut self.tally.review, "in review"),
                    Outcome::Discarded => (&mut self.tally.discarded, "discarded"),
                    Outcome::Duplicate => (&mut self.tally.duplicates, "duplicate"),
                    Outcome::Unavailable => (&mut self.tally.unavailable, "unavailable"),
                    _ => return,
                };
                *counter += 1;
                if self.live {
                    let line = self.bar();
                    self.status(&line);
                } else {
                    eprintln!("gallery: original {attempt}/{limit}: {label}");
                }
            }
            Progress::UploadingImage => self.status("uploading the image to Yandex…"),
            Progress::UsingReverseSearch => {
                self.line("no related images from the image viewer; using reverse image search");
            }
            Progress::PageProcessed {
                page,
                originals,
                already_archived,
                attempted,
            } => {
                let mut line = format!("page {page}: {originals} results");
                if already_archived > 0 {
                    let _ = write!(line, ", {already_archived} already archived");
                }
                let _ = write!(line, ", {attempted} new");
                self.line(&format!("{} {line}", self.style.green("✓")));
            }
            _ => {}
        }
    }

    /// A line that stays in the scrollback above the status line.
    pub(crate) fn line(&mut self, text: &str) {
        self.clear();
        eprintln!("gallery: {text}");
    }

    /// Remove the status line so the summary starts on a clean line.
    pub(crate) fn clear(&mut self) {
        if self.status_shown {
            eprint!("{CLEAR_LINE}");
            let _ = io::stderr().flush();
            self.status_shown = false;
        }
    }

    fn status(&mut self, text: &str) {
        if self.live {
            eprint!("{CLEAR_LINE}{} {text}", self.style.dim("gallery:"));
            let _ = io::stderr().flush();
            self.status_shown = true;
        } else {
            eprintln!("gallery: {text}");
        }
    }

    fn bar(&self) -> String {
        const WIDTH: usize = 20;
        let filled = (self.attempt * WIDTH)
            .checked_div(self.limit)
            .unwrap_or(0)
            .min(WIDTH);
        let mut line = format!(
            "page {}/{} {}{} {}/{}  {} saved",
            self.page,
            self.max_pages,
            "█".repeat(filled),
            self.style.dim(&"░".repeat(WIDTH - filled)),
            self.attempt,
            self.limit,
            self.tally.saved,
        );
        for (count, label) in [
            (self.tally.review, "in review"),
            (self.tally.discarded, "discarded"),
            (self.tally.duplicates, "duplicates"),
            (self.tally.unavailable, "unavailable"),
        ] {
            if count > 0 {
                let _ = write!(line, " · {count} {label}");
            }
        }
        line
    }
}

/// Settings the summary needs that are not part of the report.
pub(crate) struct SummaryContext<'a> {
    pub(crate) limit: usize,
    pub(crate) destination: Destination<'a>,
}

/// Where the images went.
pub(crate) enum Destination<'a> {
    /// A folder archive; `offline` says whether it has a gallery page.
    Folder { output: &'a Path, offline: bool },
    /// A gallery of the site.
    Gallery { slug: &'a str, data_dir: &'a Path },
}

/// A short, readable account of the run for a terminal.
pub(crate) fn summary(report: &Report, context: &SummaryContext<'_>, style: Style) -> String {
    let (mark, headline) = match report.stop {
        Stop::Limit => (
            style.green("✓"),
            format!("Reached the limit of {} new images.", context.limit),
        ),
        Stop::PageLimit => (
            style.green("✓"),
            format!(
                "Read {} — the --max-pages limit. Raise it to continue.",
                plural(report.pages, "results page")
            ),
        ),
        Stop::SavedPage => (style.green("✓"), "Imported the saved results page.".into()),
        Stop::Exhausted => (style.green("✓"), "No more results.".into()),
        Stop::RepeatedPage => (
            style.green("✓"),
            "Yandex repeated a results page, so the run stopped.".into(),
        ),
        Stop::Interrupted => (
            style.yellow("■"),
            "Interrupted. Completed work is saved; rerun the same command to continue.".into(),
        ),
        _ => (style.green("✓"), "Finished.".into()),
    };
    let mut out = format!("{mark} {}\n\n", style.bold(&headline));
    let rows = [
        ("Saved", report.saved, true, ""),
        ("In review", report.review, true, ""),
        ("Discarded", report.discarded, false, ""),
        (
            "Duplicates",
            report.duplicates,
            true,
            "already archived or identical",
        ),
        ("Unavailable", report.unavailable, true, ""),
        ("Evaluation failures", report.evaluation_failures, false, ""),
    ];
    let width = rows.iter().map(|row| row.0.len()).max().unwrap_or(0);
    for (label, count, always, note) in rows {
        if count == 0 && !always {
            continue;
        }
        let value = format!("{count:>5}");
        let value = if count == 0 { style.dim(&value) } else { value };
        let note = if note.is_empty() || count == 0 {
            String::new()
        } else {
            format!("  {}", style.dim(note))
        };
        let _ = writeln!(out, "  {label:<width$} {value}{note}");
    }
    if !report.warnings.is_empty() {
        let _ = writeln!(out, "\n  {}", style.bold("Warnings"));
        for warning in &report.warnings {
            let _ = writeln!(out, "  {} {warning}", style.red("!"));
        }
        let shown = report.warnings.len();
        let total = report.unavailable + report.evaluation_failures;
        if total > shown {
            let _ = writeln!(
                out,
                "  {}",
                style.dim(&format!("…and {} more", total - shown))
            );
        }
    }
    out.push('\n');
    match context.destination {
        Destination::Folder {
            output,
            offline: true,
        } => {
            let _ = writeln!(
                out,
                "{}  {}",
                style.bold("Gallery"),
                location(&output.join("index.html"))
            );
        }
        Destination::Folder {
            output,
            offline: false,
        } => {
            let _ = writeln!(
                out,
                "{}  {}",
                style.bold("Index"),
                location(&output.join("index.json"))
            );
            let _ = writeln!(
                out,
                "{}",
                style.dim("Add --offline to also build a gallery you can open in a browser.")
            );
        }
        Destination::Gallery { slug, data_dir } => {
            let _ = writeln!(out, "{}  {slug}", style.bold("Gallery"));
            let _ = writeln!(out, "{}  {}", style.bold("Data"), location(data_dir));
        }
    }
    out
}

fn location(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    Url::from_file_path(&absolute)
        .map(String::from)
        .unwrap_or_else(|()| absolute.display().to_string())
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(stop: Stop) -> Report {
        Report {
            stop,
            pages: 2,
            attempted: 56,
            saved: 56,
            review: 0,
            discarded: 0,
            duplicates: 4,
            unavailable: 0,
            evaluation_failures: 0,
            warnings: Vec::new(),
            next_page: None,
        }
    }

    #[test]
    fn summary_explains_the_stop_and_names_the_gallery() {
        let context = SummaryContext {
            limit: 100,
            destination: Destination::Gallery {
                slug: "macro-garden",
                data_dir: Path::new("/tmp/data"),
            },
        };
        let text = summary(&report(Stop::PageLimit), &context, Style(false));
        assert!(text.starts_with("✓ Read 2 results pages — the --max-pages limit."));
        assert!(text.contains("  Saved                  56\n"));
        assert!(text.contains("Duplicates              4  already archived or identical"));
        assert!(!text.contains("Discarded"));
        assert!(text.contains("Gallery  macro-garden\n"));
        #[cfg(unix)]
        assert!(text.contains("Data  file:///tmp/data"));

        let folder = |offline| SummaryContext {
            limit: 100,
            destination: Destination::Folder {
                output: Path::new("/tmp/archive"),
                offline,
            },
        };
        let offline = summary(&report(Stop::Exhausted), &folder(true), Style(false));
        #[cfg(unix)]
        assert!(offline.contains("Gallery  file:///tmp/archive/index.html"));
        #[cfg(not(unix))]
        let _ = offline;
        let indexed = summary(&report(Stop::Exhausted), &folder(false), Style(false));
        #[cfg(unix)]
        assert!(indexed.contains("Index  file:///tmp/archive/index.json"));
        assert!(indexed.contains("Add --offline"));

        let mut interrupted = report(Stop::Interrupted);
        interrupted.unavailable = 12;
        interrupted.warnings = vec!["Original #3 unavailable: HTTP 404".into()];
        let text = summary(&interrupted, &context, Style(false));
        assert!(text.starts_with("■ Interrupted."));
        assert!(text.contains("! Original #3 unavailable: HTTP 404"));
        assert!(text.contains("…and 11 more"));
    }
}
