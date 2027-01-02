//! The model reads of one `charliebot web status set`, in two branches that run at the same time: the Now read, and the
//! later reads (each unread item, then the kept items and the Remaining list).
//!
//! A branch neither ends the process nor prints its answers: it returns its failure, and `status set` prints after both
//! have ended. So each answered read is recorded and shown whatever happened to the other branch. A failed branch gives
//! no hold line.

use std::thread;

use charliebot_agents::cli_host::CliHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::files;
use charliebot_cli_common::json_out;
use charliebot_cli_common::response::field;
use charliebot_compat::file_urls;
use charliebot_core::config::CallClass;
use charliebot_core::event_types;
use charliebot_core::text_repr;
use charliebot_tasks::cold_read_probe::{block_on, read_probe};
use charliebot_tasks::session_turn::TURN_TEXT_FIELD;
use charliebot_tasks::{cold_read, cold_read_boundaries, cold_read_shorthand, reader_vocabulary};
use serde_json::{Value, json};

use crate::ask_rounds;
use crate::cli_requests::ColdReadCheck;
use crate::cold_read_record;
use crate::draft_card_read;
use crate::now_rounds::{self, NowCheck, NowOutcome};
use crate::remaining_rounds;
use crate::route_paths::{COLD_READ_CHECK_PATH, STATUS_PATH};
use crate::status_record::WAITING_FIELD;

/// Why a branch gave no verdict.
pub(crate) enum ReadFailure {
  /// No backend answered a read: the failed attempts as (backend, error), and the line for a read with no attempt.
  Unanswered { attempts: Vec<(String, String)>, no_backend: &'static str },
  /// Any other error, such as a refused record or an unreadable answer.
  Error(CliExit),
}

impl From<CliExit> for ReadFailure {
  fn from(error: CliExit) -> ReadFailure {
    ReadFailure::Error(error)
  }
}

/// What the later reads got: each answer block in read order, and the hold lines.
#[derive(Default)]
pub(crate) struct LaterAnswers {
  pub(crate) answers: Vec<String>,
  pub(crate) ask_holds: Vec<String>,
  pub(crate) remaining_holds: Vec<String>,
}

/// Both branches' results. `failures` holds the Now branch's failure before the later branch's.
pub(crate) struct Reads {
  pub(crate) now_check: NowCheck,
  pub(crate) later: LaterAnswers,
  pub(crate) failures: Vec<ReadFailure>,
}

/// Runs both branches and waits for both. A branch with nothing to read returns at once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
  host: &CliHost,
  session_id: &str,
  text: &str,
  now: Option<&str>,
  unread_result: &Value,
  unread: &[Value],
  settle: &[Value],
  remaining: Option<&[Value]>,
) -> Reads {
  let mut later = LaterAnswers::default();
  let (now_result, later_result) = thread::scope(|scope| {
    let now_branch = scope.spawn(|| read_now(host, session_id, now, unread_result));
    let later_branch = scope.spawn(|| {
      read_later(host, session_id, text, unread_result, unread, settle, remaining, &mut later)
    });
    // A panic becomes that branch's failure, so the other branch's answers still print.
    (
      now_branch.join().unwrap_or_else(|_| Err(panicked())),
      later_branch.join().unwrap_or_else(|_| Err(panicked())),
    )
  });
  let mut failures = Vec::new();
  let now_check = now_result.unwrap_or_else(|failure| {
    failures.push(failure);
    NowCheck::default()
  });
  if let Err(failure) = later_result {
    failures.push(failure);
    later.ask_holds.clear();
    later.remaining_holds.clear();
  }
  Reads { now_check, later, failures }
}

fn panicked() -> ReadFailure {
  CliExit::error("a status read panicked").into()
}

/// Prints every failure to stderr. Returns the exit of a last failure that carries its own, and otherwise exits 1.
pub(crate) fn report(failures: Vec<ReadFailure>) -> CliExit {
  let mut failures = failures.into_iter().peekable();
  while let Some(failure) = failures.next() {
    match failure {
      ReadFailure::Unanswered { attempts, no_backend } => {
        for (backend, error) in &attempts {
          eprintln!("attempt {backend} failed: {error}");
        }
        if attempts.is_empty() {
          eprintln!("{no_backend}");
        }
      }
      ReadFailure::Error(error) if failures.peek().is_none() => return error,
      ReadFailure::Error(error) => eprint!("{}", json_out::render(&error.body, None)),
    }
  }
  std::process::exit(1);
}

