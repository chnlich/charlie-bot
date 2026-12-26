//! The model read of a web reply, run by the `web reply` verb when the server asks for one. The probe input is the
//! reply text and the turn record that the server answered with. A read ends either in a verdict, with its findings, or
//! in the reason that no verdict came; the verb records both as a round.

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::CallClass;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_probe::{attempts_text, no_verdict_reason, read_probe};
use charliebot_tasks::session_turn::TURN_TEXT_FIELD;
use serde_json::Value;

/// What the model read of a reply gave: the findings of an answering reader with its backend and answer, or the reason
/// that no reader gave a verdict.
pub(crate) enum ReplyRead {
  Verdict { backend: String, answer: String, findings: Vec<String> },
  NoVerdict(String),
}

/// The model read of `text` against the turn that the unread answer describes. Every failure before a verdict (the
/// reader's set-up, its reads, or no backend answering) is a read with no verdict, and its reason is the error. A
/// missing turn record in the unread answer is an error of the call.
pub(crate) fn read_reply(
  lazy_host: &LazyHost,
  text: &str,
  unread: &Value,
) -> Result<ReplyRead, CliExit> {
  let turn_text = unread.get(TURN_TEXT_FIELD).and_then(Value::as_str).ok_or_else(|| {
    CliExit::error(format!("the reply-unread response lacks a {TURN_TEXT_FIELD} string"))
  })?;
  match read_verdict(lazy_host, text, turn_text) {
    Ok(read) => Ok(read),
    Err(error) => Ok(ReplyRead::NoVerdict(no_verdict_reason(&error))),
  }
}

fn read_verdict(lazy_host: &LazyHost, text: &str, turn_text: &str) -> anyhow::Result<ReplyRead> {
  let host = lazy_host.get()?;
  let (system_prompt, questions) = cold_read::row(cold_read::REPLY)
    .expect("the reply row is registered")
    .prompt_pair(&host.repo_root)?;
  let probe_prompt = cold_read::reply_probe_input(text, turn_text, &questions);
  let probe = read_probe(
    host,
    CallClass::ColdRead,
    &probe_prompt,
    &system_prompt,
    cold_read::reply_findings,
  )?;
  let Some(backend) = probe.backend_id else {
    return Ok(ReplyRead::NoVerdict(format!(
      "could not start a reader; attempts: {}",
      attempts_text(&probe.attempts)
    )));
  };
  let answer = probe.answer.expect("a successful reply probe has the answering backend's response");
  let findings = cold_read::reply_findings(&answer)?;
  Ok(ReplyRead::Verdict { backend, answer, findings })
}
