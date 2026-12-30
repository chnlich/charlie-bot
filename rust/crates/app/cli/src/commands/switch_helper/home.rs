//! `home-helper`: the profile-home reads of the switch — the port, the access key's file, one run's process liveness,
//! the outcome a run recorded, the refusal that accounts for a run which failed over or was followed by a new review,
//! the end recorded before the old server stopped, and the interruption after that stop whose session a later run
//! carried on.
//! The live-run scan lives in `scan.rs`. The reads share the same session layout.

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_agents::provider_refusal::classify_failure;
use charliebot_agents::temporary_unavailable::is_temporary_unavailable_error;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config;
use charliebot_core::config::ServerConfig;
use charliebot_core::event_types;
use charliebot_core::proc_identity::{PID_START_FIELD, is_same_process};
use charliebot_core::run_kind::RunKind;
use charliebot_core::text_repr;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::backend::MemberFailure;
use charliebot_store::chat_events::{self, LineRule, LogReadError};
use charliebot_store::layout;
use charliebot_store::run_logs::{self, RUN_EVENTS_NAME};
use charliebot_store::run_records::{
  ENDED_AT_FIELD, RETRY_OF_RUN_ID_FIELD, REVIEW_OF_RUN_ID_FIELD, RunOutcomeKind, STARTED_AT_FIELD,
  read_run_metadata,
};
use charliebot_tasks::UNWATCHED_END;
use serde_json::{Map, Value};

use super::access_key;
use super::common::{USAGE, exact, failed, metadata_read_failure, read_config};
use super::prior_record;
use super::scan::{self, ReattachState};

/// How long the outcome read waits for a manager turn's finish callback to persist its fact.
const MANAGER_TURN_OUTCOME_WAIT: Duration = Duration::from_secs(10);

/// How long the refusal read waits for the record write that follows a run's finish fact.
const FINISHED_RECORD_WAIT: Duration = Duration::from_secs(10);

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let Some((mode, rest)) = args.split_first() else {
    return Err(CliExit::usage(USAGE));
  };
  match mode.to_str() {
    Some("config") => config(rest),
    Some("access-key") => access_key::main(rest),
    Some("switches") => switches(rest),
    Some("scan") => scan::scan(rest),
    Some("alive") => alive(rest),
    Some("outcome") => outcome(rest),
    Some("own-failure") => own_failure(rest),
    Some("ended-before-stop") => ended_before_stop(rest),
    Some("interrupted-after-stop") => interrupted_after_stop(rest),
    _ => Err(CliExit::usage(USAGE)),
  }
}

/// `config`: the server port, on one line. The access key is not printed: `access-key` writes it to a file.
fn config(args: &[OsString]) -> Result<(), CliExit> {
  let [home] = exact::<1>(args)?;
  let home = Path::new(&home);
  let document = read_config(home).map_err(failed)?;
  let port = match document.get(config::SERVER_KEY).and_then(|server| server.get("port")) {
    Some(port) => text_repr::value_str(port),
    None => default_port().to_string(),
  };
  println!("{port}");
  Ok(())
}

/// The port `ServerConfig` takes when `config.yaml` sets none: its serde default, which is the owner `default_port`.
fn default_port() -> u16 {
  serde_json::from_value::<ServerConfig>(Value::Object(Map::new()))
    .expect("ServerConfig deserializes its defaults")
    .port
}

/// `switches`: `cpu=<true|false>` on the first line and `io=<true|false>` on the second, for
/// `server.enable_session_cpu_weight` and `server.enable_session_io_weight`. The section deserializes through
/// `ServerConfig`, so an absent switch reads as its default, the same value the server resolves.
fn switches(args: &[OsString]) -> Result<(), CliExit> {
  let [home] = exact::<1>(args)?;
  let home = Path::new(&home);
  let document = read_config(home).map_err(failed)?;
  print!("{}", switches_text(&document).map_err(failed)?);
  Ok(())
}

/// The `switches` output for one raw config document.
fn switches_text(document: &Value) -> anyhow::Result<String> {
  let (cpu, io) = config::session_weight_switches(document)?;
  Ok(format!("cpu={cpu}\nio={io}\n"))
}

