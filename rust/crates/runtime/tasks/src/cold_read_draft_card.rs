//! Registering a draft card after its cold read: the one path that `slack draft` and `github draft` share.
//!
//! The body is read by the reply probe's backend path, with the draft questions that `cold_read_draft` builds. The server
//! answers whether a submission still reads (the web reply's `draft_rounds`). A held body prints its findings and
//! registers nothing: the command exits 3, the code a held reply exits with. The third submission registers the body
//! without a read; an `[AI auto reply]` body then waits for the operator's click, because nothing read the text that
//! was held. Where the platform shows the app that sent a message (Slack), a body that waits for the click registers
//! without the prefix.
//!
//! A message draft that names the operator's request (`asked_by`) is first checked by the server, which refuses an event that
//! is not the operator's own message. The read then judges whether those words ask for this message. The draft stores
//! the event, and is sent, only when they do. When they do not, or no read ran, the card registers without it and waits
//! for the operator's click.
//!
//! A target can be the operator's own decision. Such a draft waits for the click, or goes out on the
//! words that `asked_by` names. The read then answers which decision the words give, without seeing the card's own, and
//! the server compares the two at send time. A decision that needs no text is read too.
//!
//! The platform's command names who receives the draft. With recipients, the read also asks whether the text greets a
//! person who is not one of them. When the command cannot name them, it prints a warning and reads the draft without
//! that question. A draft for no particular people gets no recipients and no warning.

use charliebot_agents::cli_host::{CliHost, LazyHost};
use charliebot_cli_common::draft::{self as draft_register, ASKED_PATH, AfterRegister};
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE};
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_cli_common::{client, resolve};
use charliebot_core::config::CallClass;
use charliebot_core::event_types::{AI_AUTO_REPLY_PREFIX, without_ai_auto_reply_prefix};
use serde_json::{Value, json};

use crate::cold_read;
use crate::cold_read_draft::{
  self, DRAFT_UNREAD_PATH, DraftAnswer, Recipient, Request, RequestAnswer,
};
use crate::cold_read_probe::{read_probe, text_probe_prompt};
use crate::page_read::COLD_READ_CHECK_PATH;

/// The error that a held draft's exit carries, after its findings print.
const HELD_MESSAGE: &str = concat!(
  "Nothing was registered: the cold read holds the draft. ",
  "Revise the body and run the command again; the third submission registers it at the latest, ",
  "and its card then waits for the operator's click."
);
/// Why a draft that could go out without a click, and registers without a read, waits for the operator's click.
const UNREAD_HOLD_REASON: &str = "the cold read held this text and it was not read again";
/// What the read gets for a decision without a text, as `draft_verdict_question` in `prompts/cold_read.md` states it.
const NO_TEXT: &str = "(no text)";

/// One model read of a draft body: the backend that answered, its verbatim answer, and the findings of that answer.
pub(crate) struct DraftReading {
  pub(crate) backend: String,
  pub(crate) answer: String,
  pub(crate) findings: Vec<String>,
  pub(crate) request: Option<RequestAnswer>,
}

/// What one draft refers to besides its target and body.
#[derive(Default)]
pub struct DraftRefs<'a> {
  /// The draft id that this one replaces.
  pub replaces: Option<&'a str>,
  /// The message that an auto-reply body answers.
  pub answers: Option<&'a str>,
  /// The event number of the operator's message that asks for an auto-reply body, or that gives the `decision`.
  pub asked_by: Option<u64>,
  /// Why a decision waits when no operator message is named.
  pub decision: Option<&'a str>,
  /// The platform shows the app that sent a message, so a body that waits for the click drops the auto-reply prefix.
  pub shows_sender: bool,
}

/// Registers a draft card after its cold read. `platform` names the draft platform, and `target` and `body` are the
/// validated target and the body. A body without a text, which the platform's command allows only where the target takes
/// one, is read only when the draft names the operator's words. An auto-reply body names one of `refs.answers` and
/// `refs.asked_by`. `recipients` gives the people who receive the body, empty when the target is not people; it runs
/// only when the body is read. A held body prints its findings and exits 3 without registering.
pub fn register_draft(
  lazy_host: &LazyHost,
  platform: &str,
  target: Value,
  body: String,
  refs: DraftRefs<'_>,
  recipients: impl FnOnce(&CliHost) -> anyhow::Result<Vec<Recipient>>,
) -> Result<(), CliExit> {
  let DraftRefs { replaces, answers, asked_by, decision, shows_sender } = refs;
  if decision.is_some() && asked_by.is_some() {
    // Only the server may decide that a reading authorizes the post.
    return draft_register::register(
      platform,
      target,
      body,
      replaces,
      asked_by,
      AfterRegister::ReadDecision(crate::cold_read_probe::COLD_READ_TOTAL_TIMEOUT),
    );
  }
  let session_id = resolve::resolve_from_env(None)?;
  // The server refuses an event that is not the operator's own message before anything else runs.
  let request = match asked_by {
    Some(event) => Some(client::post_typed::<_, Value>(
      ASKED_PATH,
      &json!({
        (SESSION_ID): session_id,
        (draft_register::PLATFORM): platform,
        (draft_register::TARGET): target,
        (draft_register::ASKED_BY): event,
        (draft_register::REPLACES): replaces,
      }),
      None,
      &[],
    )?),
    None => None,
  };
  let request = request.as_ref().map(Request::Message);
  let read_needed = !body.trim().is_empty() && read_needed(&session_id, &body)?;
  // Why a draft that no read judged, or that the read did not find asked for, waits for the click.
  let mut wait = (!read_needed).then(|| UNREAD_HOLD_REASON.to_string());
  let mut not_read = None;
  let held = verdict(
    read_needed,
    || match lazy_host
      .get()
      .map_err(anyhow_exit)
      .and_then(|host| read_draft(host, &body, recipients, request))
    {
      Ok(reading) => {
        wait = reading.request.as_ref().and_then(not_asked);
        Ok(reading)
      }
      Err(error) if request.is_some() => {
        not_read = Some(format!("the cold read could not run: {}", error.body));
        Ok(DraftReading {
          backend: String::new(),
          answer: String::new(),
          findings: Vec::new(),
          request: None,
        })
      }
      Err(error) => Err(error),
    },
    |reading| record_held(&session_id, &body, reading),
  )?;
  if let Some(findings) = held {
    for finding in &findings {
      println!("FAIL: {finding}");
    }
    return Err(CliExit::contract(json!({"error": HELD_MESSAGE}), HELD_EXIT_CODE));
  }
  let wait = decision.map(str::to_string).or(not_read).or(wait);
  let may_send = body.starts_with(AI_AUTO_REPLY_PREFIX);
  let (asked_by, next) = match &wait {
    _ if !may_send => (None, AfterRegister::Wait),
    Some(reason) => (None, AfterRegister::Hold { reason }),
    None => (asked_by, AfterRegister::Send { answers }),
  };
  let body = registered_body(body, shows_sender, next);
  draft_register::register(platform, target, body, replaces, asked_by, next)
}

