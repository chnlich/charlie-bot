use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;

use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit, ended_run_hint};
use charliebot_core::proc_identity::PID_START_FIELD;
use charliebot_core::run_token::{RUN_IDENTITY_UNKNOWN_DETAIL, RUN_TOKEN_ENV};
use charliebot_core::{config, credentials, event_types, run_token};
use charliebot_store::chat_events::{self, LineRule, LogReadError};
use charliebot_store::metadata::{MetadataReadError, TaskProfile};
use charliebot_store::run_records::{RUN_METADATA_NAME, RunRecord};
use charliebot_store::{layout, metadata, run_identity};
use clap::builder::PossibleValuesParser;
use clap::{ArgAction, Args};
use serde_json::{Value, json};

use super::error::{error_line, exit_error};
use crate::store_root;

#[derive(Args)]
pub(super) struct QueryArgs {
  /// A topic, or `<topic>/<slug>` for one entry (repeatable).
  #[arg(long, action = ArgAction::Append)]
  topic: Vec<String>,
  /// Only entries whose audience contains this value.
  #[arg(long, value_parser = PossibleValuesParser::new(crate::memory::AUDIENCE_ELEMENTS))]
  audience: Option<String>,
  /// Print index lines (`<topic>/<slug> · <title>`) instead of full text: those of the `--topic` topics, or
  /// those of every topic when `--topic` is absent.
  #[arg(long)]
  index: bool,
  /// Only entries in resident topics.
  #[arg(long)]
  resident: bool,
  /// Store root to read.
  #[arg(long)]
  dir: Option<PathBuf>,
}

pub(super) fn query(args: &QueryArgs) -> Result<(), CliExit> {
  if args.topic.is_empty() && !args.index {
    exit_error(
      "error: query needs --topic <topic> for full text, or --index for index lines (--index alone lists every topic)",
    );
  }
  let token = std::env::var(RUN_TOKEN_ENV).unwrap_or_default();
  let fixed_audience = if token.trim().is_empty() {
    None
  } else {
    let home_dir = charliebot_home_or_exit()?;
    Some(run_scoped_audience(&home_dir, token.trim())?)
  };
  if let Some(fixed) = fixed_audience.as_deref()
    && args.audience.as_deref().is_some_and(|audience| audience != fixed)
  {
    exit_error(&format!(
      "error: --audience {} contradicts the run credential's fixed audience '{fixed}'; a run token cannot broaden its own query",
      args.audience.as_deref().expect("the audience mismatch has a requested audience")
    ));
  }
  let audience = fixed_audience.as_deref().or(args.audience.as_deref());
  let memory_dir = match args.dir.as_deref().filter(|path| !path.as_os_str().is_empty()) {
    Some(path) => PathBuf::from(charliebot_core::paths::expanduser(&path.to_string_lossy())),
    None => store_root::memory_dir_in(&charliebot_home_or_exit()?),
  };
  let store =
    crate::memory::load_store(&memory_dir).map_err(|error| CliExit::error(error.to_string()))?;
  // A value without `/` names a topic, and `<topic>/<slug>` names one entry.
  let mut wanted_topics = BTreeSet::new();
  let mut wanted_ids = BTreeSet::new();
  let mut refused = false;
  for value in args.topic.iter().map(String::as_str) {
    let topic = value.split_once('/').map_or(value, |(topic, _)| topic);
    if !store.topics.contains_key(topic) {
      error_line(&format!("error: unknown topic: {value}"));
      refused = true;
    } else if topic == value {
      wanted_topics.insert(value);
    } else if store.entries.iter().any(|entry| entry.id() == value) {
      wanted_ids.insert(value);
    } else {
      error_line(&format!(
        "error: unknown entry: {value} (list its topic with `charliebot memory query --topic {topic} --index`)"
      ));
      refused = true;
    }
  }
  if refused {
    process::exit(1);
  }
  let residents = crate::memory::resident_topic_names(&store);
  // No `--topic` value is the `--index` form over every topic: the full-text form always names one.
  let mut matched: Vec<_> = store
    .entries
    .iter()
    .filter(|entry| {
      args.topic.is_empty()
        || entry.topic.as_deref().is_some_and(|topic| wanted_topics.contains(topic))
        || wanted_ids.contains(entry.id().as_str())
    })
    .filter(|entry| audience.is_none_or(|value| crate::memory::audience_allows(entry, value)))
    .filter(|entry| {
      !args.resident || entry.topic.as_deref().is_some_and(|topic| residents.contains(topic))
    })
    .collect();
  matched.sort_by(|left, right| {
    crate::memory::entry_order_key(left).cmp(&crate::memory::entry_order_key(right))
  });
  if args.index {
    for entry in matched {
      println!("{}", crate::memory::index_line(entry));
    }
  } else {
    for entry in matched {
      println!("{}", crate::memory::full_text(entry));
    }
  }
  Ok(())
}

