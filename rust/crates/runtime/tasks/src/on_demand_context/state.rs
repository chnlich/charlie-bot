//! The session state that bounds one turn's already-delivered sources. The window starts at the first input of the run
//! that began the model's current conversation, or at a later compaction or reset boundary, by place in the log. Inside
//! the window, the launch prompts of the manager runs carry the markers of every delivery, turn-start and mid-turn
//! alike, and the tool reads show what the model opened. Nothing here is stored beyond those launch prompts: each read
//! derives the state from the history that the server already keeps.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::Context;
use charliebot_core::event_types::{
  ASSISTANT, BACKEND_SWITCHED, COMPACT_BOUNDARY, CONTEXT_COMPACTED, QUOTA_FAILOVER,
  RESUME_CONTEXT_DROPPED, SYSTEM,
};
use charliebot_core::run_kind::RunKind;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{ChatEvent, CompactValue, Store};

use super::read_events::{self, ToolRead};
use charliebot_store::run_records::LAUNCH_TEXT_FILENAME;

/// The opening of the HTML comment that records a turn's deliveries in the launch prompt.
const MARKER_OPEN: &str = "<!-- on-demand-context: ";
/// The closing of that comment.
const MARKER_CLOSE: &str = " -->";
/// The `=` form of a full inline delivery.
const FORM_FULL: &str = "full";
/// The `=` form of a delivery that names the source by its outline or path only.
const FORM_POINTER: &str = "pointer";

/// How a source was delivered in a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
  /// The body was inlined: the model has it, so the source is not re-sent.
  Full,
  /// Only an outline, a path or a topic pointer was delivered: the source is not re-sent.
  Pointer,
}

impl Form {
  fn parse(text: &str) -> Option<Self> {
    match text {
      FORM_FULL => Some(Form::Full),
      FORM_POINTER => Some(Form::Pointer),
      _ => None,
    }
  }

  fn as_str(self) -> &'static str {
    match self {
      Form::Full => FORM_FULL,
      Form::Pointer => FORM_POINTER,
    }
  }
}

/// The one-line marker that records deliveries as `<key>=<form>` pairs, in the order given. A key that would break the
/// pair syntax is an error.
pub fn marker_line(delivered: &[(String, Form)]) -> anyhow::Result<String> {
  let mut pairs = Vec::with_capacity(delivered.len());
  for (key, form) in delivered {
    if key.contains(['=', ',', '\n']) || key.contains(MARKER_CLOSE) || key.trim() != key {
      anyhow::bail!("on-demand key {key:?} cannot be written into a marker");
    }
    pairs.push(format!("{key}={}", form.as_str()));
  }
  Ok(format!("{MARKER_OPEN}{}{MARKER_CLOSE}", pairs.join(", ")))
}

/// The deliveries of every marker line in `text`. A line counts only when it matches the marker grammar exactly, so the
/// text of an inlined document that holds other or malformed marker-like text is skipped.
pub fn markers_in(text: &str) -> Vec<(String, Form)> {
  text.lines().filter_map(parse_marker_line).flatten().collect()
}

/// The deliveries of one marker line, or `None` when the line is not a marker line. Every pair of the line must parse.
fn parse_marker_line(line: &str) -> Option<Vec<(String, Form)>> {
  let inner = line.strip_prefix(MARKER_OPEN)?.strip_suffix(MARKER_CLOSE)?;
  inner
    .split(", ")
    .map(|pair| {
      let (key, form) = pair.split_once('=')?;
      if key.is_empty() || key.contains(',') {
        return None;
      }
      Some((key.to_string(), Form::parse(form)?))
    })
    .collect()
}

fn type_of(event: &ChatEvent) -> Option<&str> {
  event.get("type").and_then(CompactValue::as_str)
}

/// Whether the event closes the native context: a compaction, a dropped resume, a backend switch, a failover or a
/// compact boundary.
pub fn is_boundary(event: &ChatEvent) -> bool {
  match type_of(event) {
    Some(CONTEXT_COMPACTED | RESUME_CONTEXT_DROPPED | BACKEND_SWITCHED | QUOTA_FAILOVER) => true,
    Some(SYSTEM) => event.get("subtype").and_then(CompactValue::as_str) == Some(COMPACT_BOUNDARY),
    _ => false,
  }
}

/// The event types a window read needs: the tool reads' events and every type that can be a boundary.
pub const WINDOW_TYPES: [&str; 6] =
  [ASSISTANT, SYSTEM, CONTEXT_COMPACTED, RESUME_CONTEXT_DROPPED, BACKEND_SWITCHED, QUOTA_FAILOVER];

/// The time of an event, or `None` when it carries no timestamp. A timestamp that does not parse is an error.
fn event_time(event: &ChatEvent) -> anyhow::Result<Option<UtcDateTime>> {
  let Some(text) = event.get("timestamp").and_then(CompactValue::as_str) else { return Ok(None) };
  UtcDateTime::parse(text)
    .map(Some)
    .map_err(|error| anyhow::anyhow!("event timestamp {text:?} does not parse: {error}"))
}

/// The events and the manager runs of one native session's window.
pub struct Window<'a> {
  /// The window's events, in log order.
  pub events: Vec<&'a ChatEvent>,
  /// The manager runs that belong to the window, in the order the store lists them.
  pub runs: Vec<RunRecord>,
}