/// `alive PID PID_START`: `alive` while the recorded process instance runs, `ended` once it is gone or recycled.
fn alive(args: &[OsString]) -> Result<(), CliExit> {
  let [pid, pid_start] = exact::<2>(args)?;
  let running = pid.parse::<u32>().is_ok_and(|pid| is_same_process(pid, &pid_start));
  println!("{}", if running { "alive" } else { "ended" });
  Ok(())
}

/// `reattach REPO SHA BACKEND_TYPE`: prints the resolved restart_reattach value (`true` or `false`) and the source
/// path.
pub(crate) fn reattach(args: &[OsString]) -> Result<(), CliExit> {
  let [repo, sha, backend_type] = exact::<3>(args)?;
  let (state, detail) =
    scan::read_registration(Path::new(&repo), &sha, &backend_type).map_err(failed)?;
  match state {
    ReattachState::Unknown => Err(CliExit::error(detail)),
    ReattachState::Enabled | ReattachState::Disabled => {
      println!("{} ({detail})", state.text());
      Ok(())
    }
  }
}

/// `outcome HOME SESSION RUN`: the outcome the run recorded, as [`run_outcome`] reads it. The line is empty when no
/// fact names the run, or when the run has no record, as `own-failure` and `ended-before-stop` read such a run.
fn outcome(args: &[OsString]) -> Result<(), CliExit> {
  let [home, session_id, run_id] = exact::<3>(args)?;
  let session = config::sessions_dir_in(Path::new(&home)).join(&session_id);
  if run_recorded(&session, &run_id) {
    println!("{}", run_outcome(&session, &run_id)?);
  } else {
    println!();
  }
  Ok(())
}

/// Whether the session holds a record for the run. The helpers that read a run's facts check it first, because a run
/// with no record has no outcome, no failure and no end.
fn run_recorded(session: &Path, run_id: &str) -> bool {
  layout::run_metadata_path(&layout::run_dir(session, run_id)).is_file()
}

/// The outcome text of the run: the last outcome that a `run_finished` fact names for it. Empty when no fact names the
/// run.
fn run_outcome(session: &Path, run_id: &str) -> Result<String, CliExit> {
  Ok(run_facts(session, run_id)?.outcome.text())
}

/// One run's record and the facts that its session's events name for it.
struct RunFacts {
  metadata: Value,
  outcome: Outcome,
}

/// The run's record and its facts, read from the session's archive files and then its live event log.
fn run_facts(session: &Path, run_id: &str) -> Result<RunFacts, CliExit> {
  let metadata_path = layout::run_metadata_path(&layout::run_dir(session, run_id));
  let metadata = read_run_metadata(&metadata_path)
    .map_err(|error| failed(metadata_read_failure(&metadata_path, error)))?;
  let manager_turn =
    metadata.get("kind").and_then(Value::as_str) == Some(RunKind::ManagerTurn.as_str());
  let mut outcome = Outcome::default();
  for archive in chat_events::archive_files(session).map_err(failed)? {
    for line in chat_events::read_lines(&archive, LineRule::Universal).map_err(failed)? {
      let line = line.map_err(failed)?;
      outcome.read(&line.text, line.number, &archive, run_id);
    }
  }
  let live = layout::chat_events_path(session);
  if live.is_file() {
    let text = chat_events::read_universal_text(&live).map_err(failed)?;
    let mut consumed = 0;
    let mut line_number = 0;
    drain(&text, &mut consumed, &mut line_number, &mut outcome, &live, run_id);
    if manager_turn && !outcome.recorded {
      // Startup queues manager-turn recovery in the background, so give its finish callback time to persist the fact.
      wait_for_outcome(&live, &mut consumed, &mut line_number, &mut outcome, run_id)
        .map_err(failed)?;
    }
  }
  Ok(RunFacts { metadata, outcome })
}

