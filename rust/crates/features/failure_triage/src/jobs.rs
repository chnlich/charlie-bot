//! The scheduled jobs that fail in a row. A fire failed when its handler result has status error, or when the turn that
//! took its trigger or a worker of its round failed. A task gets a row when a streak of it passed a mark of
//! [`STREAK_MARKS`] inside the window, however far back the streak began.
//!
//! A run that the improve launcher skipped because the host was busy is scheduled work that did not start. A round with
//! such a run and no failed one says nothing about its job.
//!
//! A handler's success can post no row to its session. The server log's delivered line then ends the streak: a
//! delivered fire with no handler result before the next delivered one succeeded.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::event_types;
use charliebot_core::log_dir::server_log_stamp;
use charliebot_core::log_events;
use charliebot_store::CompactValue;
use charliebot_store::chat_events::{self, LineRule};
use charliebot_store::cron_ids::{RETRY_SUFFIX, parse_firing_ref, round_request_task};
use charliebot_store::layout::{metadata_path, run_dir};
use charliebot_store::metadata::{
  CREATED_AT_FIELD, EXIT_CODE_FIELD, MetadataReadError, SCHEDULED_TASK, TASK_PARENT_ID_FIELD,
  TASK_SCHEDULE_SLOTS, read_metadata_value,
};
use charliebot_store::run_records::{
  self, RunOutcomeKind, STDERR_LOG_NAME, stop_requested_in_events,
};
use jiff::Timestamp;
use serde_json::Value;

use crate::example::anchor;
use crate::log_line::parse_log_line;
use crate::record_cause::{record_error_cause, record_named_cause};
use crate::row::{CollectedSignature, EXAMPLE_LIMIT, Source};
use crate::signature::{ExtractedCause, normalize};
use crate::tail::{STDERR_TAIL_BYTES, read_tail};
use crate::window::Window;

/// The failure counts at which a streak gives a row.
pub(crate) const STREAK_MARKS: [usize; 3] = [1, 3, 9];

/// The exit code and the error text marker with which `dev/improve/remote-launch.sh` skips a round for a busy host.
const CAPACITY_SKIP_EXIT_CODE: i64 = 10;
const CAPACITY_SKIP_MARKER: &str = "capacity-skip";

/// One fire's result.
#[derive(Clone, Debug)]
struct Fire {
  at: Timestamp,
  /// The error text of a failed fire, `None` for a successful one.
  error: Option<String>,
  id: String,
}

/// The finished runs of one session's chat log.
#[derive(Debug, Default)]
struct SessionLog {
  /// Run id, outcome, end and the inputs the run took.
  finished: Vec<(String, String, Timestamp, Vec<String>)>,
  stops: Vec<CompactValue>,
  /// Task name and result of each handler result.
  handler: Vec<(String, Fire)>,
  /// Task name, admission time and id of each cron trigger.
  triggers: Vec<(String, Timestamp, String)>,
  /// The task whose round created the session.
  round_of: Option<String>,
}

impl SessionLog {
  /// The failure of the latest run among those `takes` selects, or `Some(None)` when it succeeded. `None` when none of
  /// them finished. A requested stop says nothing.
  fn result(&self, until: Timestamp, takes: impl Fn(&[String]) -> bool) -> Option<Fire> {
    let (run, outcome, at, _) = self.finished.iter().rev().find(|(run, _, at, inputs)| {
      *at < until && takes(inputs) && !stop_requested_in_events(&self.stops, run, None)
    })?;
    let failed =
      outcome == RunOutcomeKind::Failed.as_str() || outcome == RunOutcomeKind::Interrupted.as_str();
    let error = failed.then(|| format!("a run of the round ended {outcome}"));
    Some(Fire { at: *at, error, id: run.clone() })
  }
}

fn read_session_log(session_dir: &Path) -> Result<SessionLog> {
  let mut log = SessionLog::default();
  let paths = chat_events::session_log_paths(session_dir)
    .with_context(|| format!("listing the chat logs of {}", session_dir.display()))?;
  let wanted = [
    event_types::RUN_FINISHED,
    event_types::RUN_STOP_REQUESTED,
    event_types::HANDLER_RESULT,
    event_types::SCHEDULED_TRIGGER,
    event_types::TASK_CREATED,
  ];
  for path in paths {
    let lines = chat_events::read_lines(&path, LineRule::LossyLines)
      .map_err(|error| anyhow::anyhow!("reading {}: {error}", path.display()))?;
    for line in lines {
      let line = line.map_err(|error| anyhow::anyhow!("reading {}: {error}", path.display()))?;
      if !wanted.iter().any(|kind| line.text.contains(kind)) {
        continue;
      }
      let Ok(event) = line.decode() else { continue };
      read_event(&mut log, &event)?;
    }
  }
  Ok(log)
}

