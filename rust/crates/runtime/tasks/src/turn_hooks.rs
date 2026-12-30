//! The turn-end checks: the mechanical checks a turn passes before its `master_done` is written.
//!
//! The list is `hooks/turn_end.json` in the served repo: an array of check names. Each name runs in process on the
//! applicable contribution that answers it (`TurnContribution::run_turn_end_check`), from the shared `TurnInput`. A
//! session can have several applicable contributions, and each answers only the names it lists. A name that several
//! answer (each chat platform of a session answers `thread-reply`) runs on each, and their outcomes merge into the
//! name's one result. A check passes, passes with a notice, blocks with a reason, or fails with a reason. A check that returns an error, or runs past
//! `ENTRY_TIMEOUT`, is an `error`: it is shown, and the turn ends without continuing. A failed check refuses the run: its
//! reason is shown, and the run fails with it. A name that no applicable contribution answers passes: a list shared by
//! the manager and worker sessions names checks that only one of them serves.
//!
//! A checkpoint runs every name in list order and writes one `turn_hooks` event with all the results. Each block's
//! reason is shown in the session, and the same conversation continues with the reasons, at most `MAX_CONTINUATIONS`
//! times. Every step is derived from the session's event log, so a restart resumes the step a crash interrupted.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::RepoRoot;
use charliebot_core::event_types::{
  AGENT_MESSAGE, CHILD_REPORT, CHILD_SESSION_ID, INPUT_EVENT_ID, STATUS_CHECKS, TURN_HOOKS,
  TURN_HOOKS_ID, WEB_REPLY_NOTICE, WEB_STATUS,
};
use charliebot_core::text_repr::field_text;
use charliebot_services::FeatureContext;
use charliebot_services::colleague_gate;
use charliebot_services::thread_origin::platform_of;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_store::CompactValue;
use charliebot_store::MessageProvenance;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::reply_order::Receipt;
use serde_json::{Map, Value, json};

use crate::completion::TaskCompletion;
use crate::session_turn::RECEIVED_AT_FIELD;
use crate::turn_handbacks::HANDED_BACK_TO;

/// The file that holds the turn-end check list, relative to the served repo.
pub const HOOKS_FILE: &str = "hooks/turn_end.json";
/// The blocks that continue one turn. The block after them ends the turn with its reason shown.
pub const MAX_CONTINUATIONS: usize = 8;
/// The time limit of one check.
pub const ENTRY_TIMEOUT: Duration = Duration::from_secs(30);

/// One check's outcome after it answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
  Pass { notice: Option<String> },
  Block { reason: String },
  Fail { reason: String },
  Error { message: String },
}

/// One check's name, outcome and the time it ran, in milliseconds.
#[derive(Clone, Debug)]
pub struct Ran {
  pub name: String,
  pub outcome: Outcome,
  pub duration_ms: u64,
}

/// The applicable contributions that answer the turn-end check `name`.
fn answerers<'a>(
  contributions: &'a [Arc<dyn TurnContribution>],
  name: &'a str,
) -> impl Iterator<Item = &'a Arc<dyn TurnContribution>> {
  contributions
    .iter()
    .filter(move |contribution| contribution.turn_end_check_names().contains(&name))
}

/// The one outcome of a name that several contributions answered: an error, else a failure, else a block with every
/// blocking reason, else a notice, else a pass.
fn merged(first: Outcome, second: Outcome) -> Outcome {
  fn rank(outcome: &Outcome) -> u8 {
    match outcome {
      Outcome::Pass { notice: None } => 0,
      Outcome::Pass { notice: Some(_) } => 1,
      Outcome::Block { .. } => 2,
      Outcome::Fail { .. } => 3,
      Outcome::Error { .. } => 4,
    }
  }
  match (first, second) {
    (Outcome::Block { reason: first }, Outcome::Block { reason: second }) => {
      Outcome::Block { reason: format!("{first}\n\n{second}") }
    }
    (first, second) if rank(&second) > rank(&first) => second,
    (first, _) => first,
  }
}

