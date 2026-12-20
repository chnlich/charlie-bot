//! The shared preflight, cold read and post path for command-side thread replies.

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::{SESSION_ID, TEXT};
use charliebot_cli_common::{files, json_out, resolve};
use charliebot_core::config::CallClass;
use charliebot_tasks::cold_read_answer::parse_questions;
use charliebot_tasks::cold_read_probe::read_probe;
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use serde_json::{Map, Value, json};

use charliebot_tasks::cold_read;

/// One answered cold read, or a read that did not give a verdict.
struct Reading {
  backend: String,
  answer: Option<String>,
  findings: Vec<String>,
}

struct ReplySubmission<'a> {
  check_endpoint: &'a str,
  post_endpoint: &'a str,
  session_id: &'a str,
  text: &'a str,
  check_extra: Option<&'a Map<String, Value>>,
  post_extra: Option<&'a Map<String, Value>>,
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
    let turn_text = check
      .get("turn_text")
      .and_then(Value::as_str)
      .ok_or_else(|| CliExit::error("the thread-reply check lacks a turn_text string"))?;
    let target = check
      .get("target")
      .and_then(Value::as_str)
      .ok_or_else(|| CliExit::error("the thread-reply check lacks a target string"))?;
    let reading = read(submission.text, turn_text);
    if !reading.findings.is_empty() {
      let record = json!({
        (SESSION_ID): submission.session_id,
        "name": cold_read::THREAD_REPLY,
        "text": submission.text,
        "backend": reading.backend,
        "findings": reading.findings.clone(),
        "answer": reading.answer.clone(),
        "target": target,
      });
      post(COLD_READ_CHECK_PATH, record)?;
      for finding in &reading.findings {
        println!("FAIL: {finding}");
      }
      return Err(CliExit::contract(json!({"error": "thread reply held"}), 3));
    }
  }
  post(
    submission.post_endpoint,
    reply_payload(submission.session_id, submission.text, submission.post_extra),
  )
}

fn reply_payload(session_id: &str, text: &str, extra: Option<&Map<String, Value>>) -> Value {
  let mut payload =
    Map::from_iter([(SESSION_ID.to_string(), json!(session_id)), (TEXT.to_string(), json!(text))]);
  if let Some(extra) = extra {
    payload.extend(extra.clone());
  }
  Value::Object(payload)
}

fn read_reply(host: &LazyHost, text: &str, turn_text: &str) -> Reading {
  let probe = (|| -> anyhow::Result<_> {
    let host = host.get()?;
    let (system, questions) = cold_read::row(cold_read::THREAD_REPLY)
      .expect("the thread reply row is registered")
      .prompt_pair(&host.repo_root)?;
    let prompt = cold_read::thread_reply_probe_input(text, turn_text, &questions);
    read_probe(host, CallClass::ColdRead, &prompt, &system, |answer| {
      parse_questions(answer, 2).map(|_| ())
    })
  })();
  match probe {
    Ok(probe) => match (probe.backend_id, probe.answer) {
      (Some(backend), Some(answer)) => match parse_questions(&answer, 2) {
        Ok(readings) => Reading {
          backend,
          answer: Some(answer),
          findings: readings.into_iter().flatten().collect(),
        },
        Err(_) => no_verdict(),
      },
      _ => no_verdict(),
    },
    Err(_) => no_verdict(),
  }
}

fn no_verdict() -> Reading {
  tracing::warn!(event = "thread_reply_cold_read_no_verdict");
  Reading {
    backend: "none".to_string(),
    answer: None,
    findings: vec!["The cold read gave no verdict.".to_string()],
  }
}

#[cfg(test)]
#[path = "thread_reply_cli_tests.rs"]
mod tests;
