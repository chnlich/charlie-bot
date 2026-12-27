//! The `improve` verbs: `start` launches the loop, `stop` stops it.
//!
//! `improve start` reads the goal file (and the optional plan file), posts them to
//! `/api/internal/improve`, and returns immediately. The iteration loop runs on the server. The
//! verb's readback proves a launch whose response was lost: the newest loop directory whose
//! `goal.md` equals the sent goal, plus that loop's one worker child.

use std::ffi::OsString;
use std::path::Path;

use charliebot_cli_common::args::{self, with_infer_long_args};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::files;
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_core::config;
use charliebot_store::layout;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::command;
use crate::sequence;
use crate::wire;

const SESSION_HELP: &str = "Session ID (optional; taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment)";

const IMPROVE_EPILOG: &str = r#"The CLI creates a live goal at loops/{loop_id}/goal.md. Each
iteration re-reads it, so editing the file steers the remaining
iterations. The launch response includes loop_id and goal_path.

Runtime authorization is derived from the task tree and the chat event log;
see skill plan-approval for the full contract.

Invalid iterations (a missing, malformed, or zero-commit-no-verdict
report) are quarantined from loop context and still consume an
iteration slot.

The loop ends early once a check confirms the goal's measurable target. An
iteration that waits for a job on a trigger uses no extra iteration.
"#;

#[derive(Parser)]
#[command(name = "improve", about = "Iterative improvement loops run by CharlieBot workers")]
struct ImproveCli {
  #[command(subcommand)]
  verb: ImproveVerb,
}

#[derive(Subcommand)]
enum ImproveVerb {
  /// An iterative improvement loop run by CharlieBot workers
  Start(StartArgs),
  /// This session's active improve loop, stopped after the current iteration
  Stop(StopArgs),
}

#[derive(Args)]
#[command(after_help = IMPROVE_EPILOG)]
struct StartArgs {
  #[arg(long, help = SESSION_HELP)]
  session: Option<String>,
  #[arg(long, required = true, help = "Path to the git repo workers should operate on")]
  repo: String,
  #[arg(long, default_value_t = 3, help = "Number of iterations to run")]
  iterations: i64,
  #[arg(
    long,
    required = true,
    help = "Path to a file containing the improvement goal (read and sent as the goal payload)"
  )]
  goal_file: String,
  #[arg(
    long,
    help = "Optional path to a file containing the improvement plan (read and sent as the plan payload)"
  )]
  plan_file: Option<String>,
  #[arg(long, required = true, help = "Base branch for iteration worktrees")]
  base_branch: String,
  #[arg(
    long,
    help = "Configured backend option id from the host configuration in $CHARLIEBOT_HOME"
  )]
  backend: Option<String>,
  #[arg(
    long,
    alias = "branch-prefix",
    help = "Single branch all iterations commit to (e.g. 'improve/optimize-step-time')"
  )]
  work_branch: Option<String>,
  #[arg(long, help = "Merge work_branch into base_branch after all iterations complete")]
  merge_back: bool,
}

#[derive(Args)]
struct StopArgs {
  #[arg(long, help = SESSION_HELP)]
  session: Option<String>,
}

/// The body of `improve start`. The plan is sent only when a plan file was given.
#[derive(Serialize)]
struct StartRequest<'a> {
  session_id: &'a str,
  repo_path: &'a str,
  base_branch: &'a str,
  backend: Option<&'a str>,
  iterations: i64,
  goal: &'a str,
  work_branch: Option<&'a str>,
  merge_back: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  plan: Option<&'a str>,
}

/// The body of `improve stop`.
#[derive(Serialize)]
struct StopRequest<'a> {
  session_id: &'a str,
}