/// Runs every name of the list in order against `input`. Each name runs, in process and within `timeout`, on each
/// applicable contribution that answers it. A name no applicable contribution answers passes.
pub async fn run_checks(
  names: &[String],
  contributions: &[Arc<dyn TurnContribution>],
  features: &Arc<FeatureContext>,
  input: &TurnInput,
  timeout: Duration,
) -> Vec<Ran> {
  let mut ran = Vec::with_capacity(names.len());
  for name in names {
    let started = Instant::now();
    let mut outcome = Outcome::Pass { notice: None };
    for contribution in answerers(contributions, name) {
      let answered = run_check(contribution.as_ref(), name, features, input, timeout).await;
      outcome = merged(outcome, answered);
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    ran.push(Ran { name: name.clone(), outcome, duration_ms });
  }
  ran
}

async fn run_check(
  contribution: &dyn TurnContribution,
  name: &str,
  features: &Arc<FeatureContext>,
  input: &TurnInput,
  timeout: Duration,
) -> Outcome {
  match tokio::time::timeout(timeout, contribution.run_turn_end_check(name, features, input)).await
  {
    Ok(Ok(CheckResult::Pass)) => Outcome::Pass { notice: None },
    Ok(Ok(CheckResult::Notice(message))) => Outcome::Pass { notice: Some(message) },
    Ok(Ok(CheckResult::Block(reason))) => Outcome::Block { reason },
    Ok(Ok(CheckResult::Fail(reason))) => Outcome::Fail { reason },
    Ok(Err(error)) => Outcome::Error { message: format!("{error:#}") },
    Err(_) => Outcome::Error { message: format!("timed out after {} s", timeout.as_secs()) },
  }
}

/// The turn-end check list of the served repo: the names of the checks, in the order they run. A missing or malformed
/// list fails the checkpoint.
pub fn load_check_names(repo: &RepoRoot) -> anyhow::Result<Vec<String>> {
  let path = repo.path().join(HOOKS_FILE);
  let text = std::fs::read_to_string(&path)
    .with_context(|| format!("read the turn-end check list {}", path.display()))?;
  serde_json::from_str(&text)
    .with_context(|| format!("parse the turn-end check list {}", path.display()))
}

/// Whether a run end belongs to an existing failure or quota handoff instead of the normal turn-end checkpoint.
pub(crate) fn skips_checkpoint(finish_extras: &Map<String, Value>) -> bool {
  finish_extras.contains_key(crate::master_run::FINISH_FAILURE_REASON)
    || finish_extras.contains_key(crate::master_run::FINISH_QUOTA_EXHAUSTED)
}

/// The checkpoint's answer: the turn ends, or it continues the same conversation with this prompt.
#[derive(Debug, PartialEq, Eq)]
pub enum Checkpoint {
  Finish,
  Continue(String),
}

/// The session's log as the checkpoint reads it.
struct SessionLog {
  /// The current turn (`session_turn::split_turn`).
  turn: Vec<Value>,
  /// The payload of the session's latest stored status, or null.
  status: Value,
  /// The time of the newest status set or confirm before the turn (`session_turn::status_checked_before_turn`).
  status_checked_at: Option<String>,
}

fn read_log(features: &FeatureContext, session_id: &str) -> anyhow::Result<SessionLog> {
  let loaded = features.store.load_chat_events_shared_sync(session_id)?;
  let status = loaded
    .iter()
    .rev()
    .find(|event| event.get("type").and_then(CompactValue::as_str) == Some(WEB_STATUS))
    .and_then(|event| event.get(WEB_STATUS))
    .map_or(Value::Null, CompactValue::to_value);
  let turn = crate::session_turn::split_turn(features, session_id, loaded.as_slice())?;
  let status_checked_at = crate::session_turn::status_checked_before_turn(loaded.as_slice());
  Ok(SessionLog { turn, status, status_checked_at })
}

/// The session's `status_checks` field: the value it stores, or on for a session that stores none.
fn status_checks_of(meta: &SessionMetadata) -> anyhow::Result<bool> {
  match meta.extra(STATUS_CHECKS) {
    None => Ok(true),
    Some(value) => {
      value.as_bool().with_context(|| format!("{STATUS_CHECKS} must be true or false"))
    }
  }
}

/// The turn input's status as the session's readers see it: the payload of its latest `web_status` event, with a
/// session a chat thread opened's Waiting on you items counted as none, as the stored record's decode counts them.
fn turn_status(meta: &SessionMetadata, status: &Value) -> Value {
  let mut status = status.clone();
  if platform_of(meta).is_some()
    && let Some(items) = status.get_mut("waiting").and_then(Value::as_array_mut)
  {
    items.clear();
  }
  status
}

/// The index of the turn's last input that the running run received: the last event with a `received_at` stamp.
pub use crate::session_turn::last_received_index;

/// The provenance fragment of the turn's last received input when that input is a child report, else `None`. The
/// dispatcher answers it as the prompt builder does, so the reminder quotes the report as the prompt renders it.
async fn last_input_provenance(
  completion: &TaskCompletion,
  turn: &[Value],
) -> anyhow::Result<Option<String>> {
  let Some(index) = last_received_index(turn) else { return Ok(None) };
  let input = &turn[index];
  if input["type"] != CHILD_REPORT {
    return Ok(None);
  }
  let child_id = field_text(input.get(CHILD_SESSION_ID));
  Ok(completion.dispatcher()?.child_report_provenance(&child_id).await?)
}

/// The turn's received inputs, each with the moment the running run received it, from the `received_at` stamps.
pub fn received_receipts(turn: &[Value]) -> anyhow::Result<Vec<Receipt>> {
  let mut receipts = Vec::new();
  for event in turn {
    let Some(received_at) = event[RECEIVED_AT_FIELD].as_str() else { continue };
    let at = UtcDateTime::parse(received_at)
      .with_context(|| format!("parse received_at {received_at}"))?;
    let input_event_id = event["id"].as_str().unwrap_or_default().to_string();
    receipts.push(Receipt { input_event_id, run_id: String::new(), at });
  }
  Ok(receipts)
}

/// Whether `event` is a `turn_hooks` record with at least one block.
fn is_block_record(event: &Value) -> bool {
  event["type"] == TURN_HOOKS
    && event["results"]
      .as_array()
      .is_some_and(|results| results.iter().any(|result| result["result"] == "block"))
}

/// Whether `event` shows the reason of the `turn_hooks` record `record_id`.
fn shows_reason_of(event: &Value, record_id: &str) -> bool {
  event["type"] == AGENT_MESSAGE && event[TURN_HOOKS_ID].as_str() == Some(record_id)
}

/// The turn's block that its continuation has not yet answered: the last block record with no event after it except
/// the display of its own reason. A block record with a later event, even a later `turn_hooks` record, has run its
/// continuation.
fn pending_block(turn: &[Value]) -> Option<usize> {
  let index = turn.iter().rposition(is_block_record)?;
  let record_id = turn[index]["id"].as_str()?;
  let continued = turn[index + 1..].iter().any(|event| !shows_reason_of(event, record_id));
  (!continued).then_some(index)
}

/// How many blocks of run `run_id` continued its turn: the block records that name the run in `HANDED_BACK_TO`. The cap
/// counts these, so a run's handbacks are its own, also in a session whose log has no `master_done` between its runs.
fn continued_blocks(turn: &[Value], run_id: &str) -> usize {
  turn
    .iter()
    .filter(|event| is_block_record(event) && event[HANDED_BACK_TO].as_str() == Some(run_id))
    .count()
}

/// The continuation prompt for a block record: each blocked entry's reason, opened by its name.
fn continuation_prompt(record: &Value) -> String {
  record["results"]
    .as_array()
    .into_iter()
    .flatten()
    .filter(|result| result["result"] == "block")
    .map(|result| {
      format!(
        "{}: {}",
        result["name"].as_str().unwrap_or_default(),
        result["reason"].as_str().unwrap_or_default()
      )
    })
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// Persists one agent message from `sender` into the session and returns the persisted event.
async fn show_message(
  features: &FeatureContext,
  session_id: &str,
  sender: &str,
  text: &str,
  record_id: Option<&str>,
) -> anyhow::Result<Value> {
  let provenance = MessageProvenance {
    from_session: session_id.to_string(),
    from_session_name: sender.to_string(),
  };
  let mut event = features.store.build_agent_message_event(session_id, text, provenance);
  if let Some(record_id) = record_id {
    event[TURN_HOOKS_ID] = json!(record_id).into();
  }
  let persisted = features.store.persist_and_broadcast(session_id, event.to_value()).await?;
  Ok(persisted.to_value())
}

/// Delivers a passed check's notice to each contribution that answers the check, which attaches it to its unanswered
/// messages of the turn when there are any. When none attaches it, the runner records it as a `web_reply_notice` event of the session: that
/// event admits no input, so the notice starts no turn. A session with a parent also sends the notice to the parent,
/// which reads it in its own turn. A turn that already holds the runner's notice records no second one, and the parent's
/// input is keyed by the recorded notice's id, so a replayed checkpoint adds nothing. Routing by check name keeps a web
/// notice in the session: no other contribution's adapter sees it. A delivery that fails does not stop the others.
#[allow(clippy::too_many_arguments)] // The checkpoint passes each fact of the ending turn by name.
async fn deliver_notice(
  features: &Arc<FeatureContext>,
  completion: &TaskCompletion,
  session_id: &str,
  contributions: &[Arc<dyn TurnContribution>],
  turn: &[Value],
  exit_code: i64,
  name: &str,
  message: &str,
) -> anyhow::Result<()> {
  let mut attached = false;
  let mut failure = None;
  for contribution in answerers(contributions, name) {
    match contribution.show_turn_notice(features, session_id, turn, exit_code, message).await {
      Ok(shown) => attached |= shown,
      Err(error) => failure = failure.or(Some(error)),
    }
  }
  if let Some(error) = failure {
    return Err(error);
  }
  if attached {
    return Ok(());
  }
  let notice_id = match recorded_notice_id(turn, message) {
    Some(id) => id.to_string(),
    None => {
      let event = json!({"type": WEB_REPLY_NOTICE, "content": message});
      let persisted = features.store.persist_and_broadcast(session_id, event).await?;
      persisted["id"].as_str().context("the persisted notice carries its id")?.to_string()
    }
  };
  features.store.mark_unread(session_id).await?;
  completion.notify_initiator_of_turn_notice(session_id, &notice_id, name, message).await?;
  Ok(())
}

/// The id of the turn's runner notice `message`: a `web_reply_notice` that links no user message. A notice attached to
/// a user message links its input and is not this one.
fn recorded_notice_id<'a>(turn: &'a [Value], message: &str) -> Option<&'a str> {
  turn
    .iter()
    .find(|event| {
      event["type"] == WEB_REPLY_NOTICE
        && event["content"] == message
        && event[WEB_REPLY_NOTICE][INPUT_EVENT_ID].is_null()
    })
    .and_then(|event| event["id"].as_str())
}

