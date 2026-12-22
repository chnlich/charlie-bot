//! The `screenshots` verbs: the screenshot checks a web page change passes before it merges.
//!
//! `check` reads the changed paths on stdin, one per line, and has three readings. Without `--dir` or `--landing` it
//! classifies the change: it prints `web page change: <n> path(s)` when a path alters a CharlieBot web page, then
//! `protected path: <n> path(s)` with each protected path, and exits 3 when the protected list covers one. With `--dir`
//! it judges the two screenshots of each window size in that directory, as an improve round's merge reads them; its View
//! lines are judged by `--live-sessions` when given, and by the live server otherwise. With
//! `--landing <FILE>` it judges the screenshot inputs that the landing record `<FILE>` holds, as the push hook reads
//! them. `--base` and `--head` name the revisions of the current repository that decide each listed Rust page source by
//! its served code (`web_screenshots::web_page_paths`). Without `--base`, a listed Rust page source counts as a web page
//! change, and its reason is printed. `sizes` prints each window size, one `WIDTHxHEIGHT` per line, which is how
//! `scripts/live-capture.sh` reads the set for its live capture without a second copy of it. `resolve` asks the live
//! server whether it resolves one View line's view, which the capture stage checks before it captures that view.
//! For a `View (not-found):` line it answers whether the server does not know the session, and no capture is taken.
//!
//! Exit codes: 0 passed, 1 a missing or mismatched screenshot, a view the live server does not resolve, or a web page
//! change that needs `--dir`, 2 a usage error, 3 a protected path in the classification.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_services::backend::ReviewImageReads;
use charliebot_tasks::land::LandingRecord;
use charliebot_tasks::web_screenshots::{self, ViewLine, WebPagePath};
use clap::{Parser, Subcommand};
use serde_json::json;
use tokio::runtime::{Builder, Runtime};

#[derive(Parser)]
#[command(name = "screenshots", about = "Check the screenshots that a web page change carries")]
struct ScreenshotsCli {
  #[command(subcommand)]
  command: ScreenshotsCommand,
}

/// The `check` verb's arguments, one field for each flag.
struct CheckOptions {
  dir: Option<PathBuf>,
  pr_body: Option<PathBuf>,
  review_record: Option<PathBuf>,
  review_backend: Option<String>,
  pre_review: bool,
  live_sessions: Option<PathBuf>,
  landing: Option<PathBuf>,
  confirm_logging_only_web_change: bool,
  base: Option<String>,
  head: String,
}

