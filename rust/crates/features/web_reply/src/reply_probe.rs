//! The model read of a web reply, run by the `web reply` verb when the server asks for one. The probe input is the
//! reply text, the reader vocabulary, the shorthand rule, the action boundaries, the turn record, the recent web replies
//! and stored Now, and the user message and Goal that the server answered with. A read ends either in a verdict, with
//! its findings, or in the reason that no verdict came; the verb records both as a round.

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::cold_read::ReplyTurn;
use charliebot_tasks::cold_read_probe::{ReadBudgetSpent, ReaderFaultSpent, read_probe};
use charliebot_tasks::on_demand_context::{
  UNREAD_MATCHED_SOURCES_FIELD, UNREAD_SOURCE_MAX_CHARS, UNREAD_SOURCES_MAX,
};
use charliebot_tasks::{
  cold_read, cold_read_boundaries, cold_read_links, cold_read_shorthand, reader_vocabulary,
};
use serde_json::Value;

use crate::reply_rounds;

/// What the model read of a reply gave: the findings of an answering reader with its backend and answer, or the reason
/// that no reader gave a verdict.
pub(crate) enum ReplyRead {
  Verdict { backend: String, answer: String, findings: Vec<String> },
  NoVerdict(String),
}

/// The model read of `text` against the turn that the unread answer describes. Every failure before a verdict (the
/// reader's set-up, its reads, or no backend answering) is a read with no verdict, and its reason is the error. A
/// missing or malformed field of the unread answer is an error of the call.
pub(crate) fn read_reply(
  lazy_host: &LazyHost,
  text: &str,
  unread: &Value,
) -> Result<ReplyRead, CliExit> {
  let turn = ProbeTurn::of(unread)?;
  match read_verdict(lazy_host, text, &turn) {
    Ok(read) => Ok(read),
    Err(error) => Ok(ReplyRead::NoVerdict(no_verdict_reason(&error))),
  }
}

/// The fields of the unread answer that the probe input carries.
struct ProbeTurn {
  turn_text: String,
  user_message: Option<String>,
  goal: Option<String>,
  current_now: Option<String>,
  recent_replies: Vec<String>,
  unread_sources: Vec<String>,
}

impl ProbeTurn {
  fn of(unread: &Value) -> Result<Self, CliExit> {
    let turn_text = unread
      .get("turn_text")
      .and_then(Value::as_str)
      .ok_or_else(|| CliExit::error("the reply-unread response lacks a turn_text string"))?;
    Ok(Self {
      turn_text: turn_text.to_string(),
      user_message: unread.get("user_message").and_then(Value::as_str).map(str::to_string),
      goal: unread.get("goal").and_then(Value::as_str).map(str::to_string),
      current_now: unread.get("current_now").and_then(Value::as_str).map(str::to_string),
      recent_replies: recent_reply_texts(unread)?,
      unread_sources: unread_sources(unread)?,
    })
  }
}

fn read_verdict(lazy_host: &LazyHost, text: &str, turn: &ProbeTurn) -> anyhow::Result<ReplyRead> {
  let host = lazy_host.get()?;
  let page_genre = host.registry.page_genre_reader()?;
  let rule = cold_read_shorthand::text_rule(host, text)?;
  let (system_prompt, questions) = cold_read::row(cold_read::REPLY)
    .expect("the reply row is registered")
    .prompt_pair(&host.repo_root)?;
  // Question (11) is asked when the turn has a user message, or the session a Goal, to answer. Question (12) is asked on
  // every reply.
  let asks_answer = turn.user_message.is_some() || turn.goal.is_some();
  let (answer_question, undo_question) = cold_read::load_reply_tail_questions(&host.repo_root)?;
  let questions =
    cold_read::reply_probe_questions(&questions, &answer_question, &undo_question, asks_answer);
  let numbers = cold_read::reply_probe_numbers(asks_answer);
  let vocabulary = reader_vocabulary::load(
    &host.repo_root,
    host.cfg.ui.user_name.as_deref(),
    &host.cfg.ui.known_terms,
  )?;
  let boundaries = cold_read_boundaries::action_boundaries_block(&host.repo_root)?;
  let reply_turn = ReplyTurn {
    turn_text: &turn.turn_text,
    recent_replies: &turn.recent_replies,
    current_now: turn.current_now.as_deref(),
    user_message: turn.user_message.as_deref(),
    goal: turn.goal.as_deref(),
    unread_sources: &turn.unread_sources,
  };
  let probe_prompt = cold_read::reply_probe_input(
    text,
    &vocabulary.block,
    &rule,
    &boundaries,
    reply_turn,
    &questions,
  )?;
  // The decision question names a link by the handle that the input gave it, so each read gets the address back first.
  let findings_of = |answer: &str| {
    let answer = cold_read_links::restore_link_fields(text, answer)?;
    reply_rounds::read_findings(&answer, &numbers, page_genre, &vocabulary.known_terms)
  };
  let probe = read_probe(host, &probe_prompt, &system_prompt, findings_of)?;
  let Some(backend) = probe.backend_id else {
    return Ok(ReplyRead::NoVerdict(format!(
      "could not start a reader; attempts: {}",
      attempts_text(&probe.attempts)
    )));
  };
  let answer = probe.answer.expect("a successful reply probe has the answering backend's response");
  let findings = findings_of(&answer)?;
  Ok(ReplyRead::Verdict { backend, answer, findings })
}

/// The reason of a read that gave no verdict, from the error that ended it. A read that ran out of its limit did not
/// answer in time; a read whose answers all broke the format gave off-form answers; any other error is a reader or
/// configuration fault that stopped the reader from starting.
fn no_verdict_reason(error: &anyhow::Error) -> String {
  if error.is::<ReadBudgetSpent>() {
    format!("did not answer in time: {error:#}")
  } else if error.is::<ReaderFaultSpent>() {
    "gave three answers the reader could not read".to_string()
  } else {
    format!("could not start a reader: {error:#}")
  }
}