fn read_now(
  host: &CliHost,
  session_id: &str,
  now: Option<&str>,
  unread_result: &Value,
) -> Result<NowCheck, ReadFailure> {
  let Some(now) = now else { return Ok(NowCheck::default()) };
  match now_rounds::check_now(host, session_id, now, unread_result)? {
    NowOutcome::Checked(check) => Ok(check),
    NowOutcome::Unanswered(attempts) => Err(ReadFailure::Unanswered {
      attempts,
      no_backend: "No light backend was available for the Now line.",
    }),
  }
}

#[allow(clippy::too_many_arguments)]
fn read_later(
  host: &CliHost,
  session_id: &str,
  text: &str,
  unread_result: &Value,
  unread: &[Value],
  settle: &[Value],
  remaining: Option<&[Value]>,
  got: &mut LaterAnswers,
) -> Result<(), ReadFailure> {
  let previous_remaining =
    unread_result.get("previous_remaining").and_then(Value::as_array).cloned();
  let turn_text = unread_result.get(TURN_TEXT_FIELD).and_then(Value::as_str).unwrap_or_default();
  let goal = unread_result.get("goal").and_then(Value::as_str);
  if !unread.is_empty() {
    let (system_prompt, questions) = cold_read::row(cold_read::ASK)
      .expect("the ask row is registered")
      .prompt_pair(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let boundaries = cold_read_boundaries::action_boundaries_block(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let vocabulary = reader_vocabulary::load(
      &host.repo_root,
      host.cfg.ui.user_name.as_deref(),
      &host.cfg.ui.known_terms,
    )
    .map_err(CliExit::error_chain)?;
    for item in unread {
      let link = item.get("link").and_then(Value::as_str);
      let linked_page = match file_urls::host_file(link).map_err(CliExit::error)? {
        None => None,
        Some(path) => Some(draft_card_read::with_messages(&files::read_text_mode(&path)?)?),
      };
      let rule = cold_read_shorthand::item_rule(host, item).map_err(CliExit::error_chain)?;
      let probe_prompt = cold_read::ask_probe_input(
        item,
        linked_page.as_deref(),
        &vocabulary.opening_block,
        &rule,
        &boundaries,
        &questions,
      )
      .map_err(CliExit::error_chain)?;
      let codes_capped = unread_result
        .get("codes_capped_links")
        .and_then(Value::as_array)
        .is_some_and(|links| links.contains(item.get("link").unwrap_or(&Value::Null)));
      let probe = read_probe(host, CallClass::ColdRead, &probe_prompt, &system_prompt, |answer| {
        ask_rounds::holds(item, answer, &vocabulary.known_terms, codes_capped)
      })
      .map_err(CliExit::error_chain)?;
      let Some(backend) = probe.backend_id else {
        return Err(ReadFailure::Unanswered {
          attempts: probe.attempts,
          no_backend: "No light backend was available for this item.",
        });
      };
      let answer =
        probe.answer.expect("a successful ask probe has the answering backend's response");
      got.ask_holds.extend(
        ask_rounds::holds(item, &answer, &vocabulary.known_terms, codes_capped)
          .map_err(CliExit::error_chain)?,
      );
      let check = ColdReadCheck {
        session_id,
        name: cold_read::ASK,
        text: None,
        item: Some(item),
        backend: &backend,
        findings: None,
        answer: Some(&answer),
      };
      client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
      got.answers.push(format!(
        "Waiting on you: {}\nBackend: {backend}\n{answer}\n",
        text_repr::value_str(field(item, "text")?)
      ));
    }
  }

  if !settle.is_empty() {
    let (system_prompt, questions) = cold_read::row(cold_read::SETTLE)
      .expect("the settle row is registered")
      .prompt_pair(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let settle_items = Value::Array(settle.to_vec());
    let probe_prompt = match remaining {
      Some(remaining_list) => {
        let (_, remaining_questions) = cold_read::row(cold_read::REMAINING)
          .expect("the remaining row is registered")
          .prompt_pair(&host.repo_root)
          .map_err(CliExit::error_chain)?;
        cold_read::settle_probe_input_with_remaining(
          &settle_items,
          turn_text,
          &json!(remaining_list),
          previous_remaining.as_ref().map(|previous| json!(previous)).as_ref(),
          &remaining_read_waiting(text, session_id)?,
          &questions,
          &remaining_questions,
          goal,
        )
      }
      None => cold_read::settle_probe_input(&settle_items, turn_text, &questions),
    };
    // The read that also covers the Remaining list is one call. It contains the settle check, so it runs on that
    // check's class.
    let probe = match remaining {
      Some(_) => remaining_rounds::read_remaining_probe(
        host,
        CallClass::ColdRead,
        &probe_prompt,
        &system_prompt,
      ),
      None => {
        block_on(cold_read::run_probe(host, CallClass::ColdRead, &probe_prompt, &system_prompt))
      }
    }
    .map_err(CliExit::error_chain)?;
    let Some(backend) = probe.backend_id else {
      return Err(ReadFailure::Unanswered {
        attempts: probe.attempts,
        no_backend: "No light backend was available for the kept items.",
      });
    };
    let answer =
      probe.answer.expect("a successful settle probe has the answering backend's response");
    for item in settle {
      let check = ColdReadCheck {
        session_id,
        name: cold_read::SETTLE,
        text: None,
        item: Some(item),
        backend: &backend,
        findings: None,
        answer: Some(&answer),
      };
      client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
    }
    if let Some(remaining_list) = remaining {
      got.remaining_holds =
        post_remaining_check(session_id, &backend, &answer, remaining_list, &previous_remaining)?;
    }
    if remaining.is_some() {
      got
        .answers
        .push(format!("Kept Waiting on you and Remaining:\nBackend: {backend}\n{answer}\n"));
    } else {
      got.answers.push(format!("Kept Waiting on you:\nBackend: {backend}\n{answer}\n"));
    }
  } else if let Some(remaining_list) = remaining {
    let (system_prompt, questions) = cold_read::row(cold_read::REMAINING)
      .expect("the remaining row is registered")
      .prompt_pair(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let probe_prompt = cold_read::remaining_probe_input(
      &json!(remaining_list),
      previous_remaining.as_ref().map(|previous| json!(previous)).as_ref(),
      &remaining_read_waiting(text, session_id)?,
      turn_text,
      &questions,
      goal,
    );
    let probe =
      remaining_rounds::read_remaining_probe(host, CallClass::Probe, &probe_prompt, &system_prompt)
        .map_err(CliExit::error_chain)?;
    let Some(backend) = probe.backend_id else {
      return Err(ReadFailure::Unanswered {
        attempts: probe.attempts,
        no_backend: "No light backend was available for the Remaining list.",
      });
    };
    let answer =
      probe.answer.expect("a successful remaining probe has the answering backend's response");
    got.remaining_holds =
      post_remaining_check(session_id, &backend, &answer, remaining_list, &previous_remaining)?;
    got.answers.push(format!("Remaining:\nBackend: {backend}\n{answer}\n"));
  }
  Ok(())
}

/// Records the Remaining cold read through `/api/internal/web/cold-read-check`. The `text` it sends names the lists
/// the probe read, so the stored record shows what the answer judged. Returns the hold lines the server answers with,
/// which are the lines of the findings it recorded.
fn post_remaining_check(
  session_id: &str,
  backend: &str,
  answer: &str,
  remaining: &[Value],
  previous: &Option<Vec<Value>>,
) -> Result<Vec<String>, CliExit> {
  let text = cold_read_record::remaining_read_text(remaining, previous.as_deref());
  let check = ColdReadCheck {
    session_id,
    name: cold_read::REMAINING,
    text: Some(&text),
    item: None,
    backend,
    findings: None,
    answer: Some(answer),
  };
  let mut recorded: Value = client::post_typed(COLD_READ_CHECK_PATH, &check, None, &[])?;
  serde_json::from_value(recorded[remaining_rounds::HOLDS_FIELD].take()).map_err(|error| {
    CliExit::error_chain(anyhow::anyhow!(
      "the server's answer to the Remaining read carries no hold lines: {error}"
    ))
  })
}

/// The Waiting on you items a Remaining read judges: the set file's `waiting` when the file names one, else the stored
/// status's list.
fn remaining_read_waiting(text: &str, session_id: &str) -> Result<Value, CliExit> {
  let set: Value = serde_json::from_str(text).map_err(|error| CliExit::error(error.to_string()))?;
  let stored = status_read(session_id)?;
  waiting_for_read(&set, field(&stored, event_types::WEB_STATUS)?)
}

/// The status response the `show` and `set` verbs read.
pub(crate) fn status_read(session_id: &str) -> Result<Value, CliExit> {
  client::get(STATUS_PATH, Some(vec![("session_id".to_string(), session_id.to_string())]))
}

/// The waiting items for a Remaining read, given the set file and the stored status (`null` when none is stored). The
/// set file's `waiting` takes precedence when it names a list, as `unread_waiting` applies it. A `null` names no list,
/// so the stored list applies.
pub(crate) fn waiting_for_read(set: &Value, stored: &Value) -> Result<Value, CliExit> {
  if let Some(waiting) = set.get(WAITING_FIELD).filter(|waiting| !waiting.is_null()) {
    return Ok(waiting.clone());
  }
  if stored.is_null() {
    return Ok(json!([]));
  }
  Ok(field(stored, WAITING_FIELD)?.clone())
}