/// The improve verb, parsed and run. Parser errors print and exit on their own: help
/// exits 0, a usage error exits 2.
pub fn improve_main(args: &[OsString]) -> Result<(), CliExit> {
  let mut command = with_infer_long_args(ImproveCli::command());
  let argv = std::iter::once(OsString::from("charliebot improve")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from_mut(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli =
    ImproveCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");
  match cli.verb {
    ImproveVerb::Start(start) => {
      let start_command = command.find_subcommand_mut("start").expect("the start verb is declared");
      args::validate_repo_path(start_command, &start.repo);
      start_loop(&start)
    }
    ImproveVerb::Stop(stop) => stop_loop(&stop),
  }
}

/// `improve start`: read the goal and optional plan, launch the loop, print the launch answer.
fn start_loop(args: &StartArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  let goal = files::read_required_text_file("--goal-file", &args.goal_file)?;
  let plan = match &args.plan_file {
    Some(path) => Some(files::read_required_text_file("--plan-file", path)?),
    None => None,
  };

  let request = StartRequest {
    session_id: &session_id,
    repo_path: &args.repo,
    base_branch: &args.base_branch,
    backend: args.backend.as_deref(),
    iterations: args.iterations,
    goal: &goal,
    work_branch: args.work_branch.as_deref(),
    merge_back: args.merge_back,
    plan: plan.as_deref(),
  };

  let home = charliebot_home_or_exit()?;
  let readback_session = session_id.clone();
  let readback_goal = goal.clone();
  let readback_plan = plan.clone();
  let iterations = args.iterations;
  let readback = move || {
    Ok(readback_launch(
      &home,
      &readback_session,
      &readback_goal,
      readback_plan.as_deref(),
      iterations,
    ))
  };
  let result: Value =
    client::post_typed(wire::START_PATH, &request, Some(Box::new(readback)), &[])?;

  json_out::print_result(&result);
  Ok(())
}

/// `improve stop`: stop the session's running loop and report the server's ack.
fn stop_loop(args: &StopArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  client::post_typed::<_, Value>(
    wire::STOP_PATH,
    &StopRequest { session_id: &session_id },
    None,
    &[],
  )?;
  println!("stopped");
  Ok(())
}

/// The sent-but-lost readback: the loop's live goal file and its sequence's worker child prove the
/// launch landed. Returns the endpoint's response shape so the printed answer stays identical.
///
/// Every missing piece returns `None`, so the caller reports `outcome_unknown`.
fn readback_launch(
  home: &Path,
  session_id: &str,
  goal: &str,
  plan: Option<&str>,
  iterations: i64,
) -> Option<Value> {
  let session_dir = config::sessions_dir_in(home).join(session_id);
  let loops_dir = command::loops_dir_of(&session_dir);
  if !loops_dir.is_dir() {
    return None;
  }
  let mut candidates: Vec<i64> = Vec::new();
  for entry in std::fs::read_dir(&loops_dir).ok()? {
    let entry = entry.ok()?;
    let name = entry.file_name();
    let Some(name) = name.to_str() else { continue };
    if name.is_empty() || !name.chars().all(|digit| digit.is_ascii_digit()) {
      continue;
    }
    let Ok(loop_id) = name.parse::<i64>() else { continue };
    match files::read_text_mode(&entry.path().join(command::GOAL_FILE)) {
      Ok(text) if text == goal => candidates.push(loop_id),
      _ => continue,
    }
  }
  let loop_id = candidates.into_iter().max()?;

  // The session's metadata must have been written: the loop's child is admitted under it.
  charliebot_store::metadata::read_session_metadata(&layout::metadata_path(&session_dir))
    .ok()
    .flatten()?;

  let loop_dir = loops_dir.join(loop_id.to_string());
  let mut response = Map::new();
  response.insert(wire::STATUS.to_string(), json!("started"));
  response.insert(wire::SESSION_ID.to_string(), json!(session_id));
  response.insert(wire::ITERATIONS.to_string(), json!(iterations));
  response.insert(wire::LOOP_ID.to_string(), json!(loop_id));
  response.insert(
    wire::GOAL_PATH.to_string(),
    json!(loop_dir.join(command::GOAL_FILE).to_string_lossy().into_owned()),
  );
  if plan.is_some() {
    response.insert(
      wire::PLAN_PATH.to_string(),
      json!(loop_dir.join(command::PLAN_FILE).to_string_lossy().into_owned()),
    );
  }
  // The v2 sequence's one worker child binds by its stable request id. Its presence (and only the
  // matching parent's) proves the v2 admission.
  let child = charliebot_store::task_child::find_local_task_child(
    home,
    session_id,
    goal,
    None,
    Some(&sequence::improve_child_request_id(loop_id)),
  )?;
  response.insert(wire::CHILD_SESSION_ID.to_string(), child.get("session_id")?.clone());
  Some(Value::Object(response))
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::to_value;

  #[test]
  fn each_start_key_is_the_name_the_route_reads() {
    let request = StartRequest {
      session_id: "s",
      repo_path: "/r",
      base_branch: "main",
      backend: None,
      iterations: 3,
      goal: "g",
      work_branch: None,
      merge_back: false,
      plan: Some("p"),
    };
    let body = to_value(request).unwrap();
    let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
      keys,
      [
        wire::SESSION_ID,
        charliebot_store::metadata::REPO_PATH_FIELD,
        charliebot_store::metadata::BASE_BRANCH_FIELD,
        charliebot_store::metadata::BACKEND_FIELD,
        wire::ITERATIONS,
        "goal",
        wire::WORK_BRANCH,
        "merge_back",
        "plan",
      ]
    );
  }
}