/// The turn-end checkpoint of the running turn of run `run_id` in `session_id`. `has_conversation` says whether the
/// turn's conversation id is known: a continuation resumes it, and without one the turn ends with an error.
pub(crate) async fn checkpoint(
  features: &Arc<FeatureContext>,
  completion: &TaskCompletion,
  session_id: &str,
  run_id: &str,
  meta: &SessionMetadata,
  exit_code: i64,
  has_conversation: bool,
) -> anyhow::Result<Checkpoint> {
  let log = read_log(features, session_id)?;
  let contributions = features.hooks.turn_contributions_for(features, meta)?;
  // A worker's run resumes through its own process follow, and its continuation writes its output to the run's events,
  // not the session's log. So a worker turn has no pending block to replay.
  if meta.profile != TaskProfile::Worker
    && let Some(index) = pending_block(&log.turn)
  {
    return resume_block(features, session_id, run_id, &log, index, has_conversation).await;
  }

  let checkout = features.services.repo_root.clone();
  let names = load_check_names(&checkout)?;
  if let Some(name) = names.iter().find(|name| !features.hooks.answers_turn_end_check(name)) {
    anyhow::bail!(
      "turn-end check {name} in {HOOKS_FILE} is answered by no registered contribution"
    );
  }
  let input = TurnInput {
    session_id: session_id.to_string(),
    run_id: run_id.to_string(),
    colleague_read_only: colleague_gate::run_read_only(features, session_id, run_id).await,
    parent_approved: meta.parent_approved(),
    exit_code,
    // Past the pending check, a block in this turn has run its continuation, and this checkpoint judges that run.
    continuation_failed: exit_code != 0 && continued_blocks(&log.turn, run_id) > 0,
    status: turn_status(meta, &log.status),
    status_checked_at: log.status_checked_at.clone(),
    status_checks: status_checks_of(meta)?,
    last_input_provenance: last_input_provenance(completion, &log.turn).await?,
    turn: log.turn.clone(),
  };
  let mut ran = run_checks(&names, &contributions, features, &input, ENTRY_TIMEOUT).await;
  for run in &mut ran {
    let Outcome::Pass { notice: Some(message) } = &run.outcome else { continue };
    let delivered = deliver_notice(
      features,
      completion,
      session_id,
      &contributions,
      &log.turn,
      exit_code,
      &run.name,
      message,
    )
    .await;
    if let Err(error) = delivered {
      run.outcome = Outcome::Error { message: format!("notice delivery failed: {error:#}") };
    }
  }
  let results: Vec<Value> = ran.iter().map(result_json).collect();
  let errored = ran.iter().any(|run| matches!(run.outcome, Outcome::Error { .. }));
  let failed = ran.iter().any(|run| matches!(run.outcome, Outcome::Fail { .. }));
  let blocked = ran.iter().any(|run| matches!(run.outcome, Outcome::Block { .. }));
  let under_cap = continued_blocks(&log.turn, run_id) < MAX_CONTINUATIONS;
  let continues = !errored && !failed && blocked && under_cap && has_conversation;
  let mut record_event = json!({"type": TURN_HOOKS, "results": results});
  if continues {
    record_event[HANDED_BACK_TO] = json!(run_id);
  }
  let record = features.store.persist_and_broadcast(session_id, record_event).await?;
  record["id"].as_str().context("the persisted turn_hooks record carries its id")?;
  let record_value = record.to_value();
  // The blocks show their reasons before an error ends the turn, so a block that an error follows is not lost.
  show_reasons(features, session_id, &record_value, 0).await?;

  // A refusal ends the run with its reason, so the run is recorded failed and no other check's result rescues it.
  if let Some(Ran { name, outcome: Outcome::Fail { reason }, .. }) =
    ran.iter().find(|run| matches!(run.outcome, Outcome::Fail { .. }))
  {
    let text = format!("Turn-end check {name} refused the run: {reason}");
    show_error(features, session_id, &text).await?;
    return Err(anyhow::anyhow!(text));
  }
  if let Some(Ran { name, outcome: Outcome::Error { message }, .. }) =
    ran.iter().find(|run| matches!(run.outcome, Outcome::Error { .. }))
  {
    let text = format!("Turn-end check {name} failed: {message}");
    show_error(features, session_id, &text).await?;
    return Ok(Checkpoint::Finish);
  }
  if !blocked || !under_cap {
    return Ok(Checkpoint::Finish);
  }
  if !has_conversation {
    show_no_conversation(features, session_id).await?;
    return Ok(Checkpoint::Finish);
  }
  Ok(Checkpoint::Continue(continuation_prompt(&record_value)))
}

