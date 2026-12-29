//! The `## Test Conditions` checks of `charliebot delegate`: the section's form, each requester quote against its named
//! session, and each current source against this host or the repository's origin. `delegate_dispatch_read` asks a
//! model for the conditions the section misses.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::git;
use charliebot_store::metadata::TaskType as StoreTaskType;
use charliebot_store::requester_quotes::{quote_in_events, session_chat_events};
use charliebot_store::test_conditions::{self, Source};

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
  section (exit 2). The dispatch read (below) names the test conditions that the section misses."#;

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
    if let Some(failure) = source_failure(&condition.source, repo, home)? {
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
  source: &Source<'_>,
  repo: Option<&Path>,
  home: &Path,
) -> Result<Option<String>, CliExit> {
  match source {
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
    Source::CurrentFile(path) => {
      Ok((!Path::new(path).exists()).then(|| format!("file {path} does not exist")))
    }
    Source::CurrentBranch { branch, path } => {
      let Some(repo) = repo else {
        return Ok(Some(format!(
          "a task without a repository cannot use {branch}:{path}; name an absolute path"
        )));
      };
      let origin_ref = format!("{}:{path}", git::remote_ref(branch));
      let found =
        git::output(repo, &git::object_exists_args(&origin_ref), &[]).map_err(|error| {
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

  #[test]
  fn a_section_passes_only_when_each_source_holds() {
    const SESSION: &str = "11111111-2222-4333-8444-555555555555";
    let home = tempfile::tempdir().expect("a temp home");
    let session_dir = config::sessions_dir_in(home.path()).join(SESSION);
    std::fs::create_dir_all(layout::data_dir(&session_dir)).expect("the data directory is created");
    std::fs::write(
      layout::chat_events_path(&session_dir),
      b"{\"type\": \"user\", \"content\": \"the page timeout is 30 seconds\"}\n",
    )
    .expect("the chat log is written");
    let script = home.path().join("page_load_check.py");
    std::fs::write(&script, "print(1)\n").expect("the file is written");
    let check = |section: &str, task_type| {
      let spec = format!("## Goal\n\nRun it.\n\n{section}\n\n## Delivery\n\n- branch\n");
      check_section(&spec, task_type, None, home.path())
        .map_err(|refusal| refusal.body["error"].as_str().expect("an error text").to_string())
    };

    check("", StoreTaskType::Implement).expect("another task type needs no section");
    let refused = check("", StoreTaskType::ScriptRun).unwrap_err();
    assert!(
      refused.contains("`## Test Conditions`") && refused.contains("`- (none)`"),
      "{refused}"
    );

    let quote = |words| format!("t | requester: 「{words}」 (session {SESSION}, user)");
    let sources = [
      ("(none)".to_string(), None),
      (quote("the page timeout is 30 seconds"), None),
      (quote("the page timeout is 60 seconds"), Some("60 seconds」")),
      (format!("t | current: {}", script.display()), None),
      (format!("t | current: {}.old", script.display()), Some("does not exist")),
      ("t | current: main:src/check.py".to_string(), Some("a task without a repository")),
      ("timeout of 30 seconds".to_string(), Some("names no source")),
    ];
    for (line, refusal) in sources {
      let checked = check(&format!("## Test Conditions\n\n- {line}"), StoreTaskType::ScriptRun);
      let Some(reason) = refusal else {
        assert_eq!(checked, Ok(()), "{line}");
        continue;
      };
      let error = checked.expect_err(&line);
      for part in ["line 7", reason, "Accepted forms"] {
        assert!(error.contains(part), "{error}");
      }
    }

    let spec = "## Test Conditions\n\n- pages | current: main:src/pages.py\n";
    let refused =
      check_section(spec, StoreTaskType::ScriptRun, Some(home.path()), home.path()).unwrap_err();
    let error = refused.body["error"].as_str().expect("an error text");
    assert!(error.contains("origin/main:src/pages.py does not exist"), "{error}");
  }
}
