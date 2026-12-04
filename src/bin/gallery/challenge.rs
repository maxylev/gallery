//! Interactive handling of Yandex verification challenges.

use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use gallery::{Challenge, Progress, Sink};

use crate::collect::Operation;

/// Set while the CLI waits for a verification choice, so Ctrl+C exits at once.
pub(crate) static PROMPTING: AtomicBool = AtomicBool::new(false);

pub(crate) enum PromptDecision {
    Retry,
    Import { url: String, html: PathBuf },
    Stop,
}

pub(crate) fn archive_interactive(
    operation: Operation<'_>,
    collector: &mut impl Sink,
    mut progress: impl FnMut(Progress),
) -> Result<gallery::Report> {
    let mut pending = None;
    let result = operation.online(collector, &mut progress, |challenge| {
        PROMPTING.store(true, Ordering::SeqCst);
        let choice = prompt_challenge(
            challenge,
            &mut io::stdin().lock(),
            &mut io::stderr().lock(),
            open_in_browser,
        );
        PROMPTING.store(false, Ordering::SeqCst);
        match choice {
            Ok(PromptDecision::Retry) => true,
            Ok(PromptDecision::Import { url, html }) => {
                pending = Some((url, html));
                false
            }
            Ok(PromptDecision::Stop) => false,
            Err(error) => {
                eprintln!("gallery: unable to read verification choice: {error}");
                false
            }
        }
    });
    match (result, pending) {
        // A bare challenge means the run stopped cleanly with its work saved.
        // Do not hide another failure by importing.
        (Err(error), Some((url, html)))
            if error.is::<Challenge>() && error.chain().count() == 1 =>
        {
            eprintln!("gallery: switching to saved results in the same destination");
            operation.import(&url, html, collector, progress)
        }
        (result, _) => result,
    }
}

fn prompt_challenge(
    challenge: &Challenge,
    input: &mut impl BufRead,
    output: &mut impl Write,
    mut open: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<PromptDecision> {
    writeln!(output, "\ngallery: {challenge}")?;
    writeln!(
        output,
        "Solve the CAPTCHA in your browser, then press Enter here to continue. \
         There is no code to paste."
    )?;
    loop {
        writeln!(output, "  [o] Open the CAPTCHA in your browser")?;
        writeln!(output, "  [r] Continue: repeat the blocked request (Enter)")?;
        if challenge.can_import_results {
            writeln!(output, "  [i] Import a results page saved in the browser")?;
        }
        writeln!(output, "  [q] Stop and keep what was collected")?;
        match ask(input, output, "Choose: ")?.as_deref() {
            Some("" | "r" | "R") => return Ok(PromptDecision::Retry),
            Some("q" | "Q") | None => return Ok(PromptDecision::Stop),
            Some("o" | "O") => match open(challenge.url.as_str()) {
                Ok(()) => writeln!(output, "Opened. Solve it, then press Enter to continue.")?,
                Err(error) => writeln!(
                    output,
                    "Could not open a browser ({error}); copy the link above instead."
                )?,
            },
            Some("i" | "I") if challenge.can_import_results => {
                writeln!(
                    output,
                    "In your browser, save the verified results using Save Page As → HTML only."
                )?;
                let Some(url) = ask(input, output, "Results URL (not the CAPTCHA URL): ")? else {
                    return Ok(PromptDecision::Stop);
                };
                let Some(html) = ask(input, output, "Path to the saved HTML file: ")? else {
                    return Ok(PromptDecision::Stop);
                };
                if !url.is_empty() && !html.is_empty() {
                    return Ok(PromptDecision::Import {
                        url,
                        html: html.into(),
                    });
                }
                writeln!(output, "Both the results URL and HTML path are required.")?;
            }
            _ => writeln!(output, "Choose one of the options above.")?,
        }
    }
}

/// Open `url` with the system's default browser.
fn open_in_browser(url: &str) -> io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        // `start` would split the URL at `&`; this handler takes it whole.
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    let status = command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("the opener exited with {status}")))
    }
}

fn ask(
    input: &mut impl BufRead,
    output: &mut impl Write,
    label: &str,
) -> io::Result<Option<String>> {
    write!(output, "{label}")?;
    output.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenge(can_import_results: bool) -> Challenge {
        Challenge {
            url: "https://yandex.kz/showcaptcha?state=fixture"
                .parse()
                .unwrap(),
            can_import_results,
        }
    }

    fn no_open(_: &str) -> io::Result<()> {
        panic!("the browser should not open")
    }

    #[test]
    fn the_captcha_can_be_opened_before_continuing() {
        let mut opened = Vec::new();
        let mut output = Vec::new();
        let choice = prompt_challenge(&challenge(false), &mut &b"o\n\n"[..], &mut output, |url| {
            opened.push(url.to_owned());
            Ok(())
        })
        .unwrap();
        assert!(matches!(choice, PromptDecision::Retry));
        assert_eq!(opened, ["https://yandex.kz/showcaptcha?state=fixture"]);
        let failed = prompt_challenge(&challenge(false), &mut &b"o\nq\n"[..], &mut output, |_| {
            Err(io::Error::other("no browser"))
        })
        .unwrap();
        assert!(matches!(failed, PromptDecision::Stop));
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("copy the link above")
        );
    }

    #[test]
    fn pressing_enter_retries_but_eof_exits() {
        let mut output = Vec::new();
        assert!(matches!(
            prompt_challenge(&challenge(true), &mut &b"\n"[..], &mut output, no_open).unwrap(),
            PromptDecision::Retry
        ));
        assert!(matches!(
            prompt_challenge(&challenge(true), &mut &b""[..], &mut output, no_open).unwrap(),
            PromptDecision::Stop
        ));
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("showcaptcha?state=fixture")
        );
    }

    #[test]
    fn prompt_accepts_a_browser_results_url_and_file_path_with_spaces() {
        let input =
            b"i\nhttps://yandex.kz/images/search?text=fixture&p=2\nfolder/My Results.html\n";
        let choice =
            prompt_challenge(&challenge(true), &mut &input[..], &mut Vec::new(), no_open).unwrap();
        let PromptDecision::Import { url, html } = choice else {
            panic!("expected import")
        };
        assert!(url.ends_with("&p=2"));
        assert_eq!(html, PathBuf::from("folder/My Results.html"));
    }

    #[test]
    fn file_import_is_not_offered_for_original_downloads() {
        let mut output = Vec::new();
        let choice =
            prompt_challenge(&challenge(false), &mut &b"i\nq\n"[..], &mut output, no_open).unwrap();
        assert!(matches!(choice, PromptDecision::Stop));
        assert!(!String::from_utf8(output).unwrap().contains("[i]"));
    }
}
