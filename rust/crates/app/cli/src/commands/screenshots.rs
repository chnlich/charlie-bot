//! The `screenshots` verbs: the screenshot checks a web page change passes before it merges.
//!
//! `check` reads the changed paths on stdin, one per line, and passes at once when none alters a CharlieBot
//! web page. `--base` and `--head` name the revisions of the current repository that decide each listed Rust page
//! source by its served code (`web_screenshots::web_page_paths`). Without `--base`, a listed Rust page source counts as
//! a web page change, and its reason is printed. Otherwise the directory it names must hold two PNGs of each window
//! size, the states before and after the change, except the Demo files the PR body names, and the review record it
//! names must show a read of each screenshot the PR body names. The pass prints a `web page change: <n> path(s)` line,
//! which is how a caller tells a web page change from any other. `sizes` prints each window size, one `WIDTHxHEIGHT`
//! per line, which is how `scripts/live-capture.sh` reads the set for its live capture without a second copy of it.
//! `resolve` asks the live server whether it resolves one View line's view, which the capture stage checks before it
//! captures that view.
//!
//! Exit codes: 0 passed, 1 a missing or mismatched screenshot or a view the live server does not resolve, 2 a usage
//! error.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::web_screenshots;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "screenshots", about = "Check the screenshots that a web page change carries")]
struct ScreenshotsCli {
  #[command(subcommand)]
  command: ScreenshotsCommand,
}

#[derive(Subcommand)]
enum ScreenshotsCommand {
  /// Read the changed paths on stdin; with a web page change, require two PNGs of each window size in --dir, except
  /// the Demo files the --pr-body names, and a review record that shows a read of each screenshot the --pr-body names.
  Check {
    /// The evidence directory that holds the round's before and after screenshots.
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// The PR body: its Demo files are exempt from the window-size rule, and its screenshot file names are the ones
    /// the review record must show a read of.
    #[arg(long, value_name = "FILE")]
    pr_body: Option<PathBuf>,
    /// The review's `events.ndjson`: the raw event stream that `charliebot backend run` wrote in the review's
    /// directory.
    #[arg(long, value_name = "FILE")]
    review_record: Option<PathBuf>,
    /// The base revision of the change: each listed Rust page source counts by its served code between the merge base
    /// of this revision and --head. Without it, a listed Rust page source counts as a web page change.
    #[arg(long, value_name = "REV")]
    base: Option<String>,
    /// The head revision of the change, in the current repository.
    #[arg(long, value_name = "REV", default_value = "HEAD")]
    head: String,
  },
  /// Print each CSS window size, one `WIDTHxHEIGHT` per line.
  Sizes,
  /// Pass when the live server resolves the View line: a `/?session=<id>` view names a session the server's known
  /// state matches, and any other view answers 2xx. With --record, a session view is judged by the sessions that record
  /// lists, and the server is not asked.
  Resolve {
    /// The View line as a PR body writes it: `View: <URL>`, or `View (not-found): <URL>` for a session the server does
    /// not know.
    view: String,
    /// The live sessions record (`live-sessions.tsv`) that judges a session view in place of the live server.
    #[arg(long, value_name = "FILE")]
    record: Option<PathBuf>,
  },
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: ScreenshotsCli = cli_args::parse("charliebot screenshots", args);
  match cli.command {
    ScreenshotsCommand::Check { dir, pr_body, review_record, base, head } => {
      check(dir.as_deref(), pr_body.as_deref(), review_record.as_deref(), base.as_deref(), &head)
    }
    ScreenshotsCommand::Sizes => {
      for size in web_screenshots::window_sizes() {
        println!("{size}");
      }
      Ok(())
    }
    ScreenshotsCommand::Resolve { view, record } => {
      let line = web_screenshots::ViewLine::parse(view.trim()).ok_or_else(|| {
        CliExit::error(format!("`{view}` is not a View line: write `View: <URL>` or `View (not-found): <URL>`"))
      })?;
      let judged = match record {
        Some(record) => web_screenshots::check_view_in_record(&line, &record),
        None => web_screenshots::check_view_resolves(&line, &web_screenshots::live_status),
      };
      judged.map_err(|error| CliExit::error(format!("{error:#}")))
    }
  }
}

/// The `check` verb: no web page change passes, and a web page change needs the directory's screenshots.
fn check(
  dir: Option<&Path>,
  pr_body: Option<&Path>,
  review_record: Option<&Path>,
  base: Option<&str>,
  head: &str,
) -> Result<(), CliExit> {
  let mut input = String::new();
  std::io::stdin()
    .read_to_string(&mut input)
    .map_err(|error| CliExit::error(format!("cannot read the changed paths from stdin: {error}")))?;
  let changed: Vec<String> = input.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect();
  let worktree =
    std::env::current_dir().map_err(|error| CliExit::error(format!("cannot read the working directory: {error}")))?;
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let pages = runtime.block_on(web_screenshots::web_page_paths(&worktree, base, head, &changed));
  if pages.is_empty() {
    return Ok(());
  }
  for page in &pages {
    if let Some(reason) = &page.undecided {
      eprintln!("{} counts as a web page change: {reason}", page.path);
    }
  }
  let dir = dir.ok_or_else(|| {
    CliExit::error(
      "the changed paths alter a web page, so this check needs --dir naming the evidence directory that holds two \
       screenshots of each window size",
    )
  })?;
  let body = pr_body
    .map(|path| {
      std::fs::read_to_string(path)
        .map_err(|error| CliExit::error(format!("cannot read the PR body {}: {error}", path.display())))
    })
    .transpose()?;
  web_screenshots::check_screenshot_dir(dir, web_screenshots::ROUND_SHOTS_PER_SIZE, body.as_deref())
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let body = body.ok_or_else(|| {
    CliExit::error("the changed paths alter a web page, so this check needs --pr-body naming the pull request body")
  })?;
  let review_record = review_record.ok_or_else(|| {
    CliExit::error(
      "the changed paths alter a web page, so this check needs --review-record naming the review's events.ndjson",
    )
  })?;
  web_screenshots::check_review_reads(review_record, &web_screenshots::named_screenshots(&body))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  println!("web page change: {} path(s)", pages.len());
  Ok(())
}