/// The body that registers: a held one drops the auto-reply prefix where the platform shows the sending app.
fn registered_body(body: String, shows_sender: bool, next: AfterRegister<'_>) -> String {
  if shows_sender && matches!(next, AfterRegister::Hold { .. }) {
    without_ai_auto_reply_prefix(&body).to_string()
  } else {
    body
  }
}

/// Reads a decision on the server, including an approval without a comment.
pub fn read_decision(host: &CliHost, body: &str, request: &Value) -> Result<String, String> {
  let reading = read_draft(host, body, |_| Ok(Vec::new()), Some(Request::Verdict(request)))
    .map_err(|error| format!("the cold read could not run: {}", error.body))?;
  let answer = reading.request.ok_or("the cold read gave no decision")?;
  if !answer.passed {
    return Err(format!("this text does not pass as what the operator asked for: {}", answer.text));
  }
  if !body.trim().is_empty() && !reading.findings.is_empty() {
    return Err(reading.findings.join("\n"));
  }
  Ok(answer.text)
}

fn not_asked(answer: &RequestAnswer) -> Option<String> {
  let RequestAnswer { text, passed } = answer;
  if *passed {
    return None;
  }
  let found = "the operator's words do not ask for this message:";
  Some(format!(
    "the cold read found that {found} {text} If the user asked for it in another message than the named one, name that \
     message with --asked-by and this card with --replaces."
  ))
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
  host: &CliHost,
  body: &str,
  recipients: impl FnOnce(&CliHost) -> anyhow::Result<Vec<Recipient>>,
  request: Option<Request<'_>>,
) -> Result<DraftReading, CliExit> {
  let checkout = host.repo_root.clone();
  let recipients = recipients(host).unwrap_or_else(|error| {
    eprintln!("Warning: the recipient was not checked: {error:#}");
    Vec::new()
  });
  let asked = !recipients.is_empty();
  let parse = |answer: &str| cold_read_draft::draft_findings(answer, asked, request.is_some());
  let (system_prompt, questions) =
    cold_read_draft::draft_prompt_pair(&checkout, body, &recipients, request)
      .map_err(anyhow_exit)?;
  let piped = if body.trim().is_empty() { NO_TEXT } else { body };
  let probe_prompt = text_probe_prompt(host, piped, &questions).map_err(anyhow_exit)?;
  let probe = read_probe(host, CallClass::ColdRead, &probe_prompt, &system_prompt, parse)
    .map_err(anyhow_exit)?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(CliExit::error(no_backend_message(&probe.attempts)));
  };
  let DraftAnswer { findings, request } = parse(&answer).map_err(anyhow_exit)?;
  Ok(DraftReading { backend, answer, findings, request })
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
    let findings =
      cold_read_draft::draft_findings(answer, false, false).map_err(anyhow_exit)?.findings;
    Ok(DraftReading {
      backend: "probe".to_string(),
      answer: answer.to_string(),
      findings,
      request: None,
    })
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
      cold_read_draft::draft_findings(answer, false, false).unwrap().findings,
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
  fn only_a_held_body_on_a_platform_that_shows_the_sender_loses_the_auto_reply_prefix() {
    let body = "[AI auto reply] The build is green.";
    let held = AfterRegister::Hold { reason: UNREAD_HOLD_REASON };

    assert_eq!(registered_body(body.to_string(), true, held), "The build is green.");
    let repeated = format!("{AI_AUTO_REPLY_PREFIX}\n{body}");
    assert_eq!(registered_body(repeated.clone(), true, held), "The build is green.");
    assert_eq!(registered_body(repeated.clone(), false, held), repeated);
    assert_eq!(registered_body(body.to_string(), false, held), body);
    assert_eq!(
      registered_body(body.to_string(), true, AfterRegister::Send { answers: None }),
      body
    );
  }

  #[test]
  fn the_probe_answers_only_the_draft_questions() {
    // Question (1) names codes and question (3) asks for decision facts; neither is a draft question.
    assert!(
      cold_read_draft::draft_findings("(2) none\n(6) none", false, false)
        .unwrap()
        .findings
        .is_empty()
    );
    assert!(
      cold_read_draft::draft_findings("(1) CODES: a6799847a\n(2) none\n(6) none", false, false)
        .unwrap()
        .findings
        .is_empty()
    );
  }
}
