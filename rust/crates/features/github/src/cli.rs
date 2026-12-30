//! The `github` verbs: `draft` registers a pull request, a comment or a review verdict in the operator's name.
//!
//! The command validates the target and reads the body before anything is sent, so an unparseable target registers
//! nothing. The server reads a verdict on the operator's words at send time. A body starting with `[AI auto reply]` is sent after
//! registration, unless it registers at its third submission after two held reads; other bodies wait for the operator's
//! click. A verdict waits for the click whatever its text starts with, or is sent on the operator's own words that
//! `--asked-by` names, when the cold read finds this verdict in them. An approval needs no text. The server sends the
//! body from the operator's own GitHub account.

use std::ffi::OsString;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::draft::{self, DraftAction};
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::files;
use charliebot_cli_common::listen::{self, ListenArgs};
use charliebot_tasks::cold_read_draft_card::{self, DraftRefs};
use clap::{Args, Parser, Subcommand};

use crate::target::{Target, Verdict};

/// Why a verdict whose text starts with the auto-reply prefix, and that names no words of the operator, is not sent by
/// this command.
const VERDICT_HOLD_REASON: &str = concat!(
  "a review verdict waits for the operator's click, ",
  "or goes out on their own words that --asked-by EVENT names"
);

#[derive(Parser)]
#[command(name = "github", about = "CharlieBot GitHub verbs")]
struct GithubCli {
  #[command(subcommand)]
  command: GithubCommand,
}

#[derive(Subcommand)]
enum GithubCommand {
  /// A pull request, comment or review verdict in the operator's name; `[AI auto reply]` sends a comment without a
  /// click unless its cold read held it, and `--asked-by` sends a verdict that the operator gave in the chat
  Draft(DraftCommand),
  /// Add a pull request link to the places this session listens to; `--move` takes it from the session that holds it
  Listen(ListenArgs),
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct DraftCommand {
  #[command(subcommand)]
  action: Option<DraftAction>,
  #[command(flatten)]
  register: Option<DraftArgs>,
}

#[derive(Args)]
struct DraftArgs {
  /// Repository as owner/repository
  #[arg(long, value_name = "OWNER/REPO")]
  repo: String,
  /// Pull-request title
  #[arg(long)]
  title: Option<String>,
  /// Pull-request head branch
  #[arg(long)]
  head: Option<String>,
  /// Pull-request base branch
  #[arg(long)]
  base: Option<String>,
  /// Pull-request or issue number for a comment, or pull-request number for a verdict
  #[arg(long, value_name = "N")]
  number: Option<u64>,
  /// The operator's verdict on the pull request. It waits for their click, or goes out on their own words that
  /// `--asked-by` names, and only while --commit is still the head
  #[arg(long, value_name = "VERDICT", requires = "number", requires = "commit")]
  review: Option<Verdict>,
  /// Full id of the commit that was read, for a verdict
  #[arg(long, value_name = "SHA", requires = "review")]
  commit: Option<String>,
  /// File holding the body, or - to read stdin; `--review approve` may leave it out
  #[arg(long, required_unless_present = "review")]
  file: Option<String>,
  /// The number of this session's event (`charliebot session dialog --from user` prints it) in which the operator gave
  /// this verdict. It is sent without a click when the cold read finds the verdict in those words and the commit is
  /// older than them
  #[arg(long, value_name = "EVENT", requires = "review")]
  asked_by: Option<u64>,
  /// Draft id this one replaces, whose card loses its button
  #[arg(long, value_name = "DRAFT_ID")]
  replaces: Option<String>,
}

/// The GitHub arguments, parsed and run as one verb. Parser errors print and exit on their own (help 0, usage error 2).
/// `host` is the composed host that a draft's cold read reads through.
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let cli: GithubCli = cli_args::parse("charliebot github", args);
  match cli.command {
    GithubCommand::Draft(DraftCommand { action: Some(action), .. }) => draft::run(&action),
    GithubCommand::Draft(DraftCommand { register, .. }) => {
      draft(&register.expect("clap requires the registration arguments"), host)
    }
    GithubCommand::Listen(args) => {
      listen::listen("github", &args.link, args.move_place, args.session.as_deref())
    }
  }
}

/// The GitHub draft registration. The server reads a verdict on the operator's words at send time.
fn draft(args: &DraftArgs, host: &LazyHost) -> Result<(), CliExit> {
  let (target, body) = prepare_draft(args)?;
  let decision = target.operator_only().then_some(VERDICT_HOLD_REASON);
  cold_read_draft_card::register_draft(
    host,
    "github",
    target.to_value(),
    body,
    DraftRefs {
      replaces: args.replaces.as_deref(),
      answers: None,
      asked_by: args.asked_by,
      decision,
      shows_sender: false,
    },
    |_| Ok(Vec::new()),
  )
}

