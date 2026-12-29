//! The `land` verb: the implement landing's thin CLI entry over the tasks crate's gate module.
//!
//! `charliebot land` serves the task of the current run: the server writes `CHARLIEBOT_SESSION_ID`
//! into every run's environment, and the session resolution refuses an explicit `--task` naming a
//! different session. Only a review run may land: a work run of any task type, a manager turn, an
//! iteration and a scheduled step are refused (`landing_caller::verify_land_caller`). The task's review
//! run lands an implement task after its clean verdict. A blocked landing's recovery is a new implement
//! delegation (skills/charliebot/SKILL.md, "Worker & Review Workflow"). Stdout carries only
//! the JSON landing record, the one `landing.json` also holds, and notice lines go to stderr. Each state carries its own
//! exit code (`landed`, `landed-no-ci` and the branch delivery's `approved-not-landed` exit 0; `review-needed` exit 10).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::{self, CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_tasks::land::{LandOptions, LandState};
use clap::{Arg, ArgAction, Command};
use tokio::runtime::Builder;

use super::caller_run_token::caller_run_token;
use super::land_ended_run::refuse_ended_run;

const ABOUT: &str = "Deliver an implement task onto its base branch. The review run of the task lands it after its \
     clean verdict; the work run that wrote the commit is refused. \
     A review run lands the head its first review recorded, or a clean rebase of that change, which this call \
     makes itself; any other moved head records review-needed (exit 10) while a fix round is left, and the server \
     queues its new review of that head. A moved head past the last fix round lands as usual, since the limit \
     bounds the reviews a chain queues, not the commit the last review leaves; the call then prints and comments \
     `landed without a review: <files, lines>`. A rebase conflict records rebase-conflict (exit 3) and opens a \
     conflict round, counted apart from the fix rounds; a chain has two, and the third conflict ends it \
     landing-error. Each failure that the CI gate does not count is printed. Where the CI gate applies (the default \
     branch, when it declares a pull_request workflow and the head holds dev/required-checks.txt), push the task \
     branch, keep one draft PR, and queue the \
     write of the commit to the base. The call runs no check of its own. The queued command runs the base's \
     dev/check-pre-land.sh, when the base declares it, on the queued head, gated or not, in a checkout of the \
     session's own: a failing check records ci-failed and names each `pre-land check failed: <name>` in \
     new_failures, and a check that does not end within 60 minutes records ci-timeout. At the same time, and \
     with no queue entry or turn, the command waits for the pull_request checks of the \
     head. A green head enters the queue at once. While no commit of main's last 10 has concluded its runs, a failure \
     waits for the first that has. \
     A failure that the newest concluded main commit also has does not count; a failure that it \
     lacks is inherited when the head's base commit, a newer main commit, has it \
     once that commit's pending runs conclude. Any other failure records ci-failed with new_failures for each failure, \
     and a check that does not settle in its bound records ci-not-started or ci-timeout, as does a check whose newest \
     run is skipped with no newer run, except a push run that GitHub replaced before it started: that \
     check takes the verdict of the first later main commit whose run of it was not replaced, once that run \
     concludes. A job that GitHub cancelled \
     from outside is rerun once by the landing, and a job cancelled again after that rerun records ci-timeout. A head \
     that passes a check that the newest concluded main commit fails enters the queue at its front. The wait covers the pull_request \
     checks of the queued head only: the turn then rebases that head onto the base and writes it without waiting \
     for checks of the rebased head, and the write reads no check of the written commit: the head's checks were \
     judged before the queue, and main's own CI is scripts/release.sh's gate. The queued command records landed for \
     a gated head and landed-no-ci for a landing whose head does not meet the gate's conditions. \
     Elsewhere, \
     open no PR and push no task branch: the base moves and the \
     landing records landed-no-ci. Where a GitHub rule refuses that write to the base, a gated \
  landing squash-merges its pull request at the queued head instead, and a refused merge records pr-merge-required \
  with GitHub's answer in error. Either way, leave no PR of the task branch open. A branch of several work commits \
     needs --title and --body or --body-file when the landing writes PR text or a squash commit. A linear branch of \
     several commits lands as one squash commit with \
     those values and the squashed subjects. A branch containing a merge keeps its history while the base has not \
     moved; once the base has moved, it lands as one commit on the base whose tree is the branch merged into the base, \
     and a conflict in that merge refuses the landing and names the conflicting files. A task whose spec declares \
     `## Delivery` `- branch` does not land: the call pushes the reviewed task branch, records approved-not-landed \
     with its commit, and writes nothing to the base. When the config sets `github.direct_land_repos`, a task of a \
     repository whose origin it does not list takes no landing: a spec without that section is refused before any push, \
     record or queue entry, and the commits stay on the task branch";

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  if args.first().is_some_and(|verb| verb == "queue") {
    return super::land_queue::main(&args[1..]);
  }
  let about = format!("{ABOUT}. {}", charliebot_tasks::web_screenshots::web_page_change());
  let body_requirement = format!(
    "A diff that changes a web page needs the PR body to {}",
    charliebot_tasks::web_screenshots::body_requirement()
  );
  let body_help = format!(
    "Landing body; gated PRs use it as their PR body; required with --title for several commits. {body_requirement}"
  );
  let body_file_help = format!(
    "Landing body from a file; gated PRs use it as their PR body; required with --title for several commits. \
     {body_requirement}"
  );
  let command = with_infer_long_args(
    Command::new("land")
      .about(about)
      .arg(Arg::new("task").long("task").value_name("SESSION_ID").help(
        "Task session id (optional; taken from the CHARLIEBOT_SESSION_ID the server writes into the run environment)",
      ))
      .arg(
        Arg::new("title")
          .long("title")
          .value_name("TITLE")
          .help("Landing title: the PR title, or a squash commit's subject; required with a body for several commits"),
      )
      .arg(Arg::new("body").long("body").value_name("BODY").conflicts_with("body-file").help(body_help))
      .arg(Arg::new("body-file").long("body-file").value_name("PATH").conflicts_with("body").help(body_file_help))
      .arg(
        Arg::new("evidence-dir")
          .long("evidence-dir")
          .value_name("DIR")
          .help("Local directory that holds the demo and the screenshots the PR body names by file name"),
      )
      .arg(
        Arg::new("confirm-logging-only-web-change")
          .long("confirm-logging-only-web-change")
          .action(ArgAction::SetTrue)
          .help(
            "Confirms that a web page change which only adds logging, comments or catch bindings needs no screenshots; \
             any other added or removed line still needs them",
          ),
      ),
  );
  let matches = match command.clone().try_get_matches_from(
    std::iter::once(OsString::from("charliebot land")).chain(args.iter().cloned()),
  ) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let mut options = LandOptions {
    title: matches.get_one::<String>("title").cloned(),
    body: matches.get_one::<String>("body").cloned(),
    evidence_dir: matches.get_one::<String>("evidence-dir").map(PathBuf::from),
    caller_run_token: caller_run_token()?,
    review: Default::default(),
    logging_only_confirmed: matches.get_flag("confirm-logging-only-web-change"),
  };
  options.validate().map_err(|error| CliExit::error(format!("{error:#}")))?;
  if let Some(path) = matches.get_one::<String>("body-file") {
    let body = std::fs::read_to_string(path).map_err(|error| {
      CliExit::error(format!("cannot read --body-file {}: {error}", Path::new(path).display()))
    })?;
    if body.trim().is_empty() {
      return Err(CliExit::error("--body-file must not be empty"));
    }
    options.body = Some(body);
  }
  let task = matches.get_one::<String>("task").map(String::as_str);
  let session_id = resolve::resolve_from_env(task)?;
  let home = charliebot_home_or_exit()?;
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  if let Some(token) = options.caller_run_token.as_deref() {
    refuse_ended_run(&registry, &home, token)?;
  }
  let runtime = Builder::new_current_thread().enable_all().build().map_err(|error| {
    CliExit::error(format!("tokio runtime failed to start: {}", exit::source_chain(&error)))
  })?;
  match runtime.block_on(charliebot_tasks::branch_delivery::deliver(
    &registry,
    &home,
    &session_id,
    &options,
  )) {
    Ok(record) => {
      let exit_code = LandState::try_from(record.state.as_str())
        .map_err(|error| CliExit::error(format!("landing record holds an unknown state: {error}")))?
        .exit_code();
      json_out::print_result(
        &serde_json::to_value(&record).map_err(|error| CliExit::error(error.to_string()))?,
      );
      if exit_code != 0 {
        std::process::exit(exit_code);
      }
      Ok(())
    }
    Err(error) => Err(CliExit::error(format!("landing failed: {error:#}"))),
  }
}