fn read_event(log: &mut SessionLog, event: &Value) -> Result<()> {
  let text = |key: &str| event.get(key).and_then(Value::as_str);
  let kind = text("type").unwrap_or_default();
  if kind == event_types::RUN_STOP_REQUESTED {
    log.stops.push(CompactValue::from_value(event));
    return Ok(());
  }
  if kind == event_types::TASK_CREATED {
    log.round_of = text(event_types::REQUEST_ID).and_then(round_request_task).map(str::to_string);
    return Ok(());
  }
  let Some(at) = text("timestamp") else { return Ok(()) };
  let at = || at.parse::<Timestamp>().with_context(|| format!("reading the time of a {kind}"));
  if kind == event_types::RUN_FINISHED {
    let (Some(run), Some(outcome)) = (text(event_types::RUN_ID), text("outcome")) else {
      return Ok(());
    };
    let inputs = event
      .get(event_types::INPUT_EVENT_IDS)
      .and_then(Value::as_array)
      .into_iter()
      .flatten()
      .filter_map(Value::as_str)
      .map(str::to_string)
      .collect();
    log.finished.push((run.to_string(), outcome.to_string(), at()?, inputs));
  } else if kind == event_types::HANDLER_RESULT {
    let Some(task) = text("task") else { return Ok(()) };
    let at = at()?;
    let error = (text("status") == Some(event_types::HANDLER_STATUS_ERROR))
      .then(|| text("message").unwrap_or_default().to_string());
    log.handler.push((task.to_string(), Fire { at, error, id: at.to_string() }));
  } else if kind == event_types::SCHEDULED_TRIGGER {
    let Some(id) = text("id") else { return Ok(()) };
    let Some((task, _)) = parse_firing_ref(id) else {
      return Ok(());
    };
    log.triggers.push((task.to_string(), at()?, id.to_string()));
  }
  Ok(())
}

/// Add to a failed run's `error` what its record says: the cause its error text names, the whole text when it names
/// none, else its exit code. `None` when the record shows a capacity skip.
fn with_record_cause(session_dir: &Path, mut fire: Fire) -> Result<Option<Fire>> {
  let Some(error) = fire.error.as_mut() else { return Ok(Some(fire)) };
  let dir = run_dir(session_dir, &fire.id);
  let path = charliebot_store::layout::run_metadata_path(&dir);
  if !path.try_exists().with_context(|| format!("stating {}", path.display()))? {
    return Ok(Some(fire));
  }
  let record = run_records::read_run_metadata(&path)
    .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
  let text = record.get("error").and_then(Value::as_str).filter(|text| !text.trim().is_empty());
  let code = record.get(EXIT_CODE_FIELD).and_then(Value::as_i64);
  if code == Some(CAPACITY_SKIP_EXIT_CODE)
    && text.is_some_and(|text| text.contains(CAPACITY_SKIP_MARKER))
  {
    return Ok(None);
  }
  if let Some(text) = text {
    let stderr = read_tail(&dir.join(STDERR_LOG_NAME), STDERR_TAIL_BYTES)?;
    let cause = record_named_cause(text, &stderr).or_else(|| record_error_cause(text, &stderr));
    *error = match cause {
      Some(ExtractedCause::Cause { line, .. }) => format!("{error}: {line}"),
      _ => format!("{error}: {}", text.trim()),
    };
  } else if let Some(code) = code {
    *error = format!("{error} with exit code {code}");
  }
  Ok(Some(fire))
}

/// The sessions bound to tasks, and each session's children.
#[derive(Debug, Default)]
struct Sessions {
  bound: BTreeMap<String, Vec<PathBuf>>,
  children: HashMap<String, Vec<(Timestamp, PathBuf)>>,
}

