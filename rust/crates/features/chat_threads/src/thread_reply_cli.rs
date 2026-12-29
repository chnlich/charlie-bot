//! The shared preflight, cold read and post path for command-side thread replies.

use std::io::Write;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::channel_verb::{ReplyArgs, THREAD};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE, charliebot_home_or_exit};
use charliebot_cli_common::fields::{SESSION_ID, TEXT};
use charliebot_cli_common::{files, json_out, resolve};
use charliebot_core::config::CallClass;
use charliebot_tasks::cold_read_probe::{attempts_text, no_verdict_reason, read_probe};
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use charliebot_tasks::reply_deadline;
use charliebot_tasks::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use charliebot_tasks::session_turn::TURN_TEXT_FIELD;
use serde_json::{Map, Value, json};

use charliebot_tasks::cold_read;

/// What the model read of a thread reply gave: the findings of an answering reader with its backend and answer, or the
/// reason that no reader gave a verdict.
enum Reading {
  Verdict { backend: String, answer: String, findings: Vec<String> },
  NoVerdict(String),
}

struct ReplySubmission<'a> {
  check_endpoint: &'a str,
  post_endpoint: &'a str,
  session_id: &'a str,
  text: &'a str,
  check_extra: Option<&'a Map<String, Value>>,
  post_extra: Option<&'a Map<String, Value>>,
}

/// The `reply` verb of a channel whose reply names at most the thread it answers: `--thread` goes to the check and to the
/// post.
pub(crate) fn post_thread_reply(
  host: &LazyHost,
  check_endpoint: &str,
  post_endpoint: &str,
  reply: &ReplyArgs,
  thread: Option<&str>,
) -> Result<(), CliExit> {
  let extra = thread.map(|thread| Map::from_iter([(THREAD.to_string(), json!(thread))]));
  post_reply(
    host,
    check_endpoint,
    post_endpoint,
    reply.session.as_deref(),
    &reply.file,
    extra.clone(),
    extra,
  )
}

/// The common command path for Feishu, Slack and Discord thread replies.
pub(crate) fn post_reply(
  host: &LazyHost,
  check_endpoint: &str,
  post_endpoint: &str,
  session: Option<&str>,
  file_arg: &str,
  check_extra: Option<Map<String, Value>>,
  post_extra: Option<Map<String, Value>>,
) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(session)?;
  let text = files::read_reply_text(file_arg)?;
  let readback = run_reply(
    ReplySubmission {
      check_endpoint,
      post_endpoint,
      session_id: &session_id,
      text: &text,
      check_extra: check_extra.as_ref(),
      post_extra: post_extra.as_ref(),
    },
    |endpoint, body| client::post(endpoint, body, None, &[]),
    |reply, turn| read_reply(host, reply, turn),
  )?;
  print!("{}", json_out::render(&readback, None));
  if let Ok(home) = charliebot_home_or_exit()
    && let Some(hint) = reply_deadline::hint(&home, &session_id, &text)
  {
    let _ = Write::write_fmt(&mut std::io::stderr(), format_args!("{hint}\n"));
  }
  Ok(())
}

