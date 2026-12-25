//! Registering a draft card after its cold read: the one path that `slack draft` and `github draft` share.
//!
//! The body is read by the probe a web reply uses, with the reply questions that `cold_read_draft` names. The server
//! answers whether a submission still reads (the web reply's `draft_rounds`). A held body prints its findings and
//! registers nothing: the command exits 3, the code a held reply exits with. The third submission registers the body
//! without a read; an `[AI auto reply]` body then waits for the operator's click, because nothing read the text that
//! was held.
//!
//! The platform's command names who receives the draft. With recipients, the read also asks whether the text greets a
//! person who is not one of them. When the command cannot name them, it prints a warning and reads the draft without
//! that question. A draft for no particular people gets no recipients and no warning.

use charliebot_agents::cli_host::{CliHost, LazyHost};
use charliebot_cli_common::draft::{self as draft_register, AutoReply};
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::{client, resolve};
use charliebot_core::config::CallClass;
use serde_json::{Value, json};

use crate::cold_read;
use crate::cold_read_draft::{self, DRAFT_UNREAD_PATH, Recipient};
use crate::cold_read_probe::{read_probe, text_probe_prompt};
use crate::page_read::COLD_READ_CHECK_PATH;

/// The exit code of a held draft: the code a held web reply exits with.
const HELD_EXIT_CODE: i32 = 3;
/// The error that a held draft's exit carries, after its findings print.
const HELD_MESSAGE: &str = concat!(
  "Nothing was registered: the cold read holds the draft. ",
  "Revise the body and run the command again; the third submission registers it at the latest, ",
  "and an [AI auto reply] body then waits for the operator's click."
);
/// Why an `[AI auto reply]` body that registers without a read waits for the operator's click.
const UNREAD_HOLD_REASON: &str = "the cold read held this text and it was not read again";

/// One model read of a draft body: the backend that answered, its verbatim answer, and the findings of that answer.
pub(crate) struct DraftReading {
  pub(crate) backend: String,
  pub(crate) answer: String,
  pub(crate) findings: Vec<String>,
}

/// Registers a draft card after its cold read. `platform` names the draft platform, and `target` and `body` are the
/// validated target and the body. `answers` names the message an auto-reply body answers. `recipients` gives the people
/// who receive the body, empty when the target is not people; it runs only when the body is read. A held body prints
/// its findings and exits 3 without registering.
pub fn register_draft(
  lazy_host: &LazyHost,
  platform: &str,
  target: Value,
  body: String,
  replaces: Option<&str>,
  answers: Option<&str>,
  recipients: impl FnOnce(&CliHost) -> anyhow::Result<Vec<Recipient>>,
) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(None)?;
  let read_needed = read_needed(&session_id, &body)?;
  let held = verdict(
    read_needed,
    || read_draft(lazy_host, &body, recipients),
    |reading| record_held(&session_id, &body, reading),
  )?;
  if let Some(findings) = held {
    for finding in &findings {
      println!("FAIL: {finding}");
    }
    return Err(CliExit::contract(json!({"error": HELD_MESSAGE}), HELD_EXIT_CODE));
  }
  let auto_reply = if read_needed {
    AutoReply::Send { answers }
  } else {
    AutoReply::Hold { reason: UNREAD_HOLD_REASON }
  };
  draft_register::register(platform, target, body, replaces, auto_reply)
}

/// Whether the server's rounds read this submission: `unread` in the readback of the draft-unread route.
fn read_needed(session_id: &str, body: &str) -> Result<bool, CliExit> {
  let response: Value = client::post_typed(
    DRAFT_UNREAD_PATH,
    &json!({"session_id": session_id, "text": body}),
    None,
    &[],
  )?;
  response
    .get("unread")
    .and_then(Value::as_bool)
    .ok_or_else(|| CliExit::error("the draft-unread response lacks a boolean unread field"))
}

/// The cold read's verdict on one submission: `None` when the draft registers, or its findings when it is held. A
/// submission that the rounds do not read registers without a read. A read with findings is recorded before it holds.
pub(crate) fn verdict(
  read_needed: bool,
  read: impl FnOnce() -> Result<DraftReading, CliExit>,
  record: impl FnOnce(&DraftReading) -> Result<(), CliExit>,
) -> Result<Option<Vec<String>>, CliExit> {
  if !read_needed {
    return Ok(None);
  }
  let reading = read()?;
  if reading.findings.is_empty() {
    return Ok(None);
  }
  record(&reading)?;
  Ok(Some(reading.findings))
}