/// Resumes a block whose continuation has not run: the reasons are shown again where their display was lost, then the
/// same conversation continues. The cap and the missing conversation end the turn as they did when the block was
/// recorded.
async fn resume_block(
  features: &Arc<FeatureContext>,
  session_id: &str,
  run_id: &str,
  log: &SessionLog,
  index: usize,
  has_conversation: bool,
) -> anyhow::Result<Checkpoint> {
  let record = &log.turn[index];
  let record_id = record["id"].as_str().context("a turn_hooks record carries its id")?;
  let shown =
    log.turn[index + 1..].iter().filter(|event| shows_reason_of(event, record_id)).count();
  show_reasons(features, session_id, record, shown).await?;
  if continued_blocks(&log.turn[..index], run_id) >= MAX_CONTINUATIONS {
    return Ok(Checkpoint::Finish);
  }
  if !has_conversation {
    show_no_conversation(features, session_id).await?;
    return Ok(Checkpoint::Finish);
  }
  Ok(Checkpoint::Continue(continuation_prompt(record)))
}

/// Shows the reason of each block in `record` from the `skip`-th on, one agent message per blocked entry. The message's
/// sender is the entry's name in the hook list, so each entry labels its own blocks.
async fn show_reasons(
  features: &FeatureContext,
  session_id: &str,
  record: &Value,
  skip: usize,
) -> anyhow::Result<()> {
  let record_id = record["id"].as_str().context("a turn_hooks record carries its id")?;
  let blocks =
    record["results"].as_array().into_iter().flatten().filter(|result| result["result"] == "block");
  let shown_blocks = blocks.skip(skip);
  for result in shown_blocks {
    let name = result["name"].as_str().context("a turn_hooks block carries its entry name")?;
    show_message(
      features,
      session_id,
      name,
      result["reason"].as_str().unwrap_or_default(),
      Some(record_id),
    )
    .await?;
  }
  Ok(())
}