#[derive(Subcommand)]
enum ScreenshotsCommand {
  /// Read the changed paths on stdin and classify them, or with --dir or --landing judge the screenshots of a web page
  /// change: see the module documentation for the three readings.
  Check {
    /// The evidence directory that holds the round's before and after screenshots, or the landing's named screenshots.
    #[arg(long, value_name = "DIR", conflicts_with = "landing")]
    dir: Option<PathBuf>,
    /// The PR body: its Demo files are exempt from the window-size rule, and its screenshot file names are the ones
    /// the review record must show a read of.
    #[arg(long, value_name = "FILE", conflicts_with = "landing")]
    pr_body: Option<PathBuf>,
    /// The review run's `agent.raw.ndjson`: the raw event stream that the review run wrote in its run directory.
    #[arg(long, value_name = "FILE", conflicts_with = "landing")]
    review_record: Option<PathBuf>,
    /// The review run's backend: a registered backend type name (such as `codex` or `cc-anthropic-compatible`), or an
    /// option id configured in `config.yaml`. Its type declares how the review reads images, which names the record
    /// format the reads are read from, so a Codex review's reads come from its rollout.
    #[arg(long, value_name = "ID", requires = "review_record", conflicts_with = "landing")]
    review_backend: Option<String>,
    /// Judges the pre-review record that pr-create writes from the round's evidence: the kit's own record of Read calls,
    /// which no review run wrote. It takes no --review-backend, and a merge refuses such a record.
    #[arg(long, requires = "review_record", conflicts_with_all = ["review_backend", "landing"])]
    pre_review: bool,
    /// The live sessions record (`live-sessions.tsv`) that judges each View line's session in place of the live server.
    /// The improve host has no server, so its round's merge names the round's record.
    #[arg(long, value_name = "FILE", requires = "dir", conflicts_with = "landing")]
    live_sessions: Option<PathBuf>,
    /// The landing record (`landing.json`) whose `screenshot_check` holds the inputs of the landing's screenshot check.
    #[arg(long, value_name = "FILE")]
    landing: Option<PathBuf>,
    /// Confirms that a web page change which only adds logging, comments or catch bindings needs no screenshots. The
    /// caller confirms it; the check reads the change to decide whether it holds.
    #[arg(long, conflicts_with = "landing")]
    confirm_logging_only_web_change: bool,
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
  /// Pass when the live server resolves the View line: a `/?session=<id>` or `/sessions/<id>/events` view names a
  /// session the server's known state matches, and any other view answers 2xx. With --record, a session view is judged
  /// by the sessions that record lists, and the server is not asked. The value is the path and query, starting with
  /// `/`, of a page on the CharlieBot server; any other value is refused before the server is asked.
  Resolve {
    /// The View line as a PR body writes it: `View: <path and query>`, or `View (not-found): <path and query>` for a
    /// session the server does not know.
    view: String,
    /// The live sessions record (`live-sessions.tsv`) that judges a session view in place of the live server.
    #[arg(long, value_name = "FILE")]
    record: Option<PathBuf>,
  },
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: ScreenshotsCli = cli_args::parse("charliebot screenshots", args);
  match cli.command {
    ScreenshotsCommand::Check {
      dir,
      pr_body,
      review_record,
      review_backend,
      pre_review,
      live_sessions,
      landing,
      confirm_logging_only_web_change,
      base,
      head,
    } => check(CheckOptions {
      dir,
      pr_body,
      review_record,
      review_backend,
      pre_review,
      live_sessions,
      landing,
      confirm_logging_only_web_change,
      base,
      head,
    }),
    ScreenshotsCommand::Sizes => {
      for size in web_screenshots::window_sizes() {
        println!("{size}");
      }
      Ok(())
    }
    ScreenshotsCommand::Resolve { view, record } => {
      let line = ViewLine::parse(view.trim()).ok_or_else(|| {
        CliExit::error(format!(
          "`{view}` is not a View line: write `View: <path-and-query>` or `View (not-found): <path-and-query>`"
        ))
      })?;
      let judged = match record {
        Some(record) => web_screenshots::check_view_in_record(&line, &record),
        None => web_screenshots::check_view_resolves(&line, &web_screenshots::live_status),
      };
      judged.map_err(|error| CliExit::error(format!("{error:#}")))
    }
  }
}

/// The `check` verb: classifies the change, or judges its screenshots in the reading its flags name.
fn check(options: CheckOptions) -> Result<(), CliExit> {
  let mut input = String::new();
  std::io::stdin().read_to_string(&mut input).map_err(|error| {
    CliExit::error(format!("cannot read the changed paths from stdin: {error}"))
  })?;
  let changed: Vec<String> =
    input.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect();
  if changed.is_empty() {
    return Err(CliExit::error(
      "the changed paths on stdin are empty; pipe in the change's changed paths, one per line, so the check classifies \
       them",
    ));
  }
  let worktree = std::env::current_dir()
    .map_err(|error| CliExit::error(format!("cannot read the working directory: {error}")))?;
  let runtime = Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let base = options.base.as_deref();
  let pages =
    runtime.block_on(web_screenshots::web_page_paths(&worktree, base, &options.head, &changed));
  for page in &pages {
    if let Some(reason) = &page.undecided {
      eprintln!("{} counts as a web page change: {reason}", page.path);
    }
  }
  if let Some(landing) = &options.landing {
    return check_landing(&runtime, &worktree, base, &options.head, &pages, landing);
  }
  match &options.dir {
    None => classify(&runtime, &worktree, &options, &changed, &pages),
    Some(dir) => check_round(&runtime, dir, &options, &worktree, &pages),
  }
}

/// Prints the web page line of a change that alters a web page. An exempt change also prints the logging-only line, which
/// says that it needs no screenshots and no View line; the scripts that merge a change read that line.
fn print_web_change(pages: &[WebPagePath], exempt: bool) {
  println!("web page change: {} path(s)", pages.len());
  if exempt {
    println!("logging-only web page change: {} path(s), which needs no screenshots", pages.len());
  }
}

/// The classification: prints the web page and protected lines, and exits 3 when the protected list covers a changed path.
/// A web page change that the logging-only confirmation exempts passes here with its web page line, as it passes a judgment.
fn classify(
  runtime: &Runtime,
  worktree: &Path,
  options: &CheckOptions,
  changed: &[String],
  pages: &[WebPagePath],
) -> Result<(), CliExit> {
  let exempt = runtime
    .block_on(web_screenshots::logging_only_exempt(
      worktree,
      options.base.as_deref(),
      &options.head,
      pages,
      options.confirm_logging_only_web_change,
    ))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  if !pages.is_empty() {
    print_web_change(pages, exempt);
  }
  let protected = web_screenshots::protected::protected_paths(changed);
  if !protected.is_empty() {
    println!("protected path: {} path(s)", protected.len());
    for path in &protected {
      println!("{path}");
    }
    return Err(CliExit::contract(
      json!({"error": "the changed paths include protected files, which reach main only through `charliebot land` or \
                       `dev/improve/github-post.sh pr-merge`"}),
      3,
    ));
  }
  if pages.is_empty() || exempt {
    return Ok(());
  }
  Err(CliExit::error(
    "the changed paths alter a web page, so this check needs --dir naming the evidence directory that holds two \
     screenshots of each window size",
  ))
}

/// The round reading: an improve round's merge judges the evidence directory, unless the caller's confirmation exempts the
/// change as logging only.
fn check_round(
  runtime: &Runtime,
  dir: &Path,
  options: &CheckOptions,
  worktree: &Path,
  pages: &[WebPagePath],
) -> Result<(), CliExit> {
  if pages.is_empty() {
    return Ok(());
  }
  let exempt = runtime
    .block_on(web_screenshots::logging_only_exempt(
      worktree,
      options.base.as_deref(),
      &options.head,
      pages,
      options.confirm_logging_only_web_change,
    ))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  if !exempt {
    let pr_body = options.pr_body.as_deref().ok_or_else(|| {
      CliExit::error("the changed paths alter a web page, so this check needs --pr-body naming the pull request body")
    })?;
    let review_record = options.review_record.as_deref().ok_or_else(|| {
      CliExit::error(
        "the changed paths alter a web page, so this check needs --review-record naming the review run's \
         agent.raw.ndjson",
      )
    })?;
    let body = std::fs::read_to_string(pr_body).map_err(|error| {
      CliExit::error(format!("cannot read the PR body {}: {error}", pr_body.display()))
    })?;
    let format = if options.pre_review {
      ReviewImageReads::ReadTool { per_option: false }
    } else {
      let review_backend = options.review_backend.as_deref().ok_or_else(|| {
        CliExit::error(
          "the changed paths alter a web page, so this check needs --review-backend naming the review run's backend",
        )
      })?;
      let home = charliebot_home_or_exit()?;
      let registry =
        charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
      web_screenshots::declared_reads_for_round(&registry, &home, review_backend)
        .map_err(|error| CliExit::error(format!("{error:#}")))?
    };
    web_screenshots::judge_round(
      dir,
      &body,
      review_record,
      options.live_sessions.as_deref(),
      format,
    )
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  }
  print_web_change(pages, exempt);
  Ok(())
}

/// The landing reading: judges the screenshot inputs that the landing record holds. A change without a web page passes
/// silently, as the classification does.
fn check_landing(
  runtime: &Runtime,
  worktree: &Path,
  base: Option<&str>,
  head: &str,
  pages: &[WebPagePath],
  landing: &Path,
) -> Result<(), CliExit> {
  let base =
    base.ok_or_else(|| CliExit::error("--landing needs --base, which names the change's diff"))?;
  let text = std::fs::read_to_string(landing).map_err(|error| {
    CliExit::error(format!("cannot read the landing record {}: {error}", landing.display()))
  })?;
  let record: LandingRecord = serde_json::from_str(&text).map_err(|error| {
    CliExit::error(format!(
      "the landing record {} is not a landing record: {error}",
      landing.display()
    ))
  })?;
  let check = record.screenshot_check.ok_or_else(|| {
    CliExit::error(format!("the landing record {} holds no screenshot_check", landing.display()))
  })?;
  if pages.is_empty() {
    return Ok(());
  }
  let home = charliebot_home_or_exit()?;
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let cfg = registry.load_config(&home).map_err(|error| CliExit::error(format!("{error:#}")))?;
  runtime
    .block_on(web_screenshots::judge_landing(worktree, base, head, pages, &check, &registry, &cfg))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  println!("web page change: {} path(s)", pages.len());
  Ok(())
}