/// `own-failure HOME SESSION RUN`: `KIND SUCCESSOR` when the run ended failed on its provider's own refusal and the
/// switch has nothing left to carry on for it. The line is empty otherwise.
///
/// The readback and check A of the switch both apply this rule to a run that ended during the switch. It reads only the
/// run's recorded facts. The outcome must be `failed`. [`refusal_kind`] names the refusal. The successor is the one run
/// of the session that names the run as its retry and has started — or, for a refused review, the session's earliest
/// review of the same work run that started at or after the failed review's recorded end, whose own outcome does not
/// matter ([`followed_review`]). A conditions check is never retried: its end completes its task or starts another
/// check that does not name it as a retry, so its successor is `none`. Any other run with no successor, and any run
/// with no refusal, is empty, and the switch counts it as died. A run with no record of its own has no recorded
/// failure either, so it is empty too.
fn own_failure(args: &[OsString]) -> Result<(), CliExit> {
  let [home, session_id, run_id] = exact::<3>(args)?;
  let session = config::sessions_dir_in(Path::new(&home)).join(&session_id);
  let failed_run = run_recorded(&session, &run_id)
    && run_outcome(&session, &run_id)? == RunOutcomeKind::Failed.as_str();
  let accounted = if failed_run { accounted_failure(&session, &run_id)? } else { None };
  match accounted {
    Some((kind, successor)) => println!("{kind} {successor}"),
    None => println!(),
  }
  Ok(())
}

/// The kind and successor that `own-failure` prints for a failed run, or `None` when its rule does not account for the
/// run.
fn accounted_failure(
  session: &Path,
  run_id: &str,
) -> Result<Option<(&'static str, String)>, CliExit> {
  let record = finished_record(session, run_id)?;
  let Some(kind) = refusal_kind(session, run_id, &record)? else {
    return Ok(None);
  };
  let run_kind = record.get("kind").and_then(Value::as_str);
  if run_kind == Some(RunKind::ConditionsCheck.as_str()) {
    return Ok(Some((kind, "none".to_string())));
  }
  if let Some((successor, _)) = successor_run(session, run_id)? {
    return Ok(Some((kind, successor)));
  }
  if run_kind == Some(RunKind::Review.as_str())
    && let Some(successor) = followed_review(session, run_id, &record)?
  {
    return Ok(Some((kind, successor)));
  }
  Ok(None)
}

/// The refusal that ended a failed run: the class that the server's classifier gives the run record's `error`, else
/// `quota` for a rejecting rate-limit record. A temporary failure's text states no refusal, since the switch's stop can
/// cause it. Neither does the text of an end that no server watched: its stderr hint can name a rate limit that the
/// agent had only waited out.
fn refusal_kind(
  session: &Path,
  run_id: &str,
  record: &Value,
) -> Result<Option<&'static str>, CliExit> {
  let error = record.get("error").and_then(Value::as_str);
  let stated = error
    .filter(|text| !text.starts_with(UNWATCHED_END) && !is_temporary_unavailable_error(text))
    .and_then(|text| match classify_failure(text, None) {
      MemberFailure::Quota => Some("quota"),
      MemberFailure::AccessRefused => Some(event_types::QUOTA_REASON_ACCESS_REFUSED),
      MemberFailure::PolicyRefused => Some("policy_refused"),
      MemberFailure::TokenShort | MemberFailure::Other => None,
    });
  Ok(match stated {
    Some(kind) => Some(kind),
    None => quota_rejected(session, run_id)?.then_some("quota"),
  })
}

/// The record of a run whose finish fact is written. The server writes the record's `ended_at` and `error` after it
/// appends the fact, so a record with no `ended_at` is read again, up to `FINISHED_RECORD_WAIT`.
fn finished_record(session: &Path, run_id: &str) -> Result<Value, CliExit> {
  let path = layout::run_metadata_path(&layout::run_dir(session, run_id));
  let deadline = Instant::now() + FINISHED_RECORD_WAIT;
  loop {
    let record =
      read_run_metadata(&path).map_err(|error| failed(metadata_read_failure(&path, error)))?;
    let ended = record.get(ENDED_AT_FIELD).is_some_and(|ended| !ended.is_null());
    if ended || Instant::now() >= deadline {
      return Ok(record);
    }
    thread::sleep(Duration::from_millis(100));
  }
}