fn read_sessions(home: &Path) -> Result<Sessions> {
  let root = sessions_dir_in(home);
  let mut sessions = Sessions::default();
  let entries = match fs::read_dir(&root) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(sessions),
    Err(error) => return Err(error).with_context(|| format!("reading {}", root.display())),
  };
  for entry in entries {
    let dir = entry?.path();
    let path = metadata_path(&dir);
    let meta = match read_metadata_value(&path) {
      Ok(meta) => meta,
      Err(MetadataReadError::Io(error))
        if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
      {
        continue;
      }
      Err(error) => return Err(anyhow::anyhow!("reading {}: {error}", path.display())),
    };
    let text = |key: &str| meta.get(key).and_then(Value::as_str);
    let slots = meta.get(TASK_SCHEDULE_SLOTS).and_then(Value::as_object);
    let tasks: BTreeSet<&str> =
      slots.into_iter().flat_map(|slots| slots.keys().map(String::as_str)).collect();
    for task in tasks.into_iter().chain(text(SCHEDULED_TASK)).collect::<BTreeSet<_>>() {
      sessions.bound.entry(task.to_string()).or_default().push(dir.clone());
    }
    if let (Some(parent), Some(created)) = (text(TASK_PARENT_ID_FIELD), text(CREATED_AT_FIELD)) {
      let created = created
        .parse::<Timestamp>()
        .with_context(|| format!("{}: created_at is not a timestamp", path.display()))?;
      sessions.children.entry(parent.to_string()).or_default().push((created, dir.clone()));
    }
  }
  Ok(sessions)
}

/// The delivered fires of each task that the server logs hold.
fn delivered_fires(log_dir: &Path) -> Result<HashMap<String, Vec<Timestamp>>> {
  let mut delivered: HashMap<String, Vec<Timestamp>> = HashMap::new();
  for entry in fs::read_dir(log_dir).with_context(|| format!("reading {}", log_dir.display()))? {
    let path = entry?.path();
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    if server_log_stamp(name).is_none() {
      continue;
    }
    let file = File::open(&path).with_context(|| format!("reading {}", path.display()))?;
    for line in BufReader::new(file).split(b'\n') {
      let line = line.with_context(|| format!("reading {}", path.display()))?;
      let line = String::from_utf8_lossy(&line);
      if !line.contains(log_events::SCHEDULED_FIRE_DELIVERED) {
        continue;
      }
      let Some(record) = parse_log_line(&line) else { continue };
      let Some(task) =
        record.message.split_whitespace().find_map(|field| field.strip_prefix("task="))
      else {
        continue;
      };
      delivered.entry(task.trim_matches('"').to_string()).or_default().push(record.instant);
    }
  }
  for times in delivered.values_mut() {
    times.sort();
  }
  Ok(delivered)
}

/// A handler task's fires in time order.
fn handler_fires(mut results: Vec<Fire>, delivered: &[Timestamp]) -> Vec<Fire> {
  results.sort_by_key(|fire| fire.at);
  let silent: Vec<Fire> = delivered
    .windows(2)
    .filter(|pair| {
      let next = results.partition_point(|fire| fire.at < pair[0]);
      results.get(next).is_none_or(|fire| fire.at >= pair[1])
    })
    .map(|pair| Fire { at: pair[0], error: None, id: pair[0].to_string() })
    .collect();
  results.extend(silent);
  results.sort_by_key(|fire| fire.at);
  results
}