async fn show_no_conversation(features: &FeatureContext, session_id: &str) -> anyhow::Result<()> {
  let text = "Turn-end check continuation needs the conversation id, and this backend stored none. The turn ends.";
  show_error(features, session_id, text).await
}

/// Persists `text` as a visible error event of the session, so the checkpoint's own notice is shown without becoming a
/// pending input that would start another turn.
async fn show_error(features: &FeatureContext, session_id: &str, text: &str) -> anyhow::Result<()> {
  features
    .store
    .persist_and_broadcast(session_id, charliebot_agents::event_builders::make_error_event(text))
    .await?;
  features.store.mark_unread(session_id).await?;
  Ok(())
}

fn result_json(run: &Ran) -> Value {
  let mut result = match &run.outcome {
    Outcome::Pass { notice } => {
      let mut result = json!({"name": run.name, "result": "pass"});
      if let Some(notice) = notice {
        result["system_message"] = json!(notice);
      }
      result
    }
    Outcome::Block { reason } => json!({"name": run.name, "result": "block", "reason": reason}),
    Outcome::Fail { reason } => json!({"name": run.name, "result": "fail", "reason": reason}),
    Outcome::Error { message } => json!({"name": run.name, "result": "error", "reason": message}),
  };
  result["duration_ms"] = json!(run.duration_ms);
  result
}

#[cfg(test)]
mod tests;
