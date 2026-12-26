//! The `## Test Conditions` checks of `charliebot delegate`: the section's form, each requester quote against its named
//! session, and each current source against this host or the repository's origin. `delegate_dispatch_read` asks a
//! model for the conditions the section misses.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::git;
use charliebot_store::metadata::TaskType as StoreTaskType;
use charliebot_store::requester_quotes::{quote_in_events, session_chat_events};
use charliebot_store::test_conditions::{self, CurrentRef, Source, TestCondition};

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
  section (exit 2). The dispatch read (below) names the test conditions that the section misses.
  After a successful script-run with listed conditions, the check reports the work run blocked only when a script
  differs from a listed condition. The report begins with CONDITIONS: mismatch and names the differing rows."#;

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