/// `ended-before-stop HOME SESSION RUN LOG`: `ended` when the run's end was recorded before the last
/// `stopping the old server` line of LOG, and empty otherwise. A run that had already ended cannot be lost by that
/// stop, whatever its outcome.
///
/// The proof is the `timestamp` of the run's first `run_finished` fact, which the server stamps as it appends the fact,
/// so a stamp before the stop is the old server's own write. The record's `ended_at` proves nothing here: a later
/// server that drains a run which the stop killed takes it from the last write of the run's raw log, which can lie
/// before the stop. A run with no record, or no stamped fact, is empty. The readback and check A both apply this rule.
fn ended_before_stop(args: &[OsString]) -> Result<(), CliExit> {
  let [home, session_id, run_id, log] = exact::<4>(args)?;
  let session = config::sessions_dir_in(Path::new(&home)).join(&session_id);
  if run_recorded(&session, &run_id)
    && end_recorded_before_stop(&session, &run_id, Path::new(&log))?
  {
    println!("ended");
  } else {
    println!();
  }
  Ok(())
}

/// Whether the recorded run's end was recorded before the stop that LOG holds. See `ended_before_stop`.
fn end_recorded_before_stop(session: &Path, run_id: &str, log: &Path) -> Result<bool, CliExit> {
  let Some(finished_at) = run_facts(session, run_id)?.outcome.finished_at else {
    return Ok(false);
  };
  let Some(stop_micros) = prior_record::old_server_stop_micros(log).map_err(failed)? else {
    return Ok(false);
  };
  let finished = UtcDateTime::parse(&finished_at).map_err(|error| {
    failed(format!("run_finished timestamp {finished_at} of run {run_id}: {error}"))
  })?;
  Ok(finished.into_inner().unix_timestamp_nanos() / 1000 < i128::from(stop_micros))
}

/// `interrupted-after-stop HOME SESSION RUN LOG`: the id of the run that carried the session on when the run's own
/// record ends interrupted after LOG's last `stopping the old server` line and its recorded process has ended. The
/// line is empty otherwise.
///
/// Check A alone applies this rule: it reads a settlement that postdates the prior switch's readback, so the readback
/// has no such run to judge. A run with no record of its own is empty, as in `own-failure`.
fn interrupted_after_stop(args: &[OsString]) -> Result<(), CliExit> {
  let [home, session_id, run_id, log] = exact::<4>(args)?;
  let session = config::sessions_dir_in(Path::new(&home)).join(&session_id);
  let successor = if run_recorded(&session, &run_id) {
    continued_after_stop(&session, &run_id, Path::new(&log))?
  } else {
    None
  };
  match successor {
    Some(successor) => println!("{successor}"),
    None => println!(),
  }
  Ok(())
}

/// Whether the recorded run's own end accounts for it under `interrupted-after-stop`: its outcome is interrupted, its
/// end is after the stop that LOG holds, its recorded process has ended, and its session's one started retry began
/// after that end. See `interrupted_after_stop`.
fn continued_after_stop(
  session: &Path,
  run_id: &str,
  log: &Path,
) -> Result<Option<String>, CliExit> {
  let facts = run_facts(session, run_id)?;
  if facts.outcome.text() != RunOutcomeKind::Interrupted.as_str() {
    return Ok(None);
  }
  let Some(ended_at) = facts.metadata.get(ENDED_AT_FIELD).and_then(Value::as_str) else {
    return Ok(None);
  };
  let ended = UtcDateTime::parse(ended_at)
    .map_err(|error| failed(format!("ended_at {ended_at} of run {run_id}: {error}")))?;
  let Some(stop_micros) = prior_record::old_server_stop_micros(log).map_err(failed)? else {
    return Ok(None);
  };
  if ended.into_inner().unix_timestamp_nanos() / 1000 <= i128::from(stop_micros) {
    return Ok(None);
  }
  if run_process_alive(&facts.metadata) {
    return Ok(None);
  }
  let Some((successor, started_at)) = successor_run(session, run_id)? else {
    return Ok(None);
  };
  let started = UtcDateTime::parse(&started_at)
    .map_err(|error| failed(format!("started_at {started_at} of run {successor}: {error}")))?;
  Ok((started > ended).then_some(successor))
}