/// A model task's rounds in time order, read newest first and only as far back as the first success before the window:
/// a round is a trigger and the workers created before the next trigger, or one worker of a task with no trigger.
fn round_fires(
  task: &str,
  bound: &[(PathBuf, SessionLog)],
  children: &[(Timestamp, PathBuf)],
  logs: &mut HashMap<PathBuf, SessionLog>,
  window: Window,
) -> Result<Vec<Fire>> {
  enum Item<'a> {
    Trigger(&'a Path, &'a SessionLog, &'a str),
    Child(&'a Path),
  }
  let mut items: Vec<(Timestamp, Item<'_>)> = Vec::new();
  let mut has_triggers = false;
  for (dir, log) in bound {
    for (name, at, id) in &log.triggers {
      if name == task && !id.ends_with(RETRY_SUFFIX) {
        has_triggers = true;
        items.push((*at, Item::Trigger(dir, log, id)));
      }
    }
  }
  items.extend(children.iter().map(|(at, dir)| (*at, Item::Child(dir))));
  items.retain(|(at, _)| *at < window.until);
  items.sort_by_key(|item| Reverse(item.0));

  let mut fires = Vec::new();
  // The finished runs of the open round, `None` for a capacity skip.
  let mut round: Vec<Option<Fire>> = Vec::new();
  for (at, item) in items {
    let closes = match item {
      Item::Child(dir) => {
        if !logs.contains_key(dir) {
          logs.insert(dir.to_path_buf(), read_session_log(dir)?);
        }
        let log = &logs[dir];
        if log.round_of.as_deref() != Some(task) {
          continue;
        }
        let worker = log.result(window.until, |_| true);
        if let Some(worker) = worker {
          round.push(with_record_cause(dir, worker)?);
        }
        !has_triggers
      }
      Item::Trigger(dir, log, id) => {
        let retry = format!("{id}{RETRY_SUFFIX}");
        let turn = log
          .result(window.until, |inputs| inputs.iter().any(|input| input == id || *input == retry));
        if let Some(turn) = turn {
          round.push(with_record_cause(dir, turn)?);
        }
        true
      }
    };
    if !closes {
      continue;
    }
    // A round is failed when any of its runs failed. Else it says nothing when a run was skipped or none has finished.
    let failed = round.iter().position(|run| run.as_ref().is_some_and(|fire| fire.error.is_some()));
    let fire = match failed {
      Some(index) => round.swap_remove(index),
      None if round.iter().any(Option::is_none) => None,
      None => round.pop().flatten(),
    };
    round.clear();
    let Some(fire) = fire else { continue };
    let done = fire.error.is_none() && at < window.since;
    fires.push(fire);
    if done {
      break;
    }
  }
  fires.reverse();
  Ok(fires)
}

/// The row of the latest streak of `fires` that passed a mark inside the window.
fn streak_row(task: &str, fires: &[Fire], window: Window) -> Option<CollectedSignature> {
  let mut found: Option<(&[Fire], bool)> = None;
  let mut start = 0;
  let fires = &fires[..fires.partition_point(|fire| fire.at < window.until)];
  for index in 0..=fires.len() {
    if fires.get(index).is_some_and(|fire| fire.error.is_some()) {
      continue;
    }
    let streak = &fires[start..index];
    let passed = STREAK_MARKS
      .iter()
      .any(|&mark| streak.get(mark - 1).is_some_and(|fire| fire.at >= window.since));
    if passed {
      found = Some((streak, index < fires.len()));
    }
    start = index + 1;
  }
  let (streak, ended) = found?;
  let latest = streak.last()?;
  let error = latest.error.as_deref().unwrap_or_default();
  let state = if ended { ", ended" } else { "" };
  let mut row = CollectedSignature::new(format!("job:{task}"), Source::Job, "scheduled job");
  row.count = streak.len();
  row.cause_line = normalize(error.lines().next().unwrap_or_default());
  row.example_error = anchor(&format!(
    "{} failed fires in a row since {}{state}: {error}",
    streak.len(),
    streak[0].at
  ));
  row.examples = streak.iter().rev().take(EXAMPLE_LIMIT).map(|fire| fire.id.clone()).collect();
  Some(row)
}

/// The scheduled-job rows of the window.
pub(crate) fn collect_jobs(
  home: &Path,
  log_dir: &Path,
  window: Window,
) -> Result<Vec<CollectedSignature>> {
  let sessions = read_sessions(home)?;
  let delivered = delivered_fires(log_dir)?;
  let mut logs = HashMap::new();
  let mut rows = Vec::new();
  for (task, dirs) in &sessions.bound {
    let mut bound = Vec::with_capacity(dirs.len());
    for dir in dirs {
      bound.push((dir.clone(), read_session_log(dir)?));
    }
    let handler: Vec<Fire> = bound
      .iter()
      .flat_map(|(_, log)| &log.handler)
      .filter(|(name, _)| name == task)
      .map(|(_, fire)| fire.clone())
      .collect();
    let fires = if handler.is_empty() {
      let children: Vec<(Timestamp, PathBuf)> = dirs
        .iter()
        .filter_map(|dir| dir.file_name()?.to_str())
        .flat_map(|id| sessions.children.get(id).into_iter().flatten().cloned())
        .collect();
      round_fires(task, &bound, &children, &mut logs, window)?
    } else {
      handler_fires(handler, delivered.get(task).map_or(&[], Vec::as_slice))
    };
    rows.extend(streak_row(task, &fires, window));
  }
  Ok(rows)
}
