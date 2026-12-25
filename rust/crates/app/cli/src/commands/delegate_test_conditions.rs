//! The `## Test Conditions` checks of `charliebot delegate`: the section's form, each requester quote against its named
//! session, each current source against this host or the repository's origin, and the dispatch read of a script-run
//! spec, which checks for uncovered test conditions and work that requires looking at a picture. The read's
//! findings hold the dispatch: the command exits 3 and creates no task.

use std::fs;
use std::path::Path;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::git;
use charliebot_store::metadata::TaskType as StoreTaskType;
use charliebot_store::requester_quotes::{quote_in_events, session_chat_events};
use charliebot_store::task_child;
use charliebot_store::test_conditions::{self, CurrentRef, Source, TestCondition};
use charliebot_tasks::cold_read;
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use charliebot_tasks::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use charliebot_tasks::task_conditions_check::{self, ROUND_PATH};
use serde_json::{Value, json};

/// The exit code of a held dispatch: the code a held web reply and a held draft exit with.
const HELD_EXIT_CODE: i32 = 3;

/// The `--help` text of a script-run's test conditions, interpolated into the delegate epilog.
pub const HELP_TEXT: &str = r#"Test Conditions:

  A script-run spec carries `## Test Conditions`: one line per test condition that its results rest on, each ending
  with its source, or the single line `- (none)`. Any other task type that carries the section gets the same checks.
  - <condition> | requester: 「<verbatim words>」 (session <36-char session id>, <user|agent|scheduled|thread>)
  - <condition> | current: <absolute path, or <branch>:<path>>
  - <condition> | own
  - (none)
  charliebot delegate checks each requester quote against its session's events, each current path against this host
  (a <branch>:<path> against origin, which a task without a repo cannot use), and refuses a script-run spec without the
  section (exit 2). One model read checks which test conditions the section misses and whether the worker must
  inspect a screenshot, picture or rendered page. An uncovered condition or a need to inspect pictures without
  --needs-images holds dispatch (exit 3). Each hold prints all findings and creates no task. Both kinds count
  toward the same two holds per spec file. The third submission dispatches with the findings recorded.
  A read that gives no answer exits 1 and creates no task."#;

/// Checks the section of a spec: its form, and each source it names. A script-run spec without the section is refused.
/// One refusal lists every source that fails, each with the line it sits on.
pub fn check_section(
  task_spec: &str,
  task_type: StoreTaskType,
  repo: Option<&Path>,
  home: &Path,
) -> Result<(), CliExit> {
  let conditions = match test_conditions::parse(task_spec).map_err(CliExit::usage)? {
    Some(conditions) => conditions,
    None if task_type == StoreTaskType::ScriptRun => {
      return Err(CliExit::usage(format!(
        "a script-run task spec needs a `## {}` section: one line per test condition with its source, or `{}` when it has none",
        test_conditions::TEST_CONDITIONS_HEADING,
        test_conditions::NONE_LINE
      )));
    }
    None => return Ok(()),
  };
  let mut failures = Vec::new();
  for condition in &conditions {
    if let Some(failure) = source_failure(condition, repo, home)? {
      failures.push(format!(
        "- line {}: {}: {failure}. Accepted forms: {}",
        condition.line,
        condition.text,
        test_conditions::ACCEPTED_FORMS
      ));
    }
  }
  if failures.is_empty() {
    return Ok(());
  }
  Err(CliExit::usage(format!(
    "## {} sources not found:\n{}",
    test_conditions::TEST_CONDITIONS_HEADING,
    failures.join("\n")
  )))
}