/// The validated target and the body, with no network call.
fn prepare_draft(args: &DraftArgs) -> Result<(Target, String), CliExit> {
  let target = if let Some(number) = args.number {
    if args.title.is_some() || args.head.is_some() || args.base.is_some() {
      return Err(CliExit::usage(
        "--number names a comment or a verdict; --title, --head and --base belong to a new pull request",
      ));
    }
    match (args.review, &args.commit) {
      (Some(verdict), Some(commit)) => Target::review(&args.repo, number, verdict, commit),
      (None, None) => Target::comment(&args.repo, number),
      (Some(_), None) | (None, Some(_)) => {
        return Err(CliExit::usage("--review and --commit belong together"));
      }
    }
  } else {
    let (Some(title), Some(head), Some(base)) = (&args.title, &args.head, &args.base) else {
      return Err(CliExit::usage(
        "a pull request needs --title, --head and --base, or use --number for a comment",
      ));
    };
    Target::draft_pull_request(&args.repo, title, head, base)
  };
  let target = target.map_err(CliExit::usage)?;
  let body = match &args.file {
    Some(file) => files::read_exact_text(file)?,
    None => String::new(),
  };
  // The server answers an empty comment or pull request.
  if args.review.is_some() {
    target.check_body(&body).map_err(CliExit::usage)?;
  }
  Ok((target, body))
}

#[cfg(test)]
#[path = "cli_auto_reply_tests.rs"]
mod auto_reply_tests;

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use tempfile::TempDir;

  fn draft_args() -> DraftArgs {
    DraftArgs {
      repo: "owner/repo".to_string(),
      title: None,
      head: None,
      base: None,
      number: None,
      review: None,
      commit: None,
      file: None,
      asked_by: None,
      replaces: None,
    }
  }

  fn body_file(text: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("body.txt"), text).unwrap();
    dir
  }

  fn with_body(mut args: DraftArgs, dir: &TempDir) -> DraftArgs {
    args.file = Some(dir.path().join("body.txt").to_str().unwrap().to_string());
    args
  }

  fn error_text(error: &CliExit) -> String {
    error.body.to_string()
  }

  #[test]
  fn a_pull_request_target_carries_the_title_head_and_base() {
    let dir = body_file("the body");
    let mut args = with_body(draft_args(), &dir);
    args.title = Some("A title".to_string());
    args.head = Some("feature".to_string());
    args.base = Some("main".to_string());

    let (target, body) = prepare_draft(&args).unwrap();

    assert_eq!(
      target.to_value(),
      json!({"repo": "owner/repo", "title": "A title", "head": "feature", "base": "main"})
    );
    assert_eq!(body, "the body");
  }

  #[test]
  fn a_comment_target_carries_the_number() {
    let dir = body_file("the body");
    let mut args = with_body(draft_args(), &dir);
    args.number = Some(12);

    let (target, _) = prepare_draft(&args).unwrap();

    assert_eq!(target.to_value(), json!({"repo": "owner/repo", "number": 12}));
  }

  const COMMIT: &str = "f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c";

  fn parsed(args: &[&str]) -> Result<DraftArgs, clap::Error> {
    let line = ["github", "draft", "--repo", "owner/repo", "--number", "12"];
    let cli = GithubCli::try_parse_from(line.iter().chain(args))?;
    let GithubCommand::Draft(DraftCommand { register: Some(args), .. }) = cli.command else {
      panic!("the line registers a draft")
    };
    Ok(args)
  }

  #[test]
  fn an_approval_needs_no_text_and_a_request_for_changes_does() {
    let args = parsed(&["--review", "approve", "--commit", COMMIT]).unwrap();
    let (target, body) = prepare_draft(&args).unwrap();
    assert_eq!(
      target.to_value(),
      json!({"repo": "owner/repo", "number": 12, "review": "approve", "commit": COMMIT})
    );
    assert_eq!(body, "");

    let line = ["--review", "request-changes", "--commit", COMMIT];
    let error = prepare_draft(&parsed(&line).unwrap()).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("needs a text"), "{}", error_text(&error));

    let blank = with_body(parsed(&line).unwrap(), &body_file(" \n"));
    assert_eq!(prepare_draft(&blank).unwrap_err().code, 2);
  }

  #[test]
  fn a_verdict_names_its_commit_and_a_comment_still_needs_its_file() {
    assert!(parsed(&["--review", "approve"]).is_err());
    assert!(parsed(&["--commit", COMMIT, "--file", "-"]).is_err());
    assert!(parsed(&[]).is_err());
    assert!(parsed(&["--file", "-", "--asked-by", "4"]).is_err());
  }

  #[test]
  fn the_two_forms_are_exclusive_and_a_pull_request_needs_three_flags() {
    let dir = body_file("the body");
    let mut args = with_body(draft_args(), &dir);
    args.number = Some(12);
    args.title = Some("A title".to_string());
    let error = prepare_draft(&args).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("--number names a comment"));

    let mut args = with_body(draft_args(), &dir);
    args.title = Some("A title".to_string());
    args.head = Some("feature".to_string());
    let error = prepare_draft(&args).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("needs --title, --head and --base"));
  }

  #[test]
  fn an_unparseable_target_exits_two_before_registering() {
    let dir = body_file("the body");

    let mut args = with_body(draft_args(), &dir);
    args.repo = "not-a-repo".to_string();
    args.number = Some(1);
    let error = prepare_draft(&args).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("target.repo"));

    let mut args = with_body(draft_args(), &dir);
    args.number = Some(0);
    let error = prepare_draft(&args).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("target.number"));
  }

  #[test]
  fn a_missing_body_exits_two_before_registering() {
    let mut args = draft_args();
    args.number = Some(1);
    args.file = Some("/no/such/body".to_string());

    let error = prepare_draft(&args).unwrap_err();

    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("--file not found"));
  }
}