/// Whether the process instance the run's record names still runs: its pid and start tick match a live, non-zombie
/// process. A record that names no process instance is not alive.
fn run_process_alive(metadata: &Value) -> bool {
  let (Some(pid), Some(pid_start)) = (
    metadata.get("pid").and_then(Value::as_u64),
    metadata.get(PID_START_FIELD).and_then(Value::as_str),
  ) else {
    return false;
  };
  u32::try_from(pid).is_ok_and(|pid| is_same_process(pid, pid_start))
}

/// Whether the run's last rate-limit record rejects it. The backend writes its rate-limit records into the run's event
/// log, which the run-log compaction stores as `events.jsonl.zst` once the run is a day old, so the read resolves
/// either file. A run with no such record was not rejected.
fn quota_rejected(session: &Path, run_id: &str) -> Result<bool, CliExit> {
  let events = layout::run_dir(session, run_id).join(RUN_EVENTS_NAME);
  let bytes = match run_logs::read_bytes(&events) {
    Ok(Some(bytes)) => bytes,
    Ok(None) => return Ok(false),
    Err(error) => return Err(failed(format!("read {}: {error}", events.display()))),
  };
  let needle = event_types::RATE_LIMIT_EVENT.as_bytes();
  let mut last_status = None;
  let numbered_lines = bytes.split(|byte| *byte == b'\n').enumerate();
  for (index, line) in numbered_lines {
    if !line.windows(needle.len()).any(|window| window == needle) {
      continue;
    }
    match chat_events::decode_line(line) {
      Ok(event)
        if event.get("type").and_then(Value::as_str) == Some(event_types::RATE_LIMIT_EVENT) =>
      {
        last_status = event
          .get(event_types::RATE_LIMIT_INFO)
          .and_then(|info| info.get(event_types::RATE_LIMIT_STATUS))
          .and_then(Value::as_str)
          .map(str::to_string);
      }
      Ok(_) => {}
      Err(_) => eprintln!("skipped line {} of {}: not JSON", index + 1, events.display()),
    }
  }
  Ok(last_status.as_deref() == Some(event_types::RATE_LIMIT_STATUS_REJECTED))
}

/// The one run of the session that names `run_id` as its retry and has started, with its `started_at` stamp. Two or
/// more such runs name no successor: the switch cannot tell which of them carries the work on, so the run counts as
/// died. This is the retry leg of the successor rule; a refused review's successor can also be the session's later
/// review of the same work run, which [`followed_review`] finds.
fn successor_run(session: &Path, run_id: &str) -> Result<Option<(String, String)>, CliExit> {
  let mut successors = Vec::new();
  for entry in fs::read_dir(layout::runs_dir(session)).map_err(failed)? {
    let entry = entry.map_err(failed)?;
    let metadata_path = layout::run_metadata_path(&entry.path());
    if !metadata_path.is_file() {
      continue;
    }
    let metadata = read_run_metadata(&metadata_path)
      .map_err(|error| failed(metadata_read_failure(&metadata_path, error)))?;
    let retries = metadata.get(RETRY_OF_RUN_ID_FIELD).and_then(Value::as_str) == Some(run_id);
    let started = metadata.get(STARTED_AT_FIELD);
    if retries && started.is_some_and(|started| !started.is_null()) {
      successors.push((
        entry.file_name().to_string_lossy().into_owned(),
        started.and_then(Value::as_str).unwrap_or_default().to_string(),
      ));
    }
  }
  Ok(match successors.as_slice() {
    [only] => Some(only.clone()),
    _ => None,
  })
}