/// The reason a condition's source fails its check, or `None` when the source holds.
fn source_failure(
  condition: &TestCondition<'_>,
  repo: Option<&Path>,
  home: &Path,
) -> Result<Option<String>, CliExit> {
  match &condition.source {
    Source::Own => Ok(None),
    Source::Requester { quote, session_id, kind } => {
      let events = session_chat_events(home, session_id)
        .map_err(|error| CliExit::error(format!("{error:#}")))?;
      Ok(match events {
        None => Some(format!("session {session_id} has no chat log")),
        Some(events) if quote_in_events(&events, *kind, quote) => None,
        Some(_) => {
          Some(format!("no {} event of session {session_id} contains 「{quote}」", kind.name()))
        }
      })
    }
    Source::Current(CurrentRef::Absolute(path)) => {
      Ok((!Path::new(path).exists()).then(|| format!("file {path} does not exist")))
    }
    Source::Current(CurrentRef::Branch { branch, path }) => {
      let Some(repo) = repo else {
        return Ok(Some(format!(
          "a task without a repository cannot use {branch}:{path}; name an absolute path"
        )));
      };
      let origin_ref = format!("origin/{branch}:{path}");
      let found = git::output(repo, &["cat-file", "-e", &origin_ref], &[]).map_err(|error| {
        CliExit::error(format!("check {origin_ref} in {}: {error}", repo.display()))
      })?;
      Ok(
        (!found.status.success())
          .then(|| format!("{origin_ref} does not exist on the repository's origin")),
      )
    }
  }
}

/// The dispatch gate of `charliebot delegate`. A replayed request returns its existing child and starts no read;
/// any other script-run spec gets the dispatch read. `needs_images` says the command carries `--needs-images`,
/// under which a picture finding holds nothing.
pub fn check_dispatch(
  lazy_host: &LazyHost,
  home: &Path,
  session_id: &str,
  task_spec_file: &str,
  task_spec: &str,
  needs_images: bool,
  request_id: Option<&str>,
) -> Result<(), CliExit> {
  let task_type = StoreTaskType::ScriptRun.as_str();
  let replayed =
    task_child::find_local_task_child(home, session_id, task_spec, Some(task_type), request_id)
      .is_some();
  if replayed {
    return Ok(());
  }
  check_dispatch_read(lazy_host, session_id, Path::new(task_spec_file), task_spec, needs_images)
}

/// The dispatch read of a script-run spec. The spec file's held reads in this run decide the round: the server answers
/// whether this submission is read, or posts with the findings of its earlier holds recorded. A read with findings
/// records itself, prints each finding and exits 3; a read that gives no answer records its reason and exits 1.
fn check_dispatch_read(
  lazy_host: &LazyHost,
  session_id: &str,
  task_spec_path: &Path,
  task_spec: &str,
  needs_images: bool,
) -> Result<(), CliExit> {
  let target = fs::canonicalize(task_spec_path)
    .map_err(|error| CliExit::error(format!("resolve {}: {error}", task_spec_path.display())))?;
  let target = target.to_string_lossy().into_owned();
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
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let reading = match task_conditions_check::read_spec(host, task_spec, needs_images) {
    Ok(reading) => reading,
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
      "Nothing was dispatched. Add any listed test conditions to ## Test Conditions with their sources. ",
      "Add --needs-images if requested above. Run the command again. After two holds, ",
      "the third submission dispatches with the findings recorded."
    )}),
    HELD_EXIT_CODE,
  ))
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

#[cfg(test)]
mod tests {
  use charliebot_core::config;
  use charliebot_store::layout;

  use super::*;

  const SESSION: &str = "11111111-2222-4333-8444-555555555555";

  fn spec(section: &str) -> String {
    format!(
      "## Goal\n\nRun the synthetic check.\n\n## Test Conditions\n\n{section}\n\n## Delivery\n\n- branch\n"
    )
  }

  fn refusal(error: CliExit) -> String {
    error.body["error"].as_str().expect("a refusal names its error").to_string()
  }