/// The error line for a run token refusal: the server's text, and the ended-run hint when the run has ended.
fn refusal_line(detail: &str) -> String {
  match ended_run_hint(detail) {
    Some(hint) => format!("error: {detail}: {hint}"),
    None => format!("error: {detail}"),
  }
}

fn run_scoped_audience(home_dir: &Path, token: &str) -> Result<String, CliExit> {
  let credentials =
    credentials::load_credentials(home_dir).map_err(|error| CliExit::error(error.to_string()))?;
  let key = credentials
    .access_key()
    .map_err(|error| CliExit::error(error.to_string()))?
    .unwrap_or_default();
  let claims = match run_token::verify_run_token(token, &key) {
    Ok(claims) => claims,
    Err(error) => exit_error(&format!("error: invalid run token: {error}")),
  };
  let sessions_root = config::sessions_dir_in(home_dir);
  let session_dir = sessions_root.join(&claims.session_id);
  let run_path = layout::run_dir(&session_dir, &claims.run_id).join(RUN_METADATA_NAME);
  let identity = run_identity::read_run_identity_sync(&run_path)
    .map_err(|error| CliExit::error(error.to_string()))?;
  let Some(identity) = identity else {
    exit_error(&refusal_line(RUN_IDENTITY_UNKNOWN_DETAIL));
  };
  let run: RunRecord = serde_json::from_value(json!({
    "id": identity.id,
    "session_id": claims.session_id,
    "pid": identity.pid,
    (PID_START_FIELD): identity.pid_start,
  }))
  .map_err(|error| CliExit::error(error.to_string()))?;
  let events_path = layout::chat_events_path(&session_dir);
  let events = read_run_events(&events_path)?;
  if let Some(refusal) = run_identity::run_identity_refusal(Some(&run), &events) {
    exit_error(&refusal_line(refusal));
  }
  let metadata = load_json_metadata(&layout::metadata_path(&session_dir))?;
  let profile = metadata.as_ref().and_then(|value| value.get("profile")).and_then(Value::as_str);
  match profile {
    Some(name) if name == TaskProfile::Manager.as_str() => Ok("master".to_string()),
    Some(name) if name == TaskProfile::Worker.as_str() => Ok("worker".to_string()),
    None | Some(_) => exit_error(&format!(
      "error: run token references session {}, which is not a task-tree node in this instance",
      claims.session_id
    )),
  }
}