fn run_reply(
  submission: ReplySubmission<'_>,
  mut post: impl FnMut(&str, Value) -> Result<Value, CliExit>,
  mut read: impl FnMut(&str, &str) -> Reading,
) -> Result<Value, CliExit> {
  let check_payload = reply_payload(submission.session_id, submission.text, submission.check_extra);
  let check = post(submission.check_endpoint, check_payload)?;
  if check.get("posted").and_then(Value::as_bool) == Some(true) {
    return Ok(check);
  }
  let read_required = check
    .get("read_required")
    .and_then(Value::as_bool)
    .ok_or_else(|| CliExit::error("the thread-reply check lacks a boolean read_required field"))?;
  if read_required {
    let turn_text = check.get(TURN_TEXT_FIELD).and_then(Value::as_str).ok_or_else(|| {
      CliExit::error(format!("the thread-reply check lacks a {TURN_TEXT_FIELD} string"))
    })?;
    let target = check
      .get("target")
      .and_then(Value::as_str)
      .ok_or_else(|| CliExit::error("the thread-reply check lacks a target string"))?;
    match read(submission.text, turn_text) {
      Reading::Verdict { backend, answer, findings } => {
        if !findings.is_empty() {
          let record = check_record(
            submission.session_id,
            submission.text,
            &backend,
            &findings,
            Some(&answer),
            target,
          );
          post(COLD_READ_CHECK_PATH, record)?;
          for finding in &findings {
            println!("FAIL: {finding}");
          }
          return Err(CliExit::contract(json!({"error": "thread reply held"}), HELD_EXIT_CODE));
        }
      }
      Reading::NoVerdict(reason) => {
        let record = check_record(
          submission.session_id,
          submission.text,
          UNANSWERED_READ_BACKEND,
          &[unanswered_finding(&reason)],
          None,
          target,
        );
        post(COLD_READ_CHECK_PATH, record)?;
        return Err(CliExit::error(format!(
          "The cold read of this reply {reason}. This submission counts as a round; nothing was posted."
        )));
      }
    }
  }
  post(
    submission.post_endpoint,
    reply_payload(submission.session_id, submission.text, submission.post_extra),
  )
}

/// The record one read's submission posts to the cold-read check: the reply text and thread target the read judged,
/// the backend that answered or `none` when no verdict came, its findings, and its answer when a reader gave one.
fn check_record(
  session_id: &str,
  text: &str,
  backend: &str,
  findings: &[String],
  answer: Option<&str>,
  target: &str,
) -> Value {
  let mut record = json!({
    (SESSION_ID): session_id,
    "name": cold_read::THREAD_REPLY,
    "text": text,
    "backend": backend,
    "findings": findings,
    "target": target,
  });
  if let Some(answer) = answer {
    record["answer"] = json!(answer);
  }
  record
}

fn reply_payload(session_id: &str, text: &str, extra: Option<&Map<String, Value>>) -> Value {
  let mut payload =
    Map::from_iter([(SESSION_ID.to_string(), json!(session_id)), (TEXT.to_string(), json!(text))]);
  if let Some(extra) = extra {
    payload.extend(extra.clone());
  }
  Value::Object(payload)
}

/// The model read of `text` against the turn record the check returned: a verdict with its findings, or the reason
/// that no verdict came.
fn read_reply(host: &LazyHost, text: &str, turn_text: &str) -> Reading {
  read_verdict(host, text, turn_text)
    .unwrap_or_else(|error| Reading::NoVerdict(no_verdict_reason(&error)))
}

/// The model read's verdict: the answering backend, its answer and the parsed findings. A probe whose members all
/// failed gives no verdict with its attempts named.
fn read_verdict(host: &LazyHost, text: &str, turn_text: &str) -> anyhow::Result<Reading> {
  let host = host.get()?;
  let (system, questions) = cold_read::row(cold_read::THREAD_REPLY)
    .expect("the thread reply row is registered")
    .prompt_pair(&host.repo_root)?;
  let prompt = cold_read::reply_probe_input(text, turn_text, &questions);
  let probe = read_probe(host, CallClass::ColdRead, &prompt, &system, cold_read::reply_findings)?;
  let Some(backend) = probe.backend_id else {
    return Ok(Reading::NoVerdict(format!(
      "could not start a reader; attempts: {}",
      attempts_text(&probe.attempts)
    )));
  };
  let answer =
    probe.answer.expect("a successful thread-reply probe has the answering backend's response");
  let findings = cold_read::reply_findings(&answer)?;
  Ok(Reading::Verdict { backend, answer, findings })
}

#[cfg(test)]
#[path = "thread_reply_cli_tests.rs"]
mod tests;