/// The successor a refused review's rule accepts beside a retry: the earliest-started review run of the session that
/// reviews the same work run and started at or after the failed review's recorded end. The followed review's own
/// outcome does not matter. `None` when the failed review names no work run or recorded no end, or when no review
/// started in that window.
fn followed_review(
  session: &Path,
  run_id: &str,
  record: &Value,
) -> Result<Option<String>, CliExit> {
  let Some(review_of) = record.get(REVIEW_OF_RUN_ID_FIELD).and_then(Value::as_str) else {
    return Ok(None);
  };
  let Some(ended_at) = record.get(ENDED_AT_FIELD).and_then(Value::as_str) else {
    return Ok(None);
  };
  let ended = UtcDateTime::parse(ended_at)
    .map_err(|error| failed(format!("ended_at {ended_at} of run {run_id}: {error}")))?;
  let mut successors = Vec::new();
  for entry in fs::read_dir(layout::runs_dir(session)).map_err(failed)? {
    let entry = entry.map_err(failed)?;
    let name = entry.file_name().to_string_lossy().into_owned();
    if name == run_id {
      continue;
    }
    let metadata_path = layout::run_metadata_path(&entry.path());
    if !metadata_path.is_file() {
      continue;
    }
    let metadata = read_run_metadata(&metadata_path)
      .map_err(|error| failed(metadata_read_failure(&metadata_path, error)))?;
    if metadata.get("kind").and_then(Value::as_str) != Some(RunKind::Review.as_str())
      || metadata.get(REVIEW_OF_RUN_ID_FIELD).and_then(Value::as_str) != Some(review_of)
    {
      continue;
    }
    let Some(started_at) = metadata.get(STARTED_AT_FIELD).and_then(Value::as_str) else {
      continue;
    };
    let started = UtcDateTime::parse(started_at)
      .map_err(|error| failed(format!("started_at {started_at} of run {name}: {error}")))?;
    if started >= ended {
      successors.push((started, name));
    }
  }
  Ok(successors.into_iter().min().map(|(_, name)| name))
}

/// The complete live lines after `consumed`, with `consumed` advanced past them. A line still being written has no
/// newline and stays unread, as the live log's own reader requires.
fn drain(
  text: &str,
  consumed: &mut usize,
  line_number: &mut usize,
  outcome: &mut Outcome,
  path: &Path,
  run_id: &str,
) {
  for line in chat_events::take_complete_lines(text, consumed, line_number) {
    outcome.read(&line.text, line.number, path, run_id);
  }
}

/// Poll the live log for the run's finish fact, up to `MANAGER_TURN_OUTCOME_WAIT`.
fn wait_for_outcome(
  path: &Path,
  consumed: &mut usize,
  line_number: &mut usize,
  outcome: &mut Outcome,
  run_id: &str,
) -> Result<(), LogReadError> {
  let deadline = Instant::now() + MANAGER_TURN_OUTCOME_WAIT;
  while !outcome.recorded && Instant::now() < deadline {
    let text = match chat_events::read_universal_text(path) {
      Ok(text) => text,
      // A line the server is still writing can split a UTF-8 character. The next poll reads the whole line.
      Err(error) if error.kind() == ErrorKind::InvalidData => {
        thread::sleep(Duration::from_millis(100));
        continue;
      }
      Err(error) => return Err(error),
    };
    let before = *consumed;
    drain(&text, consumed, line_number, outcome, path, run_id);
    if *consumed == before {
      thread::sleep(Duration::from_millis(100));
    }
  }
  Ok(())
}

/// The facts one run's `run_finished` lines carry: the last outcome, whether any fact named the run, and the first
/// fact's timestamp.
#[derive(Default)]
struct Outcome {
  value: Option<Value>,
  recorded: bool,
  finished_at: Option<String>,
}

impl Outcome {
  /// One event line, read into the outcome. A line the live log's own reader skips is not a fact. The skip is logged.
  fn read(&mut self, line: &str, number: usize, path: &Path, run_id: &str) {
    match chat_events::decode_line(line.as_bytes()) {
      Ok(event) => {
        let kind = event.get("type").and_then(Value::as_str);
        if event.get(event_types::RUN_ID).and_then(Value::as_str) != Some(run_id) {
          return;
        }
        if kind == Some(event_types::RUN_FINISHED) {
          self.recorded = true;
          self.value = event.get("outcome").cloned();
          if self.finished_at.is_none() {
            self.finished_at = event.get("timestamp").and_then(Value::as_str).map(str::to_string);
          }
        }
      }
      Err(_) => eprintln!("skipped line {number} of {}: not JSON", path.display()),
    }
  }

