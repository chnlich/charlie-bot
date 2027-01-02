//! The shared preflight, cold read and post path for command-side thread replies.

use std::io::Write;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::channel_verb::ReplyArgs;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE, charliebot_home_or_exit};
use charliebot_cli_common::fields::{SESSION_ID, TEXT};
use charliebot_cli_common::{files, json_out, resolve};
use charliebot_core::config::CallClass;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_probe::{
  FindingsRead, attempts_text, check_body, no_verdict_reason, read_probe,
};
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use charliebot_tasks::reply_deadline;
use charliebot_tasks::session_turn::TURN_TEXT_FIELD;
use serde_json::{Value, json};

use crate::listener::reply_language;

/// The `reply` verb of a chat channel. The field `place` names the thread or group that the reply goes to, for the check
/// and for the post; the field `post_only` goes to the post alone.
pub(crate) fn post_reply(
  host: &LazyHost,
  check_endpoint: &str,
  post_endpoint: &str,
  reply: &ReplyArgs,
  place: Option<(&str, &str)>,
  post_only: Option<(&str, Value)>,
) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(reply.session.as_deref())?;
  let text = files::read_reply_text(&reply.file)?;
  let mut check = json!({(SESSION_ID): session_id, (TEXT): text});
  if let Some((field, value)) = place {
    check[field] = json!(value);
  }
  let mut posted = check.clone();
  if let Some((field, value)) = post_only {
    posted[field] = value;
  }
  if let Some(reason) = &reply.keep_language {
    posted["keep_language"] = json!(reason);
  }
  let readback = run_reply(
    &session_id,
    &text,
    (check_endpoint, check),
    (post_endpoint, posted),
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

/// Sends the check request, reads the reply when the answer asks for it, and sends the post request. A read with
/// findings or without a verdict is recorded and posts nothing.
fn run_reply(
  session_id: &str,
  text: &str,
  check: (&str, Value),
  reply: (&str, Value),
  mut post: impl FnMut(&str, Value) -> Result<Value, CliExit>,
  read: impl FnOnce(&str, &str) -> Result<FindingsRead, String>,
) -> Result<Value, CliExit> {
  let check = post(check.0, check.1)?;
  if check["posted"] == true {
    return Ok(check);
  }
  let read_required = check["read_required"]
    .as_bool()
    .ok_or_else(|| CliExit::error("the thread-reply check lacks a boolean read_required field"))?;
  if read_required {
    let string = |field: &str| {
      let missing = || CliExit::error(format!("the thread-reply check lacks a {field} string"));
      check[field].as_str().ok_or_else(missing)
    };
    let (turn_text, target) = (string(TURN_TEXT_FIELD)?, string("target")?);
    let read = read(text, turn_text);
    if !read.as_ref().is_ok_and(|read| read.findings.is_empty()) {
      let mut record = check_body(session_id, cold_read::THREAD_REPLY, target, &read);
      record[TEXT] = json!(text);
      post(COLD_READ_CHECK_PATH, record)?;
      let read = read.map_err(|reason| {
        CliExit::error(format!(
          "The cold read of this reply {reason}. This submission counts as a round; nothing was posted."
        ))
      })?;
      for finding in &read.findings {
        println!("FAIL: {finding}");
      }
      return Err(CliExit::contract(json!({"error": "thread reply held"}), HELD_EXIT_CODE));
    }
  }
  // The reply-language hold exits like the cold-read hold: the agent revises and submits again.
  match post(reply.0, reply.1) {
    Err(exit) if is_language_hold(&exit) => Err(CliExit::contract(exit.body, HELD_EXIT_CODE)),
    result => result,
  }
}

/// Whether a rejected reply post is the reply-language hold: the server's structured detail names it.
fn is_language_hold(exit: &CliExit) -> bool {
  exit.body["error"]["error"].as_str() == Some(reply_language::WRONG_LANGUAGE)
}

/// The model read of `text` against the turn record the check returned, or the reason that no verdict came.
fn read_reply(host: &LazyHost, text: &str, turn_text: &str) -> Result<FindingsRead, String> {
  let probe = host.get().and_then(|host| {
    let (system, questions) = cold_read::row(cold_read::THREAD_REPLY)
      .expect("the thread reply row is registered")
      .prompt_pair(&host.repo_root)?;
    let prompt = cold_read::reply_probe_input(text, turn_text, &questions);
    read_probe(host, CallClass::ColdRead, &prompt, &system, cold_read::reply_findings)
  });
  let probe = probe.map_err(|error| no_verdict_reason(&error))?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    let attempts = attempts_text(&probe.attempts);
    return Err(format!("could not start a reader; attempts: {attempts}"));
  };
  let findings = cold_read::reply_findings(&answer).expect("the probe accepted this answer");
  Ok(FindingsRead { backend, answer, findings })
}

#[cfg(test)]
#[path = "thread_reply_cli_tests.rs"]
mod tests;