  fn home_with_chat_log(bytes: &[u8]) -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temp home");
    let session_dir = config::sessions_dir_in(home.path()).join(SESSION);
    std::fs::create_dir_all(layout::data_dir(&session_dir)).expect("the data directory is created");
    std::fs::write(layout::chat_events_path(&session_dir), bytes).expect("the chat log is written");
    home
  }

  #[test]
  fn a_script_run_without_the_section_is_refused_naming_it_and_none() {
    let home = tempfile::tempdir().expect("a temp home");
    let text = "## Goal\n\nRun it.\n";
    let message =
      refusal(check_section(text, StoreTaskType::ScriptRun, None, home.path()).unwrap_err());
    assert!(message.contains("## Test Conditions"), "{message}");
    assert!(message.contains("- (none)"), "{message}");
  }

  #[test]
  fn an_implement_spec_without_the_section_passes() {
    let home = tempfile::tempdir().expect("a temp home");
    check_section("## Goal\n\nBuild it.\n", StoreTaskType::Implement, None, home.path())
      .expect("no section, no check");
  }

  #[test]
  fn none_alone_passes_for_a_script_run() {
    let home = tempfile::tempdir().expect("a temp home");
    check_section(&spec("- (none)"), StoreTaskType::ScriptRun, None, home.path())
      .expect("none passes");
  }

  #[test]
  fn a_malformed_line_is_refused_naming_its_line() {
    let home = tempfile::tempdir().expect("a temp home");
    let message = refusal(
      check_section(&spec("- timeout of 30 seconds"), StoreTaskType::ScriptRun, None, home.path())
        .unwrap_err(),
    );
    assert!(message.contains("line 7"), "{message}");
    assert!(message.contains("names no source"), "{message}");
    assert!(message.contains("Accepted forms"), "{message}");
  }

  #[test]
  fn a_requester_quote_the_session_does_not_hold_is_refused_naming_its_line_and_the_forms() {
    let home = home_with_chat_log(
      b"{\"type\": \"user\", \"content\": \"the page timeout is 30 seconds\"}\n",
    );
    let text = spec(&format!(
      "- timeout | requester: 「the page timeout is 60 seconds」 (session {SESSION}, user)"
    ));
    let message =
      refusal(check_section(&text, StoreTaskType::ScriptRun, None, home.path()).unwrap_err());
    assert!(message.contains("line 7"), "{message}");
    assert!(message.contains("the page timeout is 60 seconds"), "{message}");
    assert!(message.contains("Accepted forms"), "{message}");
  }

  #[test]
  fn a_requester_quote_the_session_holds_passes() {
    let home = home_with_chat_log(
      b"{\"type\": \"user\", \"content\": \"the page timeout is 30 seconds\"}\n",
    );
    let text = spec(&format!(
      "- timeout | requester: 「the page timeout is 30 seconds」 (session {SESSION}, user)"
    ));
    check_section(&text, StoreTaskType::ScriptRun, None, home.path())
      .expect("the quote is in the session");
  }

  #[test]
  fn a_current_file_that_does_not_exist_is_refused_naming_its_line_and_the_forms() {
    let home = tempfile::tempdir().expect("a temp home");
    let missing = home.path().join("missing.py");
    let text = spec(&format!("- page load | current: {}", missing.display()));
    let message =
      refusal(check_section(&text, StoreTaskType::ScriptRun, None, home.path()).unwrap_err());
    assert!(message.contains("line 7"), "{message}");
    assert!(message.contains("does not exist"), "{message}");
    assert!(message.contains("Accepted forms"), "{message}");
  }

  #[test]
  fn a_current_file_that_exists_passes() {
    let home = tempfile::tempdir().expect("a temp home");
    let present = home.path().join("page_load_check.py");
    std::fs::write(&present, "print(1)\n").expect("the file is written");
    let text = spec(&format!("- page load | current: {}", present.display()));
    check_section(&text, StoreTaskType::ScriptRun, None, home.path()).expect("the file exists");
  }

  #[test]
  fn a_branch_source_is_refused_for_a_task_without_a_repository() {
    let home = tempfile::tempdir().expect("a temp home");
    let message = refusal(
      check_section(
        &spec("- pages without a title are left out | current: main:src/page_load_check.py"),
        StoreTaskType::ScriptRun,
        None,
        home.path(),
      )
      .unwrap_err(),
    );
    assert!(message.contains("line 7"), "{message}");
    assert!(message.contains("without a repository"), "{message}");
  }
}