  /// `print(outcome or "")`: a falsy outcome reads as no outcome.
  fn text(&self) -> String {
    match &self.value {
      Some(value) if text_repr::is_truthy(value) => text_repr::value_str(value),
      _ => String::new(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn switches_read_the_section_and_the_absent_ones_take_their_defaults() {
    let mut document = read_yaml("server:\n  enable_session_io_weight: true\n");
    assert_eq!(switches_text(&document).expect("the switches print"), "cpu=true\nio=true\n");
    document = read_yaml("server:\n  enable_session_io_weight: false\n");
    assert_eq!(switches_text(&document).expect("the switches print"), "cpu=true\nio=false\n");
    document = read_yaml("server:\n  port: 1\n");
    assert_eq!(switches_text(&document).expect("the switches print"), "cpu=true\nio=false\n");
  }

  /// One config.yaml text parsed the way `switches` reads it.
  fn read_yaml(text: &str) -> Value {
    let home = tempfile::tempdir().expect("a temp dir");
    std::fs::write(home.path().join(config::CONFIG_FILENAME), text)
      .expect("write the fixture config");
    read_config(home.path()).expect("the fixture config reads")
  }

  #[test]
  fn the_last_run_finished_fact_wins_and_a_falsy_outcome_reads_empty() {
    let path = Path::new("events.jsonl");
    let mut outcome = Outcome::default();
    outcome.read(r#"{"type": "run_finished", "run_id": "r", "outcome": "failed"}"#, 1, path, "r");
    outcome.read(r#"{"type": "run_finished", "run_id": "r", "outcome": "success"}"#, 2, path, "r");
    outcome.read(
      r#"{"type": "run_finished", "run_id": "other", "outcome": "failed"}"#,
      3,
      path,
      "r",
    );
    assert!(outcome.recorded);
    assert_eq!(outcome.text(), "success");

    let mut null = Outcome::default();
    null.read(r#"{"type": "run_finished", "run_id": "r", "outcome": null}"#, 1, path, "r");
    assert!(null.recorded);
    assert_eq!(null.text(), "");
  }

  #[test]
  fn the_last_rate_limit_record_decides_a_quota_end_in_a_compacted_log() {
    let home = tempfile::tempdir().expect("a temp dir");
    let session = home.path().join("sessions").join("session");
    let run = layout::runs_dir(&session).join("run");
    fs::create_dir_all(&run).expect("the run directory");
    let rejected = "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"allowed\"}}\n\
                    {\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\"}}\n";
    let compressed = zstd::stream::encode_all(rejected.as_bytes(), 3).expect("compress the log");
    fs::write(run.join("events.jsonl.zst"), compressed).expect("the compacted log");
    assert!(
      quota_rejected(&session, "run").expect("the read"),
      "the compacted log holds the rejection"
    );

    let allowed = "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\"}}\n\
                   {\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"allowed\"}}\n";
    let compressed = zstd::stream::encode_all(allowed.as_bytes(), 3).expect("compress the log");
    fs::write(run.join("events.jsonl.zst"), compressed).expect("the compacted log");
    assert!(!quota_rejected(&session, "run").expect("the read"), "the last record allows the run");
  }

  #[test]
  fn only_complete_live_lines_count() {
    let mut consumed = 0;
    let mut line_number = 0;
    let mut outcome = Outcome::default();
    let text = "{\"type\": \"run_finished\", \"run_id\": \"r\", \"outcome\": \"success\"}\n{\"type\": \"run_";
    drain(text, &mut consumed, &mut line_number, &mut outcome, Path::new("chat_events.jsonl"), "r");
    assert_eq!(line_number, 1);
    assert_eq!(outcome.text(), "success");
    assert_eq!(consumed, text.find('\n').expect("the first line ends") + 1);
  }
}
