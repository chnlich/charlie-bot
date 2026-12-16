//! The model read of a web reply, run by the `web reply` verb when no code finding holds the reply. The probe input is the
//! reply text, the reader vocabulary, the shorthand rule, the action boundaries, the turn record, the recent web replies
//! and stored Now, and the user message and Goal that the server answered with. A read that has findings records them,
//! so the round count sees them.

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::cold_read_probe::read_probe;
use charliebot_tasks::on_demand_context::{UNREAD_MATCHED_SOURCES_FIELD, UNREAD_SOURCE_MAX_CHARS, UNREAD_SOURCES_MAX};
use charliebot_tasks::{cold_read, cold_read_boundaries, cold_read_shorthand, reader_vocabulary};
use serde_json::Value;

use crate::cli_requests::ColdReadCheck;
use crate::reply_rounds;
use crate::route_paths::COLD_READ_CHECK_PATH;

/// The findings of the model read of `text`, recorded when there are any. `unread` is the server's answer to the reply.
pub(crate) fn model_findings(
  lazy_host: &LazyHost,
  session_id: &str,
  text: &str,
  unread: &Value,
) -> Result<Vec<String>, CliExit> {
  let turn_text = unread
    .get("turn_text")
    .and_then(Value::as_str)
    .ok_or_else(|| CliExit::error("the reply-unread response lacks a turn_text string"))?;
  let user_message = unread.get("user_message").and_then(Value::as_str);
  let goal = unread.get("goal").and_then(Value::as_str);
  let current_now = unread.get("current_now").and_then(Value::as_str);
  let recent_replies = recent_reply_texts(unread)?;
  let unread_sources = unread_sources(unread)?;
  let host = lazy_host.get().map_err(exit_error)?;
  let page_genre = host.registry.page_genre_reader().map_err(exit_error)?;
  let rule = cold_read_shorthand::text_rule(host, text).map_err(exit_error)?;
  let (system_prompt, questions) = cold_read::row(cold_read::REPLY)
    .expect("the reply row is registered")
    .prompt_pair(&host.repo_root)
    .map_err(exit_error)?;
  // Question (11) is asked when the turn has a user message, or the session a Goal, to answer. Question (12) is asked on
  // every reply.
  let asks_answer = user_message.is_some() || goal.is_some();
  let (answer_question, undo_question) = cold_read::load_reply_tail_questions(&host.repo_root).map_err(exit_error)?;
  let questions = cold_read::reply_probe_questions(&questions, &answer_question, &undo_question, asks_answer);
  let numbers = cold_read::reply_probe_numbers(asks_answer);
  let vocabulary = reader_vocabulary::load(&host.repo_root, host.cfg.ui.user_name.as_deref(), &host.cfg.ui.known_terms)
    .map_err(exit_error)?;
  let boundaries = cold_read_boundaries::action_boundaries_block(&host.repo_root).map_err(exit_error)?;
  let turn = cold_read::ReplyTurn {
    turn_text,
    recent_replies: &recent_replies,
    current_now,
    user_message,
    goal,
    unread_sources: &unread_sources,
  };
  let probe_prompt = cold_read::reply_probe_input(text, &vocabulary.block, &rule, &boundaries, turn, &questions);
  let probe = read_probe(host, &probe_prompt, &system_prompt, |answer| {
    reply_rounds::read_findings(answer, &numbers, page_genre, &vocabulary.known_terms)
  })
  .map_err(exit_error)?;
  let Some(backend) = probe.backend_id else {
    for (backend, error) in &probe.attempts {
      eprintln!("attempt {backend} failed: {error}");
    }
    return Err(CliExit::error("No light backend was available for this reply."));
  };
  let answer = probe.answer.expect("a successful reply probe has the answering backend's response");
  let findings =
    reply_rounds::read_findings(&answer, &numbers, page_genre, &vocabulary.known_terms).map_err(exit_error)?;
  if !findings.is_empty() {
    let check = ColdReadCheck {
      session_id,
      name: cold_read::REPLY,
      text: Some(text),
      item: None,
      backend: &backend,
      findings: Some(findings.as_slice()),
      answer: Some(&answer),
    };
    client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
  }
  Ok(findings)
}

/// The session's recent web replies that the unread answer carries, oldest first. The server omits the field when the
/// session has no web reply yet, which reads as an empty list.
fn recent_reply_texts(unread: &Value) -> Result<Vec<String>, CliExit> {
  let Some(value) = unread.get("recent_replies") else {
    return Ok(Vec::new());
  };
  let items =
    value.as_array().ok_or_else(|| CliExit::error("the reply-unread response's recent_replies is not an array"))?;
  items
    .iter()
    .map(|item| {
      item.as_str().map(str::to_string).ok_or_else(|| CliExit::error("a recent_replies item is not a string"))
    })
    .collect()
}