/// The `run_finished` events of a session's live chat log. The log is read line by line, and a line that is not UTF-8
/// or not a JSON object fails the query with its file and physical line: skipping it could hide the run's end.
fn read_run_events(path: &Path) -> Result<Vec<Value>, CliExit> {
  let lines = match chat_events::read_chat_lines(path, LineRule::PerLine) {
    Ok(lines) => lines,
    Err(LogReadError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(LogReadError::Io(error)) => {
      return Err(CliExit::error(format!("read {}: {error}", path.display())));
    }
    Err(error @ LogReadError::Line { .. }) => return Err(CliExit::error(error.to_string())),
  };
  let mut run_finished = Vec::new();
  for line in lines {
    let line = line.map_err(|error| CliExit::error(error.to_string()))?;
    let event = line.decode().map_err(|error| {
      CliExit::error(format!(
        "{}: line {}: not a JSON object: {error}",
        path.display(),
        line.number
      ))
    })?;
    if !event.is_object() {
      return Err(CliExit::error(format!(
        "{}: line {}: not a JSON object",
        path.display(),
        line.number
      )));
    }
    if event.get("type").and_then(Value::as_str) == Some(event_types::RUN_FINISHED) {
      run_finished.push(event);
    }
  }
  Ok(run_finished)
}

fn load_json_metadata(path: &Path) -> Result<Option<Value>, CliExit> {
  if !path.exists() {
    return Ok(None);
  }
  match metadata::read_metadata_value(path) {
    Ok(value) => Ok(Some(value)),
    Err(MetadataReadError::Io(error)) => {
      Err(CliExit::error(format!("read {}: {error}", path.display())))
    }
    // A file that is not JSON names no profile: the read answers None for one.
    Err(MetadataReadError::Json(_)) => Ok(None),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_half_json_line_in_the_chat_log_fails_the_query_naming_the_file_and_line() {
    let temp = tempfile::tempdir().expect("a temp directory");
    let path = temp.path().join("chat_events.jsonl");
    std::fs::write(&path, b"{\"type\": \"run_finished\"}\n{\"type\": \"run_fin\n")
      .expect("the log is written");

    let error = read_run_events(&path).expect_err("the half line fails the query");

    let text = error.body.to_string();
    assert!(text.contains(&format!("{}: line 2: not a JSON object", path.display())), "{text}");
  }

  #[test]
  fn a_blank_line_in_the_chat_log_is_skipped_and_the_run_finished_event_after_it_is_found() {
    let temp = tempfile::tempdir().expect("a temp directory");
    let path = temp.path().join("chat_events.jsonl");
    std::fs::write(&path, b"{\"type\": \"text\"}\n\n{\"type\": \"run_finished\"}\n")
      .expect("the log is written");

    let events = read_run_events(&path).expect("the blank line is skipped");

    assert_eq!(events, vec![serde_json::json!({"type": "run_finished"})]);
  }

  #[test]
  fn a_line_that_is_not_utf8_in_the_chat_log_fails_the_query_naming_the_line() {
    let temp = tempfile::tempdir().expect("a temp directory");
    let path = temp.path().join("chat_events.jsonl");
    std::fs::write(&path, b"{\"type\": \"run_finished\"}\n\xff\xfe\n").expect("the log is written");

    let error = read_run_events(&path).expect_err("the line that is not UTF-8 fails the query");

    let text = error.body.to_string();
    assert!(text.contains(&format!("{}: line 2", path.display())), "{text}");
  }

  #[test]
  fn a_run_finished_event_is_read_from_a_whole_log() {
    let temp = tempfile::tempdir().expect("a temp directory");
    let path = temp.path().join("chat_events.jsonl");
    std::fs::write(
      &path,
      b"{\"type\": \"user\"}\n{\"type\": \"run_finished\", \"run_id\": \"r1\"}\n",
    )
    .expect("the log is written");

    let events = read_run_events(&path).expect("the log reads");

    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["run_id"], "r1");
  }

  #[test]
  fn the_index_and_topic_queries_on_a_worktree_of_the_store_read_the_worktrees_entries() {
    let temp = tempfile::tempdir().expect("a temp directory");
    let (store, worktree) = crate::tests::store_with_worktree(temp.path());
    let index = QueryArgs {
      topic: Vec::new(),
      audience: None,
      index: true,
      resident: false,
      dir: Some(worktree.clone()),
    };
    query(&index).expect("the index query on the worktree succeeds");
    let topic = QueryArgs { topic: vec!["profile".to_string()], index: false, ..index };
    query(&topic).expect("the topic query on the worktree succeeds");

    let ids = |root: &Path| -> Vec<String> {
      crate::memory::load_store(root)
        .expect("the store loads")
        .entries
        .iter()
        .map(|entry| entry.id())
        .collect()
    };
    assert_eq!(ids(&worktree), ["profile/main-entry", "profile/proposal-entry"]);
    assert_eq!(ids(&store), ["profile/main-entry"]);
  }
}
