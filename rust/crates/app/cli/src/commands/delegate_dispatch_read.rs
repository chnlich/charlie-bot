//! The dispatch read of `charliebot delegate`: one model read of the task spec before it is sent. It asks whether the
//! worker must look at a picture, unless every model the task can be sent to reads images or the command carries
//! `--needs-images`; a script-run spec is also read for uncovered test conditions. Findings hold the dispatch: the
//! command exits 3 and creates no task.

use std::fs;
use std::path::Path;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config;
use charliebot_store::layout;
use charliebot_store::metadata::{TaskType as StoreTaskType, read_session_metadata};
use charliebot_store::task_child;
use charliebot_tasks::cold_read;
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use charliebot_tasks::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use charliebot_tasks::spawner_backends::{SubagentRole, may_run_without_image_reads};
use charliebot_tasks::task_conditions_check::{self, Questions, ROUND_PATH};
use serde_json::{Value, json};

/// The exit code of a held dispatch: the code a held web reply and a held draft exit with.
const HELD_EXIT_CODE: i32 = 3;

/// The `--help` text of the dispatch read, interpolated into the delegate epilog.
pub const HELP_TEXT: &str = r#"Dispatch Read:

  Before it sends a task spec, charliebot delegate has one model read it. When a model the task can be sent to cannot
  read images and the command carries no --needs-images, the read asks whether the worker must look at a picture. A
  script-run spec is also read for test conditions that ## Test Conditions misses. A finding holds dispatch (exit 3):
  each hold prints all findings and creates no task, and the third submission of a spec file dispatches with the
  findings recorded. A read that gives no answer exits 1 for a script-run; another task type dispatches with one warning."#;

/// One dispatch: the parts of the command that the read depends on.
pub struct Dispatch<'a> {
  pub home: &'a Path,
  pub session_id: &'a str,
  pub task_type: StoreTaskType,
  pub task_spec_file: &'a str,
  pub task_spec: &'a str,
  pub backend: Option<&'a str>,
  pub needs_images: bool,
  pub request_id: Option<&'a str>,
}

/// Reads the spec when a question applies to it. A replayed request returns its existing child and starts no read.
/// The spec file's held reads in this run decide the round: the server answers whether this submission is read, or
/// posts with the findings of its earlier holds recorded. A read with findings records itself, prints each finding and
/// exits 3.
pub fn check(lazy_host: &LazyHost, dispatch: &Dispatch<'_>) -> Result<(), CliExit> {
  let script_run = dispatch.task_type == StoreTaskType::ScriptRun;
  if !script_run && dispatch.needs_images {
    return Ok(());
  }
  let replayed = task_child::find_local_task_child(
    dispatch.home,
    dispatch.session_id,
    dispatch.task_spec,
    Some(dispatch.task_type.as_str()),
    dispatch.request_id,
  )
  .is_some();
  if replayed {
    return Ok(());
  }
  let flag_pictures = !dispatch.needs_images
    && match image_blind_candidate(lazy_host, dispatch) {
      Ok(blind) => blind,
      // A script-run is read either way, so it keeps the picture question.
      Err(_) if script_run => true,
      Err(error) => {
        warn_unasked(&format!("{error:#}"));
        return Ok(());
      }
    };
  let asked = match (script_run, flag_pictures) {
    (true, flag_pictures) => Questions::ConditionsAndPictures { flag_pictures },
    (false, true) => Questions::Pictures,
    (false, false) => return Ok(()),
  };

  let target = fs::canonicalize(dispatch.task_spec_file)
    .map_err(|error| CliExit::error(format!("resolve {}: {error}", dispatch.task_spec_file)))?;
  let target = target.to_string_lossy().into_owned();
  let session_id = dispatch.session_id;
  let round: Value = client::post_typed(
    ROUND_PATH,
    &json!({"session_id": session_id, "target": target}),
    None,
    &[],
  )?;
  if round.get("read").and_then(Value::as_bool) != Some(true) {
    for finding in string_list(&round, "findings") {
      eprintln!("recorded finding, dispatching anyway: {finding}");
    }
    return Ok(());
  }
  let read = lazy_host
    .get()
    .map_err(|error| format!("{error:#}"))
    .and_then(|host| task_conditions_check::read_spec(host, dispatch.task_spec, asked));
  let reading = match read {
    Ok(reading) => reading,
    Err(reason) if !script_run => {
      warn_unasked(&reason);
      return Ok(());
    }
    Err(reason) => {
      record(session_id, &target, UNANSWERED_READ_BACKEND, None, &[unanswered_finding(&reason)])?;
      return Err(CliExit::error(format!(
        "the cold read of the task spec gave no answer: {reason}"
      )));
    }
  };
  if reading.findings.is_empty() {
    return Ok(());
  }
  record(session_id, &target, &reading.backend, Some(&reading.answer), &reading.findings)?;
  for finding in &reading.findings {
    println!("FAIL: {finding}");
  }
  Err(CliExit::contract(
    json!({"error": concat!(
      "Nothing was dispatched. Act on each finding above: add a listed test condition to ## Test Conditions with its ",
      "source, or add the flag it names. Run the command again. After two holds, the third submission dispatches with ",
      "the findings recorded."
    )}),
    HELD_EXIT_CODE,
  ))
}

/// Whether the task can be sent to a model that cannot read images.
fn image_blind_candidate(lazy_host: &LazyHost, dispatch: &Dispatch<'_>) -> anyhow::Result<bool> {
  let host = lazy_host.get()?;
  may_run_without_image_reads(
    &host.cfg,
    &host.pool,
    dispatch.backend,
    SubagentRole::Task(dispatch.task_type),
    || {
      let session_dir = config::sessions_dir_in(dispatch.home).join(dispatch.session_id);
      read_session_metadata(&layout::metadata_path(&session_dir))?
        .ok_or_else(|| anyhow::anyhow!("session '{}' has no metadata", dispatch.session_id))
    },
  )
}

fn warn_unasked(reason: &str) {
  let reason = reason.replace('\n', " ");
  eprintln!("warning: dispatching without asking whether the task needs --needs-images: {reason}");
}

/// Records one read of the spec file `target`: its backend, its answer when it gave one, and its findings.
fn record(
  session_id: &str,
  target: &str,
  backend: &str,
  answer: Option<&str>,
  findings: &[String],
) -> Result<(), CliExit> {
  let mut check = json!({
    "session_id": session_id,
    "name": cold_read::TASK_CONDITIONS,
    "target": target,
    "backend": backend,
    "findings": findings,
  });
  if let Some(answer) = answer {
    check["answer"] = json!(answer);
  }
  client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
  Ok(())
}

fn string_list(value: &Value, field: &str) -> Vec<String> {
  value
    .get(field)
    .and_then(Value::as_array)
    .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
    .unwrap_or_default()
}