/// The sources the server matched to the turn and the session has not read. The unread answer always carries the field:
/// an array of at most `UNREAD_SOURCES_MAX` strings of at most `UNREAD_SOURCE_MAX_CHARS` characters each. A missing
/// field or an item outside those bounds is an error, not an empty list.
fn unread_sources(unread: &Value) -> Result<Vec<String>, CliExit> {
  let items = unread
    .get(UNREAD_MATCHED_SOURCES_FIELD)
    .and_then(Value::as_array)
    .ok_or_else(|| CliExit::error("the reply-unread response lacks an unread_matched_sources array"))?;
  if items.len() > UNREAD_SOURCES_MAX {
    return Err(CliExit::error(format!(
      "unread_matched_sources holds {} items; the limit is {UNREAD_SOURCES_MAX}",
      items.len()
    )));
  }
  items
    .iter()
    .map(|item| {
      let source = item.as_str().ok_or_else(|| CliExit::error("an unread_matched_sources item is not a string"))?;
      if source.chars().count() > UNREAD_SOURCE_MAX_CHARS {
        return Err(CliExit::error(format!(
          "an unread_matched_sources item is longer than {UNREAD_SOURCE_MAX_CHARS} characters"
        )));
      }
      Ok(source.to_string())
    })
    .collect()
}

fn exit_error(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use charliebot_tasks::cold_read;
  use charliebot_tasks::on_demand_context::{UNREAD_SOURCE_MAX_CHARS, UNREAD_SOURCES_MAX};
  use serde_json::json;

  use super::unread_sources;
  use crate::reply_decisions::DECISION_INDEX;

  #[test]
  fn the_unread_answer_must_carry_the_matched_sources_field() {
    assert!(unread_sources(&json!({"turn_text": "turn"})).is_err());
    assert_eq!(unread_sources(&json!({"unread_matched_sources": []})).ok(), Some(Vec::new()));
  }

  #[test]
  fn the_matched_sources_are_bounded_in_count_and_length() {
    let eight: Vec<String> = (0..UNREAD_SOURCES_MAX).map(|index| format!("source {index}")).collect();
    assert_eq!(unread_sources(&json!({"unread_matched_sources": eight})).ok(), Some(eight.clone()));

    let nine: Vec<String> = (0..=UNREAD_SOURCES_MAX).map(|index| format!("source {index}")).collect();
    assert!(unread_sources(&json!({"unread_matched_sources": nine})).is_err());

    let longest = "s".repeat(UNREAD_SOURCE_MAX_CHARS);
    assert!(unread_sources(&json!({"unread_matched_sources": [longest]})).is_ok());
    let too_long = "s".repeat(UNREAD_SOURCE_MAX_CHARS + 1);
    assert!(unread_sources(&json!({"unread_matched_sources": [too_long]})).is_err());
    assert!(unread_sources(&json!({"unread_matched_sources": [7]})).is_err());
  }

  #[test]
  fn the_relevant_unread_sources_block_sits_before_the_questions_and_only_when_present() {
    let sources = vec!["repo:demo/CLAUDE.md (900 B): Demo guide".to_string()];
    let turn = cold_read::ReplyTurn {
      turn_text: "turn",
      recent_replies: &[],
      current_now: None,
      user_message: None,
      goal: None,
      unread_sources: &sources,
    };
    let input = cold_read::reply_probe_input("reply", "VOCAB", "RULE", "BOUNDARIES", turn, "questions");
    assert!(
      input.ends_with("\n\nRELEVANT UNREAD SOURCES\n- repo:demo/CLAUDE.md (900 B): Demo guide\n\nquestions"),
      "{input}"
    );
    let turn = cold_read::ReplyTurn {
      turn_text: "turn",
      recent_replies: &[],
      current_now: None,
      user_message: None,
      goal: None,
      unread_sources: &[],
    };
    let without = cold_read::reply_probe_input("reply", "VOCAB", "RULE", "BOUNDARIES", turn, "questions");
    assert!(!without.contains(cold_read::UNREAD_SOURCES_HEADER), "{without}");
  }

  #[test]
  fn the_reply_question_count_and_the_decision_index_keep_their_positions() {
    assert_eq!(cold_read::REPLY_QUESTION_COUNT, 12);
    assert_eq!(DECISION_INDEX, 8);
  }
}