/// The failed attempts of a probe, each with its backend, in order.
fn attempts_text(attempts: &[(String, String)]) -> String {
  attempts
    .iter()
    .map(|(backend, error)| format!("{backend}: {error}"))
    .collect::<Vec<_>>()
    .join("; ")
}

/// The session's recent web replies that the unread answer carries, oldest first. The server omits the field when the
/// session has no web reply yet, which reads as an empty list.
fn recent_reply_texts(unread: &Value) -> Result<Vec<String>, CliExit> {
  let Some(value) = unread.get("recent_replies") else {
    return Ok(Vec::new());
  };
  let items = value
    .as_array()
    .ok_or_else(|| CliExit::error("the reply-unread response's recent_replies is not an array"))?;
  items
    .iter()
    .map(|item| {
      item
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| CliExit::error("a recent_replies item is not a string"))
    })
    .collect()
}

/// The sources the server matched to the turn and the session has not read. The unread answer always carries the field:
/// an array of at most `UNREAD_SOURCES_MAX` strings of at most `UNREAD_SOURCE_MAX_CHARS` characters each. A missing
/// field or an item outside those bounds is an error, not an empty list.
fn unread_sources(unread: &Value) -> Result<Vec<String>, CliExit> {
  let items =
    unread.get(UNREAD_MATCHED_SOURCES_FIELD).and_then(Value::as_array).ok_or_else(|| {
      CliExit::error("the reply-unread response lacks an unread_matched_sources array")
    })?;
  if items.len() > UNREAD_SOURCES_MAX {
    return Err(CliExit::error(format!(
      "unread_matched_sources holds {} items; the limit is {UNREAD_SOURCES_MAX}",
      items.len()
    )));
  }
  items
    .iter()
    .map(|item| {
      let source = item
        .as_str()
        .ok_or_else(|| CliExit::error("an unread_matched_sources item is not a string"))?;
      if source.chars().count() > UNREAD_SOURCE_MAX_CHARS {
        return Err(CliExit::error(format!(
          "an unread_matched_sources item is longer than {UNREAD_SOURCE_MAX_CHARS} characters"
        )));
      }
      Ok(source.to_string())
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use charliebot_tasks::cold_read;
  use charliebot_tasks::cold_read_probe::{LightProbe, budget_left, read_until_answer};
  use charliebot_tasks::cold_read_reread::ReadBudget;
  use charliebot_tasks::on_demand_context::{UNREAD_SOURCE_MAX_CHARS, UNREAD_SOURCES_MAX};
  use serde_json::json;
  use std::time::Duration;

  use super::{no_verdict_reason, unread_sources};
  use crate::reply_decisions::DECISION_INDEX;

  #[test]
  fn the_unread_answer_must_carry_the_matched_sources_field() {
    assert!(unread_sources(&json!({"turn_text": "turn"})).is_err());
    assert_eq!(unread_sources(&json!({"unread_matched_sources": []})).ok(), Some(Vec::new()));
  }

  #[test]
  fn the_matched_sources_are_bounded_in_count_and_length() {
    let eight: Vec<String> =
      (0..UNREAD_SOURCES_MAX).map(|index| format!("source {index}")).collect();
    assert_eq!(unread_sources(&json!({"unread_matched_sources": eight})).ok(), Some(eight.clone()));

    let nine: Vec<String> =
      (0..=UNREAD_SOURCES_MAX).map(|index| format!("source {index}")).collect();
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
    let input =
      cold_read::reply_probe_input("reply", "VOCAB", "RULE", "BOUNDARIES", turn, "questions")
        .unwrap();
    assert!(
      input.ends_with(
        "\n\nRELEVANT UNREAD SOURCES\n- repo:demo/CLAUDE.md (900 B): Demo guide\n\nquestions"
      ),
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
    let without =
      cold_read::reply_probe_input("reply", "VOCAB", "RULE", "BOUNDARIES", turn, "questions")
        .unwrap();
    assert!(!without.contains(cold_read::UNREAD_SOURCES_HEADER), "{without}");
  }

  #[test]
  fn the_reply_question_count_and_the_decision_index_keep_their_positions() {
    assert_eq!(cold_read::REPLY_QUESTION_COUNT, 12);
    assert_eq!(DECISION_INDEX, 8);
  }

  #[test]
  fn each_no_verdict_error_gives_its_own_reason() {
    let spent = budget_left(
      &ReadBudget::new(Duration::ZERO),
      &[("probe".to_string(), "timed out".to_string())],
    )
    .expect_err("a spent budget ends the read");
    let timed_out = no_verdict_reason(&spent);
    assert!(
      timed_out.starts_with("did not answer in time: cold read reached its total limit"),
      "{timed_out}"
    );
    assert!(timed_out.contains("probe: timed out"), "{timed_out}");

    let Err(off_form) = read_until_answer(
      |_| {
        Ok(LightProbe {
          attempts: Vec::new(),
          backend_id: Some("probe".to_string()),
          answer: Some("off".to_string()),
        })
      },
      |_: &str| -> anyhow::Result<()> { Err(anyhow::anyhow!("answer 5 is not a list")) },
    ) else {
      panic!("three off-form answers end the read");
    };
    assert_eq!(no_verdict_reason(&off_form), "gave three answers the reader could not read");

    let configuration =
      anyhow::anyhow!("no probe backend resolvable: backends.calls.probe is unset");
    assert_eq!(
      no_verdict_reason(&configuration),
      "could not start a reader: no probe backend resolvable: backends.calls.probe is unset"
    );
  }
}