/// The id of the first input of the run that began the current native conversation, the earliest run that can belong to
/// its window. The window starts at that input's place in the log. `None` when the window can reach the history's
/// beginning or no such run exists.
pub fn first_window_input(
  native_started: Option<UtcDateTime>,
  native_id: Option<&str>,
  runs: &[RunRecord],
) -> Option<String> {
  native_started?;
  let run = runs
    .iter()
    .filter(|run| in_window(run, None, native_started, native_id))
    .filter(|run| run.started_at.is_some())
    .min_by_key(|run| run.started_at)?;
  run.input_event_ids.first().cloned()
}

/// The window of `history`, which holds in order the session's [`WINDOW_TYPES`] events, and of the manager runs in
/// `runs`. The current native session is the one named `native_id` and stamped at `native_started`.
///
/// `from_window_start` says that `history` begins at [`first_window_input`] or at the latest boundary. Then, and without
/// a native start, the window holds every event after the latest boundary, whatever its timestamp says or lacks.
/// Otherwise the events' timestamps place the window. A boundary in `history` without a timestamp is an
/// error, because the window's runs could not be placed.
pub fn window<'a>(
  history: &[&'a ChatEvent],
  from_window_start: bool,
  native_started: Option<UtcDateTime>,
  native_id: Option<&str>,
  runs: Vec<RunRecord>,
) -> anyhow::Result<Window<'a>> {
  let mut start = 0;
  let mut boundary_at = None;
  for (index, event) in history.iter().enumerate() {
    if is_boundary(event) {
      let at = event_time(event)?
        .ok_or_else(|| anyhow::anyhow!("a context boundary event has no timestamp"))?;
      start = index + 1;
      boundary_at = Some(at);
    }
  }
  let runs: Vec<RunRecord> =
    runs.into_iter().filter(|run| in_window(run, boundary_at, native_started, native_id)).collect();
  let Some(native_started) = native_started.filter(|_| !from_window_start) else {
    return Ok(Window { events: history[start..].to_vec(), runs });
  };
  let reset_at = boundary_at.map_or(native_started, |boundary| native_started.max(boundary));
  // The window's events begin with its first run. The run that creates a native session usually stamps the session's
  // start before it ends, but a resumed run can end before its stamp, so the reads it made can precede the start.
  let cutoff = runs.iter().filter_map(|run| run.started_at).min().unwrap_or(reset_at);
  let mut events = Vec::new();
  for event in &history[start..] {
    let at = event_time(event)?;
    if at.is_none_or(|at| at >= cutoff) {
      events.push(*event);
    }
  }
  Ok(Window { events, runs })
}

/// Whether a manager run belongs to the window. A run that started before the latest boundary belongs to an earlier
/// window even while it still runs, because the boundary cut the context it was launched with. A run that recorded the
/// current native session's id belongs to the window whatever its end time: a turn that resumes after a restart takes
/// its end time from its raw log, which can fall before the stamp that the resumed turn writes. A run that still runs,
/// or that ended at or after the start, belongs to the window too. A run that ended before the start was launched before
/// that session.
fn in_window(
  run: &RunRecord,
  boundary_at: Option<UtcDateTime>,
  native_started: Option<UtcDateTime>,
  native_id: Option<&str>,
) -> bool {
  if run.kind != RunKind::ManagerTurn {
    return false;
  }
  let Some(started) = run.started_at else { return false };
  if boundary_at.is_some_and(|boundary| started < boundary) {
    return false;
  }
  if native_id.is_some_and(|id| run.native_session_id.as_deref() == Some(id)) {
    return true;
  }
  native_started.is_none_or(|native| run.ended_at.is_none_or(|ended| ended >= native))
}

/// The deliveries recorded in the launch prompts of the window's manager runs. A run whose launch prompt does not exist
/// was never launched and delivered nothing.
pub fn launch_deliveries(
  store: &Store,
  session_id: &str,
  runs: &[RunRecord],
) -> anyhow::Result<Vec<(String, Form)>> {
  let mut delivered = Vec::new();
  for run in runs {
    delivered.extend(launch_file_deliveries(
      &store.run_dir(session_id, &run.id).join(LAUNCH_TEXT_FILENAME),
    )?);
  }
  Ok(delivered)
}

fn launch_file_deliveries(path: &Path) -> anyhow::Result<Vec<(String, Form)>> {
  match fs::read_to_string(path) {
    Ok(text) => Ok(markers_in(&text)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

/// Append a mid-turn delivery's marker line to the launch prompt of the run that received it, so the run's launch prompt
/// records every delivery of the run.
pub fn append_marker(
  store: &Store,
  session_id: &str,
  run_id: &str,
  marker: &str,
) -> anyhow::Result<()> {
  let path = store.run_dir(session_id, run_id).join(LAUNCH_TEXT_FILENAME);
  let mut file = OpenOptions::new()
    .append(true)
    .create(true)
    .open(&path)
    .with_context(|| format!("opening {} for the on-demand marker", path.display()))?;
  file
    .write_all(format!("\n{marker}\n").as_bytes())
    .with_context(|| format!("writing {}", path.display()))
}

/// The tool reads of the window's assistant events.
pub fn window_reads(window: &Window<'_>) -> Vec<ToolRead> {
  window
    .events
    .iter()
    .filter(|event| type_of(event) == Some(ASSISTANT))
    .flat_map(|event| read_events::reads(&event.to_value()))
    .collect()
}