/// One probe read of the draft body, with the questions the draft reuses and, with recipients, the recipient question.
fn read_draft(
  lazy_host: &LazyHost,
  body: &str,
  recipients: impl FnOnce(&CliHost) -> anyhow::Result<Vec<Recipient>>,
) -> Result<DraftReading, CliExit> {
  let host = lazy_host.get().map_err(anyhow_exit)?;
  let checkout = host.repo_root.clone();
  let recipients = recipients(host).unwrap_or_else(|error| {
    eprintln!("Warning: the recipient was not checked: {error:#}");
    Vec::new()
  });
  let asked = !recipients.is_empty();
  let parse = |answer: &str| cold_read_draft::draft_findings(answer, asked);
  let (system_prompt, questions) =
    cold_read_draft::draft_prompt_pair(&checkout, &recipients).map_err(anyhow_exit)?;
  let probe_prompt = text_probe_prompt(host, body, &questions).map_err(anyhow_exit)?;
  let probe = read_probe(host, CallClass::ColdRead, &probe_prompt, &system_prompt, parse)
    .map_err(anyhow_exit)?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(CliExit::error(no_backend_message(&probe.attempts)));
  };
  let findings = parse(&answer).map_err(anyhow_exit)?;
  Ok(DraftReading { backend, answer, findings })
}

/// Records one held read of the draft body, with its findings and the answer that gave them.
fn record_held(session_id: &str, body: &str, reading: &DraftReading) -> Result<(), CliExit> {
  let check = json!({
    "session_id": session_id,
    "name": cold_read::DRAFT,
    "text": body,
    "backend": reading.backend,
    "findings": reading.findings,
    "answer": reading.answer,
  });
  client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
  Ok(())
}

fn no_backend_message(attempts: &[(String, String)]) -> String {
  let tried: Vec<String> =
    attempts.iter().map(|(backend, error)| format!("{backend}: {error}")).collect();
  format!("no light backend answered the draft's cold read; attempts: [{}]", tried.join("; "))
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use super::*;

  fn reading(answer: &str) -> Result<DraftReading, CliExit> {
    let findings = cold_read_draft::draft_findings(answer, false).map_err(anyhow_exit)?;
    Ok(DraftReading { backend: "probe".to_string(), answer: answer.to_string(), findings })
  }

  #[test]
  fn a_probe_finding_on_question_six_holds_the_draft_and_records_the_read() {
    let answer = "(2) none\n(6) 「把开关关掉」是指令菜单句。";
    let recorded = Cell::new(0);

    let held = verdict(
      true,
      || reading(answer),
      |_| {
        recorded.set(recorded.get() + 1);
        Ok(())
      },
    )
    .unwrap();

    assert_eq!(held, Some(vec!["「把开关关掉」是指令菜单句。".to_string()]));
    assert_eq!(recorded.get(), 1);
  }

  #[test]
  fn a_probe_finding_on_question_two_holds_the_draft_too() {
    let answer = "(2) 开关未解释。\n(6) none";

    assert_eq!(
      cold_read_draft::draft_findings(answer, false).unwrap(),
      vec!["开关未解释。".to_string()]
    );
    assert_eq!(
      verdict(true, || reading(answer), |_| Ok(())).unwrap(),
      Some(vec!["开关未解释。".to_string()])
    );
  }

  #[test]
  fn a_clean_probe_answer_registers_without_a_record() {
    let answer = "(2) none\n(6) none";

    let registered =
      verdict(true, || reading(answer), |_| panic!("a clean read records nothing")).unwrap();

    assert_eq!(registered, None);
  }

  #[test]
  fn a_submission_past_its_rounds_registers_without_a_read() {
    let registered =
      verdict(false, || panic!("the rounds read no further"), |_| panic!("nothing records"))
        .unwrap();

    assert_eq!(registered, None);
  }

  #[test]
  fn the_probe_answers_only_the_draft_questions() {
    // Question (1) names codes and question (3) asks for decision facts; neither is a draft question.
    assert!(cold_read_draft::draft_findings("(2) none\n(6) none", false).unwrap().is_empty());
    assert!(
      cold_read_draft::draft_findings("(1) CODES: a6799847a\n(2) none\n(6) none", false)
        .unwrap()
        .is_empty()
    );
  }
}
