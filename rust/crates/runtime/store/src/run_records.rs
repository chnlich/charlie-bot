//! Persisted run records and their chat-log facts.

use charliebot_core::off_worker::off_worker;
pub use charliebot_core::session_fields::RETRY_OF_RUN_ID_FIELD;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Display, Formatter};
use std::fs::{self, DirEntry};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::proc_identity;
use charliebot_core::run_token;
use charliebot_core::text_repr::{self, JsonStyle};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::chat_event_type::ChatEventType;
use crate::compact::CompactValue;
use crate::pickups;
pub use crate::run_record::run_sort_key;
use crate::state_owed::DocKey;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::control_events::{self, ACTOR_SYSTEM};
use crate::event_types::ChatEvent;
use crate::held_run_lists::RunListHold;
use crate::layout;
pub use crate::metadata::MetadataReadError;
use crate::metadata::UtcDateTime;
use crate::path_error;
use crate::request_probe;
pub use crate::run_display_state::RunDisplayState;
#[cfg(test)]
use crate::run_facts::{CachedRunFacts, RunFactsMemo};
pub use crate::run_facts::{RunFacts, launch_withheld_stop_request_id};
use crate::run_logs;
pub use crate::run_record::{RunRecord, SequenceRef};
use crate::run_stop_target::{StopTarget, stop_target, validate_stop_identity};
use crate::{ControlGuard, Store, StoreError, StoreResult};
pub use charliebot_core::run_kind::RunKind;

mod finish;
mod newest_runs;
mod output_keys;
mod outside_stop;
mod stop_requests;

pub use outside_stop::{
  OutsideStop, UNWATCHED_END, ended_by_host_reboot, recorded_outside_stop, recorded_reboot_cut,
  unwatched_end,
};

pub use crate::layout::THREADS_DIR_NAME;
pub const RUN_METADATA_NAME: &str = METADATA_FILE_NAME;
// The log-file names live in `run_logs`, which resolves each name to its plain or compressed file. The readers that
// name a log file import them here.
pub use crate::run_logs::{RAW_LOG_NAME, RUN_EVENTS_NAME};
pub const STDOUT_LOG_NAME: &str = "stdout.log";
pub const STDERR_LOG_NAME: &str = "agent.stderr.log";
pub const CURSOR_NAME: &str = "agent.raw.cursor";
/// The run's input log: one JSON line per write to the agent's input, appended before the write. It is the request
/// ledger a restarted server rebuilds the mid-turn delivery state from.
pub const MIDTURN_INPUT_LOG_NAME: &str = "midturn.input.jsonl";
/// The framed text of a turn's initial prompt, written before the agent's handshake so a restarted server can write
/// it again when the input log proves it never reached the agent.
pub const MIDTURN_INITIAL_PROMPT_NAME: &str = "midturn.initial_prompt.txt";
/// The named pipe in a Run directory that carries the live input of a backend whose input is a pipe file.
pub const MIDTURN_INPUT_FIFO_NAME: &str = "midturn.stdin.fifo";
pub const RUN_TASK_SPEC_NAME: &str = "task_spec.md";
/// The prompt snapshot file of a Run directory.
pub const SNAPSHOT_FILENAME: &str = "prompt_snapshot.json";
/// The launch text file of a Run directory.
pub const LAUNCH_TEXT_FILENAME: &str = "launch_prompt.md";
/// The snapshot file's key of the measured prompt length. The usage waste scan reads it.
pub const CHAR_COUNT_FIELD: &str = "char_count";

/// The run metadata file's field naming the session's native (backend) session id. A reader of the file, such as the
/// usage capture scan, takes the name from here.
pub const NATIVE_SESSION_ID_FIELD: &str = "native_session_id";
/// The run metadata file's field naming the run's start time. The writers of the file, and the usage capture scan that
/// dates a run's record by it, take the name from here.
pub const STARTED_AT_FIELD: &str = "started_at";
/// The run metadata file's field naming the run's end time, null until the run ends. A reader of the file, such as
/// the switch helper's live-run scan, takes the name from here.
pub const ENDED_AT_FIELD: &str = "ended_at";
/// The exit codes a process ends with when SIGTERM stops it: 143 when the agent exits on the
/// signal, -15 when the signal kills it.
pub const SIGTERM_EXIT_CODES: [i32; 2] = [143, -15];
/// The run metadata file's field naming the work run that a review run reviews. The mock home's
/// seeded runs take the name from here.
pub const REVIEW_OF_RUN_ID_FIELD: &str = "review_of_run_id";

// The `record_observation` field names. The task side sends them, and this crate validates and applies them, so the
// writer and the validator match these names instead of spelling them. The names other than the native session id are
// defined in `metadata`, and this module re-exports them.
pub const OBSERVATION_NATIVE_SESSION_ID: &str = NATIVE_SESSION_ID_FIELD;
pub use crate::metadata::{
  OBSERVATION_BASE_BRANCH, OBSERVATION_BRANCH_NAME, OBSERVATION_EVENTS_REF,
  OBSERVATION_FORCE_PUSH_START_SHA, OBSERVATION_MODEL, OBSERVATION_PROMPT_SNAPSHOT_REF,
  OBSERVATION_RAW_LOG_REF, OBSERVATION_REPO_PATH, OBSERVATION_RESULT_REF,
  OBSERVATION_WORKTREE_PATH,
};

pub const STOP_EXIT_POLL: Duration = Duration::from_millis(50);
pub const STOP_EXIT_WAIT: Duration = Duration::from_secs(10);
pub const STOP_KILL_EXIT_WAIT: Duration = Duration::from_secs(5);

const RUN_MODEL_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ",",
  key_separator: ": ",
  indent: Some(2),
};

/// Read one run's metadata file as its JSON value: the store's one decode of the file kind's text. A missing file is
/// `Err` with `NotFound`, so the caller decides whether that means no record.
pub fn read_run_metadata(path: &Path) -> Result<Value, MetadataReadError> {
  crate::metadata::read_metadata_value(path)
}

/// Read one run's metadata file as a run record. A missing file is `Err` with `NotFound`, so the caller decides whether
/// that means no record.
pub fn read_run_record_file(path: &Path) -> Result<RunRecord, MetadataReadError> {
  crate::metadata::read_metadata_with(path, |text| {
    serde_json::from_str(text).map_err(|error| MetadataReadError::Json(error.to_string()))
  })
}

/// One run record as the text of its metadata file: the model dump that `Store::write_run_record` saves.
pub fn run_record_text(run: &RunRecord) -> String {
  let value = serde_json::to_value(run).expect("a run record serializes");
  text_repr::model_json_dumps(&value, &RUN_MODEL_JSON)
}

/// Write one run's metadata file as `record` rendered under `style`, replacing the file. The release helper's seed
/// writes its own check's record this way, as a one-line JSON dump. The store's own saves write the model
/// dump through `Store::write_run_record`.
pub fn write_run_metadata(path: &Path, record: &Value, style: &JsonStyle) -> std::io::Result<()> {
  fs::write(path, text_repr::json_dumps(record, style))
}

// The run event log (`events.jsonl`, `RUN_EVENTS_NAME`): one JSON value per line. This module owns the line's
// bytes, its two decodes and the newest-first walk of a log. The strict decode fails a line that is not one JSON
// value. The skip contract drops such a line.

/// One persisted event as its log line: compact UTF-8 JSON and a newline.
pub fn event_line(event: &Value) -> Vec<u8> {
  let mut line = serde_json::to_vec(event).expect("a JSON value serializes");
  line.push(b'\n');
  line
}

/// The one strict decode of a run event line: the line's JSON value. A blank line or a line that is not JSON is the
/// caller's error to give. A value that is not an object is still a value.
pub fn decode_event_line(line: &str) -> Result<Value, serde_json::Error> {
  serde_json::from_str(line)
}

/// Why a run event log could not be read as its event values.
#[derive(Debug)]
pub enum EventReadError {
  /// The file could not be opened or read. A `NotFound` error means the log is missing.
  Io(std::io::Error),
  /// A line of the log is not one JSON value. The error is that line's parse error.
  Json(serde_json::Error),
}

impl Display for EventReadError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    match self {
      Self::Io(error) => write!(formatter, "{error}"),
      Self::Json(error) => write!(formatter, "{error}"),
    }
  }
}

/// The run event log at `path` as its event values, oldest first, under the strict decode. The name resolves to the
/// plain or compressed file, which reads as text. Every line, a blank one included, must be one JSON value. So a bad
/// line fails the read with that line's parse error. A missing log is `Err` with `NotFound`, so the caller decides
/// whether that means no events.
pub fn read_event_values(path: &Path) -> Result<Vec<Value>, EventReadError> {
  let bytes = read_log_bytes_or_missing(path)?;
  let text = String::from_utf8(bytes)
    .map_err(|error| EventReadError::Io(std::io::Error::new(ErrorKind::InvalidData, error)))?;
  text.lines().map(|line| decode_event_line(line).map_err(EventReadError::Json)).collect()
}

/// A run event log's decompressed bytes under `run_logs` resolution. Neither file existing is `NotFound`, so the
/// callers that read a missing log as "no events" keep that decision.
fn read_log_bytes_or_missing(path: &Path) -> Result<Vec<u8>, EventReadError> {
  let Some(log) = run_logs::resolve(path) else {
    return Err(EventReadError::Io(std::io::Error::new(
      ErrorKind::NotFound,
      path.display().to_string(),
    )));
  };
  Ok(log.read_bytes().map_err(EventReadError::Io)?.map(|bytes| bytes.to_vec()).unwrap_or_default())
}

/// The run event log's lines, read with each invalid byte replaced by U+FFFD, as the chat event log's
/// `LineRule::LossyLines` reads. The name resolves to the plain or compressed file. A missing log is `Err` with
/// `NotFound`, so the caller decides whether that means no lines.
pub fn read_event_lines_lossy(path: &Path) -> Result<Vec<String>, EventReadError> {
  let bytes = read_log_bytes_or_missing(path)?;
  Ok(String::from_utf8_lossy(&bytes).lines().map(str::to_string).collect())
}

/// The record fields a retry caller passes, in keyword order. `input_event_ids` is empty for a worker
/// retry, which consumes whatever input is pending when it launches.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryRunFields {
  pub kind: RunKind,
  pub backend: Option<String>,
  pub model: Option<String>,
  pub repo_path: Option<String>,
  pub base_branch: Option<String>,
  pub branch_name: Option<String>,
  pub worktree_path: Option<String>,
  pub work_commits: Option<u64>,
  pub review_start_sha: Option<String>,
  pub sequence_ref: Option<SequenceRef>,
  pub review_of_run_id: Option<String>,
  pub input_event_ids: Vec<String>,
}

/// The terminal outcome values written to `run_finished`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcomeKind {
  Success,
  Failed,
  Interrupted,
}

impl RunOutcomeKind {
  /// The spelling of this outcome in a `run_finished` fact and in the run-stop response.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Success => "success",
      Self::Failed => "failed",
      Self::Interrupted => "interrupted",
    }
  }

  /// The outcome that `word` spells, or `None` for a word that names no outcome.
  pub fn parse(word: &str) -> Option<Self> {
    [Self::Success, Self::Failed, Self::Interrupted]
      .into_iter()
      .find(|outcome| outcome.as_str() == word)
  }
}

/// The terminal result and optional mirror values for one run finish.
#[derive(Clone, Debug, PartialEq)]
pub struct RunOutcome {
  pub outcome: RunOutcomeKind,
  pub input_event_ids: Vec<String>,
  pub exit_code: Option<i32>,
  pub ended_at: Option<UtcDateTime>,
  /// The error text of a failed run, mirrored on the run record (`RunRecord::error`).
  pub error: Option<String>,
}

impl RunOutcome {
  /// Build a terminal result with an empty input list and no supplied exit details.
  pub fn new(outcome: RunOutcomeKind) -> Self {
    Self { outcome, input_event_ids: Vec::new(), exit_code: None, ended_at: None, error: None }
  }
}

/// The host boot time, read from `/proc/stat` on first use: only a launched run without a terminal fact needs it.
#[derive(Debug, Default)]
pub struct HostBoot(Option<OffsetDateTime>);

impl HostBoot {
  fn get(&mut self) -> StoreResult<OffsetDateTime> {
    if let Some(boot) = self.0 {
      return Ok(boot);
    }
    let boot =
      proc_identity::read_host_boot_time().map_err(|error| StoreError::new(error.to_string()))?;
    self.0 = Some(boot);
    Ok(boot)
  }

  /// Whether a liveness judgment read `/proc`.
  pub fn was_read(&self) -> bool {
    self.0.is_some()
  }
}

impl RunFacts {
  pub(crate) fn observe(&mut self, event: &ChatEvent) {
    #[cfg(test)]
    {
      self.observed_events += 1;
    }
    match ChatEventType::of(event.get("type").and_then(CompactValue::as_str)) {
      ChatEventType::DiscordReply => {}
      ChatEventType::SlackReply => {}
      ChatEventType::WebAskCheck => {}
      ChatEventType::ColdReadCheck => {}
      ChatEventType::DraftFailed => {}
      ChatEventType::DraftRegistered => {}
      ChatEventType::DraftSent => {}
      ChatEventType::DraftWithdrawn => {}
      ChatEventType::DraftHeld => {}
      ChatEventType::AutoReplySkipped => {}
      ChatEventType::AutoReplySeen | ChatEventType::AutoReplyHeld => {}
      ChatEventType::DiscordAck => {}
      ChatEventType::WebStatusConfirmed => {}
      ChatEventType::Assistant => {}
      ChatEventType::System => {}
      ChatEventType::ContextCompacted => {}
      ChatEventType::Result => {}
      ChatEventType::AgentMessage => {}
      ChatEventType::AssistantError => {}
      ChatEventType::BackendOverlayInactive => {}
      ChatEventType::BackendOverlayUndeclared => {}
      ChatEventType::BackendSwitched => {}
      ChatEventType::ChildReport => {}
      ChatEventType::CloneStart => {}
      ChatEventType::ContextCompactFailed => {}
      ChatEventType::HandlerResult => {}
      ChatEventType::MasterDone => {}
      ChatEventType::ModelFallbackNotice => {}
      ChatEventType::PromptChanged => {}
      ChatEventType::ResumeContextDropped => {}
      ChatEventType::RunDelivery => {}
      ChatEventType::RunFinished => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          let outcome = event.get("outcome").and_then(CompactValue::as_str).map(str::to_string);
          self.outcomes.insert(run_id.to_string(), outcome);
        }
      }
      ChatEventType::RunHeader => {}
      ChatEventType::RunLaunchWithheld => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          // The latest withheld fact decides, as the event scan answered: an empty reason clears it.
          let reason =
            event.get("reason").and_then(CompactValue::as_str).filter(|reason| !reason.is_empty());
          if let Some(reason) = reason {
            self.withheld.insert(run_id.to_string(), reason.to_string());
          } else {
            self.withheld.remove(run_id);
          }
        }
      }
      ChatEventType::RunStopRequested => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          let request_id =
            event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str).map(str::to_string);
          self.stop_requests.entry(run_id.to_string()).or_default().insert(request_id);
        }
      }
      ChatEventType::ScheduledRunSkipped => {}
      ChatEventType::ScheduledTrigger => {}
      ChatEventType::SessionAttached => {}
      ChatEventType::SessionRenamed => {}
      ChatEventType::TaskCloseRequested => {}
      ChatEventType::TaskClosed => {}
      ChatEventType::TaskCreated => {}
      ChatEventType::TaskDelegated => {}
      ChatEventType::TaskImported => {}
      ChatEventType::TaskInputAcknowledged | ChatEventType::ListenerMoved => {}
      ChatEventType::TaskReopened => {}
      ChatEventType::TaskTriggered => {}
      ChatEventType::Thinking => {}
      ChatEventType::ToolResult => {}
      ChatEventType::ToolUse => {}
      ChatEventType::User => {}
      ChatEventType::WebReply => {}
      ChatEventType::WebReplyNotice => {}
      ChatEventType::WebReplyCheck => {}
      ChatEventType::WebStatus => {}
      ChatEventType::TurnHooks | ChatEventType::MessageSent => {}
      ChatEventType::ContinuationRan => {}
      ChatEventType::FeishuAck => {}
      ChatEventType::SlackAck => {}
      ChatEventType::InputDelivered => {}
      ChatEventType::ImproveFailed => {}
      ChatEventType::ImproveIterationCompleted => {}
      ChatEventType::Error => {}
      ChatEventType::Message => {}
      ChatEventType::Text => {}
      ChatEventType::QuotaFailover => {}
      ChatEventType::FeishuReply => {}
      ChatEventType::PolicyTableChanged => {}
      ChatEventType::WorkerSummary => {}
      ChatEventType::RunEnd => {}
      ChatEventType::RunError => {}
      ChatEventType::TaskReparented => {}
      ChatEventType::ClaudeAccountLoginRequired => {}
      ChatEventType::CommandLifecycle => {}
      ChatEventType::FeatureEvent => {}
      ChatEventType::RateLimitEvent => {}
      ChatEventType::Stream => {}
      ChatEventType::WebStatusSubtree => {}
      ChatEventType::AiTitle => {}
      ChatEventType::AtisLatch => {}
      ChatEventType::Attachment => {}
      ChatEventType::Command => {}
      ChatEventType::Context => {}
      ChatEventType::CostState => {}
      ChatEventType::FileHistorySnapshot => {}
      ChatEventType::FileWrite => {}
      ChatEventType::ImproveCompleted => {}
      ChatEventType::ImproveStopped => {}
      ChatEventType::LastPrompt => {}
      ChatEventType::Mode => {}
      ChatEventType::Observation => {}
      ChatEventType::PermissionMode => {}
      ChatEventType::PrLink => {}
      ChatEventType::QueueOperation => {}
      ChatEventType::Session => {}
      ChatEventType::Thought => {}
      ChatEventType::ToolProgress => {}
      ChatEventType::Untyped => {}
      // The replay loop that visits the record counts an unnamed type.
      ChatEventType::Unnamed(_) => {}
    }
  }

  /// One run's display state, as [`Store::run_display_state`] derives it from the history these facts fold.
  ///
  /// `withheld` answers whether the history records a `run_launch_withheld` reason for this run, which
  /// [`RunFacts::withheld`] answers from the fold. Only a queued run that no stop request settled asks it. Every
  /// settled run answers from the outcome and stop-request maps, so a node's display-state pass never walks its
  /// history once per run.
  pub fn display_state(
    &self,
    run: &RunRecord,
    boot: &mut HostBoot,
    withheld: impl FnOnce() -> bool,
  ) -> StoreResult<RunDisplayState> {
    if let Some(outcome) = self.terminal_outcome(&run.id)? {
      return Ok(match outcome {
        RunOutcomeKind::Success => RunDisplayState::Success,
        RunOutcomeKind::Failed => RunDisplayState::Failed,
        RunOutcomeKind::Interrupted => RunDisplayState::Interrupted,
      });
    }
    if run.pid.is_none() {
      if self.stop_requested(&run.id, None) {
        return Ok(RunDisplayState::Stopped);
      }
      if withheld() {
        return Ok(RunDisplayState::Withheld);
      }
      return Ok(RunDisplayState::Queued);
    }
    let boot = boot.get()?;
    if proc_identity::is_run_alive(
      run.pid,
      run.pid_start.as_deref(),
      run.started_at.map(UtcDateTime::into_inner),
      boot,
    ) {
      Ok(RunDisplayState::Running)
    } else {
      Ok(RunDisplayState::Attention)
    }
  }

  /// Whether some run's last `run_finished` fact carries an outcome that [`RunFacts::terminal_outcome`] rejects.
  pub fn has_unknown_outcome(&self) -> bool {
    self
      .outcomes
      .values()
      .any(|outcome| outcome.as_deref().is_some_and(|value| RunOutcomeKind::parse(value).is_none()))
  }

  /// Whether any `run_finished` fact exists for this run, even when it has no outcome value.
  pub fn has_terminal_fact(&self, run_id: &str) -> bool {
    self.outcomes.contains_key(run_id)
  }

  /// The outcome of the last `run_finished` fact for `run_id`.
  pub fn terminal_outcome(&self, run_id: &str) -> StoreResult<Option<RunOutcomeKind>> {
    match self.outcomes.get(run_id).and_then(Option::as_deref) {
      None => Ok(None),
      Some(value) => RunOutcomeKind::parse(value).map(Some).ok_or_else(|| {
        StoreError::new(format!("run {run_id} has unknown terminal outcome {value:?}"))
      }),
    }
  }

  /// Whether a stop fact exists for this run and optional request id.
  pub fn stop_requested(&self, run_id: &str, request_id: Option<&str>) -> bool {
    self.stop_requests.get(run_id).is_some_and(|requests| match request_id {
      None => !requests.is_empty(),
      Some(request_id) => requests.iter().any(|candidate| candidate.as_deref() == Some(request_id)),
    })
  }
}

/// A run that blocks a structural task change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunBlocker {
  pub run_id: String,
  pub reason: String,
}

/// One keyset page of run records.
#[derive(Clone, Debug, PartialEq)]
pub struct RunPage {
  pub items: Vec<RunRecord>,
  pub next_cursor: Option<String>,
}

/// The order of a run page. A cursor records the order it was minted under and is refused under the other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunOrder {
  Ascending,
  Descending,
}

impl RunOrder {
  fn as_str(self) -> &'static str {
    match self {
      Self::Ascending => "ascending",
      Self::Descending => "descending",
    }
  }
}

/// The result of recording or reconciling a stop request.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StopResult {
  pub run_id: String,
  pub stop_requested: bool,
  pub outcome: Option<RunOutcomeKind>,
}

/// The result of a new stop request.
pub type StopRequest = StopResult;

/// The boundary of a run page cursor. The cursor is `s`, `i`, and `d` (only when descending). Unknown keys are
/// ignored.
#[derive(Deserialize)]
struct RunCursor {
  s: Value,
  i: String,
  #[serde(default)]
  d: Option<Value>,
}

fn run_cursor(run: &RunRecord, order: RunOrder) -> String {
  let started_at = run_sort_key(run).0.to_isoformat_text();
  let mut value = Map::new();
  value.insert("s".to_string(), Value::String(started_at));
  value.insert("i".to_string(), Value::String(run.id.clone()));
  if order == RunOrder::Descending {
    value.insert("d".to_string(), Value::Bool(true));
  }
  run_token::b64url_encode(
    serde_json::to_string(&value).expect("a run cursor serializes").as_bytes(),
  )
}

/// Decode a cursor into its boundary and the order it was minted under. The error text names the cursor, and it
/// does not carry the decoding cause.
fn decode_run_cursor(cursor: &str) -> StoreResult<((UtcDateTime, String), RunOrder)> {
  let malformed =
    || StoreError::new(format!("malformed run page cursor: {}", text_repr::str_repr(cursor)));
  let decoded = run_token::b64url_decode(cursor).map_err(|_| malformed())?;
  let value: RunCursor = serde_json::from_slice(&decoded).map_err(|_| malformed())?;
  let started_at = if text_repr::is_truthy(&value.s) {
    UtcDateTime::parse(value.s.as_str().ok_or_else(malformed)?).map_err(|_| malformed())?
  } else {
    UtcDateTime::parse("0001-01-01T00:00:00Z").expect("the minimum datetime is valid")
  };
  let order = if value.d.as_ref().is_some_and(text_repr::is_truthy) {
    RunOrder::Descending
  } else {
    RunOrder::Ascending
  };
  Ok(((started_at, value.i), order))
}

impl Store {
  /// Return the per-session run directory root.
  pub fn runs_root(&self, session_id: &str) -> PathBuf {
    layout::runs_dir(&self.session_dir(session_id))
  }

  /// Return one run's directory.
  pub fn run_dir(&self, session_id: &str, run_id: &str) -> PathBuf {
    layout::run_dir(&self.session_dir(session_id), run_id)
  }

  /// Return one run's metadata path.
  pub fn run_metadata_path(&self, session_id: &str, run_id: &str) -> PathBuf {
    layout::run_metadata_path(&self.run_dir(session_id, run_id))
  }

  /// Return one run's pinned task-spec path.
  pub fn run_task_spec_path(&self, session_id: &str, run_id: &str) -> PathBuf {
    self.run_dir(session_id, run_id).join(RUN_TASK_SPEC_NAME)
  }

  /// Read one run record from disk, or return `None` when its metadata file is absent.
  pub fn read_run_sync(&self, session_id: &str, run_id: &str) -> StoreResult<Option<RunRecord>> {
    if let Some(held) = self.held_run_lists.list(session_id) {
      return Ok(held.iter().find(|run| run.id == run_id).cloned());
    }
    self.run_record_reads.fetch_add(1, Ordering::Relaxed);
    #[cfg(any(test, feature = "test-hooks"))]
    if self.control.holds() {
      self
        .control_lock_run_read_sessions
        .lock()
        .expect("control-lock run reads mutex is not poisoned")
        .push(session_id.to_string());
    }
    read_run_path(&self.run_metadata_path(session_id, run_id))
  }

  /// Count run-record metadata reads since the store opened.
  pub fn run_record_read_count(&self) -> u64 {
    self.run_record_reads.load(Ordering::Relaxed)
  }

  /// Take the sessions whose run-record metadata was read while the control lock was held, clearing the list.
  #[cfg(any(test, feature = "test-hooks"))]
  pub fn take_control_lock_run_read_sessions(&self) -> Vec<String> {
    std::mem::take(
      &mut *self
        .control_lock_run_read_sessions
        .lock()
        .expect("control-lock run reads mutex is not poisoned"),
    )
  }

  /// Hold every session's run listings until the returned hold drops: a session's first listing is kept, and its later
  /// listings and run-record reads answer from it ([`crate::held_run_lists`]).
  pub fn hold_all_run_lists(&self) -> RunListHold<'_> {
    self.held_run_lists.hold_all()
  }

  /// Hold one session's run listings until the returned hold drops: its first listing is kept, and its later listings
  /// and run-record reads answer from it ([`crate::held_run_lists`]).
  pub fn hold_session_run_lists(&self, session_id: &str) -> RunListHold<'_> {
    self.held_run_lists.hold_session(session_id)
  }

  /// Read all run records for one session in chronological `(started_at, id)` order.
  pub fn list_run_records_sync(&self, session_id: &str) -> StoreResult<Vec<RunRecord>> {
    if let Some(held) = self.held_run_lists.list(session_id) {
      return Ok(held.as_ref().clone());
    }
    request_probe::page_timed(
      |probe| &mut probe.page_run_records_ms,
      || {
        off_worker(|| {
          let generation = self.session_records_generation(session_id);
          let records = Arc::new(self.scan_run_records(session_id, &HashSet::new())?);
          self.held_run_lists.keep_if(session_id, &records, || {
            self.session_records_generation(session_id) == generation
          });
          Ok(Arc::unwrap_or_clone(records))
        })
      },
    )
  }

  /// The session's run records on disk, sorted, without reading those of the runs `skip` names.
  pub(crate) fn scan_run_records(
    &self,
    session_id: &str,
    skip: &HashSet<String>,
  ) -> StoreResult<Vec<RunRecord>> {
    let mut run_ids = Vec::new();
    for entry in read_directory(&self.runs_root(session_id), true)? {
      let name = entry.file_name().to_string_lossy().into_owned();
      if skip.contains(&name)
        || !entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir()
      {
        continue;
      }
      run_ids.push(name);
    }
    let mut records = self.read_run_records(session_id, &run_ids)?;
    records.sort_by_key(run_sort_key);
    Ok(records)
  }

  /// Read one node's run records while checking cancellation between directory entries and before sorting.
  pub fn list_run_records_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Vec<RunRecord>>> {
    if let Some(held) = self.held_run_lists.list(session_id) {
      return Ok((!should_stop()).then(|| held.as_ref().clone()));
    }
    let root = self.runs_root(session_id);
    let entries = match fs::read_dir(&root) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Some(Vec::new())),
      Err(error) => return Err(path_error(&root, error)),
    };
    let mut records = Vec::new();
    for entry in entries {
      if should_stop() {
        return Ok(None);
      }
      let entry = entry.map_err(|error| path_error(&root, error))?;
      if !entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir() {
        continue;
      }
      if let Some(record) = self.read_run_sync(session_id, &entry.file_name().to_string_lossy())? {
        records.push(record);
      }
    }
    if should_stop() {
      return Ok(None);
    }
    records.sort_by_key(run_sort_key);
    Ok(Some(records))
  }

  /// Read every run record under the sessions directory, paired with its owner session id.
  pub fn list_all_run_records_sync(&self) -> StoreResult<Vec<(String, RunRecord)>> {
    let mut records = Vec::new();
    for session in read_directory(&self.cfg.sessions_dir(), true)? {
      if !session.file_type().map_err(|error| path_error(&session.path(), error))?.is_dir() {
        continue;
      }
      let session_id = session.file_name().to_string_lossy().into_owned();
      for record in self.list_run_records_sync(&session_id)? {
        records.push((session_id.clone(), record));
      }
    }
    Ok(records)
  }

  /// Return the newest run by the canonical `(started_at, id)` order.
  pub fn newest_run_record_sync(&self, session_id: &str) -> StoreResult<Option<RunRecord>> {
    Ok(self.list_run_records_sync(session_id)?.pop())
  }

  /// Return the run whose terminal fact has the latest timestamp, or `None` before any finish.
  pub fn last_ended_run_id(&self, session_id: &str) -> StoreResult<Option<String>> {
    let events = self.load_all_facts_shared_sync(session_id)?;
    let mut fact_times = HashMap::<String, UtcDateTime>::new();
    for event in events.iter() {
      if event.get("type").and_then(CompactValue::as_str) != Some(event_types::RUN_FINISHED) {
        continue;
      }
      let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) else {
        continue;
      };
      let timestamp = event
        .get("timestamp")
        .and_then(CompactValue::as_str)
        .ok_or_else(|| StoreError::new("run_finished fact has no string timestamp"))?;
      let parsed = UtcDateTime::parse(timestamp).map_err(|error| {
        StoreError::new(format!("run_finished fact timestamp is invalid: {error}"))
      })?;
      // The last fact per run wins, as a map insert does.
      fact_times.insert(run_id.to_string(), parsed);
    }
    let runs = self.list_run_records_sync(session_id)?;
    let mut latest: Option<(UtcDateTime, usize, String)> = None;
    let numbered_runs = runs.iter().enumerate();
    for (position, run) in numbered_runs {
      let Some(fact_at) = fact_times.get(&run.id) else { continue };
      let key = (run.ended_at.unwrap_or(*fact_at), position, run.id.clone());
      if latest
        .as_ref()
        .is_none_or(|current| key.0 > current.0 || (key.0 == current.0 && key.1 > current.1))
      {
        latest = Some(key);
      }
    }
    Ok(latest.map(|(_, _, run_id)| run_id))
  }

  /// Return one page of records in the canonical `(started_at, id)` order, read forwards or backwards.
  /// A cursor minted under one order is refused under the other.
  pub fn list_runs_page_sync(
    &self,
    session_id: &str,
    cursor: Option<&str>,
    limit: usize,
    order: RunOrder,
  ) -> StoreResult<RunPage> {
    let descending = order == RunOrder::Descending;
    let mut records = self.list_run_records_sync(session_id)?;
    if descending {
      records.reverse();
    }
    // An empty cursor reads as no cursor.
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
      let (boundary, cursor_order) = decode_run_cursor(cursor)?;
      if cursor_order != order {
        return Err(StoreError::new(format!(
          "run page cursor was minted for {} order and cannot be replayed under {} order",
          cursor_order.as_str(),
          order.as_str()
        )));
      }
      if descending {
        records.retain(|run| run_sort_key(run) < boundary);
      } else {
        records.retain(|run| run_sort_key(run) > boundary);
      }
    }
    let has_more = records.len() > limit;
    records.truncate(limit);
    let next_cursor = has_more.then(|| records.last().map(|run| run_cursor(run, order))).flatten();
    Ok(RunPage { items: records, next_cursor })
  }

  /// Derive one run's display state from its record, facts and current process identity.
  ///
  /// A caller that derives the states of several runs reads [`Store::node_state`] once and asks
  /// [`RunFacts::display_state`] for each run, from one event list.
  pub fn run_display_state(&self, session_id: &str, run_id: &str) -> StoreResult<RunDisplayState> {
    let run = require_run(self, session_id, run_id)?;
    self.node_state(session_id)?.display_state(&run, &mut HostBoot::default())
  }

  /// Return every structural-change blocker in chronological run order. An empty list means none.
  /// Callers collect all of them.
  pub fn run_blockers(&self, session_id: &str) -> StoreResult<Vec<RunBlocker>> {
    let mut blockers = Vec::new();
    let runs = self.list_run_records_sync(session_id)?;
    if runs.is_empty() {
      return Ok(blockers);
    }
    let node_state = self.node_state(session_id)?;
    let facts = &node_state.runs;
    let mut boot = HostBoot::default();
    for run in runs {
      if facts.terminal_outcome(&run.id)?.is_some() {
        if run.ended_at.is_none() && self.run_finishing(session_id, &run.id) {
          blockers
            .push(RunBlocker { reason: format!("run {} is finishing", run.id), run_id: run.id });
        }
        continue;
      }
      if run.pid.is_none() {
        if facts.stop_requested(&run.id, None) {
          continue;
        }
        blockers.push(RunBlocker {
          reason: format!("run {} is queued (pending dispatch)", run.id),
          run_id: run.id,
        });
        continue;
      }
      let boot_time = boot.get()?;
      let reason = if proc_identity::is_run_alive(
        run.pid,
        run.pid_start.as_deref(),
        run.started_at.map(UtcDateTime::into_inner),
        boot_time,
      ) {
        format!("run {} is active", run.id)
      } else {
        format!("run {} has an unresolved process identity (needs recovery)", run.id)
      };
      blockers.push(RunBlocker { reason, run_id: run.id });
    }
    Ok(blockers)
  }

  /// Return the generation after every committed run-record write.
  pub fn records_generation(&self) -> u64 {
    self.records_generation.load(Ordering::Acquire)
  }

  /// Mark one session's sidebar snapshot dirty.
  pub fn mark_sidebar_dirty(&self, session_id: &str) {
    crate::sidebar_state::mark_sidebar_dirty(session_id);
  }

  /// Set event ids for deterministic cross-language replay tests.
  pub fn set_control_event_ids_for_replay(&self, event_ids: &[&str]) {
    *self.control_event_ids.lock().expect("control event id mutex is not poisoned") =
      Some(event_ids.iter().map(|id| (*id).to_string()).collect());
  }

  fn next_control_event_id(&self) -> StoreResult<String> {
    let mut ids = self.control_event_ids.lock().expect("control event id mutex is not poisoned");
    match ids.as_mut() {
      Some(ids) => ids
        .pop_front()
        .ok_or_else(|| StoreError::new("control event id replay source is exhausted")),
      None => Ok(Uuid::new_v4().to_string()),
    }
  }

  /// Register a run under the control lock. A `Some` task spec is pinned to `task_spec.md` before the record names it.
  /// The record is stamped with this store's home, so a copy of the session store names the home that created the run.
  pub async fn register_run_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    mut run: RunRecord,
    task_spec: Option<&str>,
  ) -> StoreResult<RunRecord> {
    self.require_control_guard(guard)?;
    require_session_match(session_id, &run)?;
    if let Some(existing) = self.read_run_sync(session_id, &run.id)? {
      return Ok(existing);
    }
    self.reserve_registration(guard, session_id, &run.id)?;
    self.stamp_run_home(&mut run)?;
    let run_dir = self.run_dir(session_id, &run.id);
    fs::create_dir_all(&run_dir).map_err(|error| path_error(&run_dir, error))?;
    if let Some(task_spec) = task_spec {
      let spec_path = self.run_task_spec_path(session_id, &run.id);
      fsutil::atomic_write_text(&spec_path, task_spec)
        .map_err(|error| path_error(&spec_path, error))?;
      run.task_spec_ref = Some(spec_path.to_string_lossy().into_owned());
      run.task_spec_hash = Some(text_repr::sha256_hex(task_spec));
    }
    if !run.input_event_ids.is_empty() {
      run.claimed_at.get_or_insert_with(UtcDateTime::now);
    }
    self.write_run_record(session_id, &run)?;
    self.mark_sidebar_dirty(session_id);
    Ok(run)
  }

  /// Create or return the stable retry record for one request, bound to the run it retries.
  pub async fn create_retry_run_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    request_id: &str,
    original_run_id: &str,
    task_spec_text: Option<&str>,
    fields: RetryRunFields,
  ) -> StoreResult<RunRecord> {
    let run = RunRecord {
      charliebot_home: None,
      id: control_events::stable_run_id(session_id, request_id),
      session_id: session_id.to_string(),
      force_push_start_sha: None,
      kind: fields.kind,
      input_event_ids: fields.input_event_ids,
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: Some(original_run_id.to_string()),
      review_of_run_id: fields.review_of_run_id,
      backend: fields.backend,
      model: fields.model,
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: fields.repo_path,
      base_branch: fields.base_branch,
      branch_name: fields.branch_name,
      worktree_path: fields.worktree_path,
      work_commits: fields.work_commits,
      review_start_sha: fields.review_start_sha,
      sequence_ref: fields.sequence_ref,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      output_keys: Vec::new(),
      extra: Map::new(),
    };
    self.register_run_locked(guard, session_id, run, task_spec_text).await
  }

  /// Move a queued run that never launched to another backend and model, under the control lock.
  pub fn set_queued_run_backend_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
    backend: &str,
    model: &str,
  ) -> StoreResult<()> {
    self.require_control_guard(guard)?;
    let _run = self.run_lock_under_control(guard, session_id, run_id)?;
    let mut run = require_run(self, session_id, run_id)?;
    if run.pid.is_some() || self.node_state(session_id)?.runs.terminal_outcome(run_id)?.is_some() {
      return Err(StoreError::conflict(vec![format!("run {run_id} has launched or ended")]));
    }
    run.backend = Some(backend.to_string());
    run.model = Some(model.to_string());
    self.write_run_record(session_id, &run)
  }

  /// Persist the newest process identity of a launch, or refuse the launch of a run with a stop request.
  ///
  /// A refused run is recorded as stopped (`Interrupted`) before the refusal returns, so a stop request stays in force
  /// and the run never launches again under its id. The caller ends the gated child it refused.
  pub async fn record_launch(
    &self,
    session_id: &str,
    run_id: &str,
    pid: u32,
    pid_start: &str,
  ) -> StoreResult<RunRecord> {
    let run_lock = self.run_lock(session_id, run_id).await;
    let guard = self.control_lock_with_facts(&[session_id]).await?;
    let mut run = require_run(self, session_id, run_id)?;
    let facts = self.node_state(session_id)?;
    if facts.runs.stop_requested(run_id, None) {
      self
        .record_finish_locked(
          guard,
          session_id,
          run_id,
          RunOutcome::new(RunOutcomeKind::Interrupted),
        )
        .await?;
      return Err(StoreError::LaunchStopped(format!(
        "run {run_id} has a stop request; refusing new process"
      )));
    }
    let first_launch = run.started_at.is_none();
    if first_launch {
      run.started_at = Some(UtcDateTime::now());
    }
    run.pid = Some(pid);
    run.pid_start = Some(pid_start.to_string());
    self.write_run_record(session_id, &run)?;
    self.note_live_run(session_id, &run);
    self.mark_sidebar_dirty(session_id);
    guard.release().await?;
    drop(run_lock);
    if first_launch {
      for frame in pickups::pickup_frames_of(&run) {
        self.broadcast_only(session_id, frame).await?;
      }
    }
    Ok(run)
  }

  /// Clear the process identity that `record_launch` persisted for a launch whose agent never started.
  ///
  /// The run then has no process, so the next boot launches it instead of draining a process that never ran.
  pub async fn clear_launch(&self, session_id: &str, run_id: &str) -> StoreResult<RunRecord> {
    let since = self.refusals();
    let run_lock = self.run_lock(session_id, run_id).await;
    let mut run = require_run(self, session_id, run_id)?;
    run.pid = None;
    run.pid_start = None;
    self.write_run_record(session_id, &run)?;
    drop(run_lock);
    self.mark_sidebar_dirty(session_id);
    self.wait_written(since)?;
    Ok(run)
  }

  /// Persist only the named observation fields on a run record.
  pub async fn record_observation(
    &self,
    session_id: &str,
    run_id: &str,
    fields: Map<String, Value>,
  ) -> StoreResult<RunRecord> {
    let since = self.refusals();
    let run_lock = self.run_lock(session_id, run_id).await;
    let mut run = require_run(self, session_id, run_id)?;
    for (field, value) in fields {
      if !matches!(
        field.as_str(),
        OBSERVATION_NATIVE_SESSION_ID
          | OBSERVATION_MODEL
          | OBSERVATION_RAW_LOG_REF
          | OBSERVATION_EVENTS_REF
          | OBSERVATION_RESULT_REF
          | OBSERVATION_PROMPT_SNAPSHOT_REF
          | OBSERVATION_REPO_PATH
          | OBSERVATION_BASE_BRANCH
          | OBSERVATION_BRANCH_NAME
          | OBSERVATION_WORKTREE_PATH
          | OBSERVATION_FORCE_PUSH_START_SHA
      ) {
        return Err(StoreError::new(format!("unknown run observation field {field}")));
      }
      if value.is_null() {
        continue;
      }
      let text = value
        .as_str()
        .ok_or_else(|| {
          StoreError::new(format!("run observation field {field} must be a string or null"))
        })?
        .to_string();
      match field.as_str() {
        OBSERVATION_NATIVE_SESSION_ID => run.native_session_id = Some(text),
        OBSERVATION_MODEL => run.model = Some(text),
        OBSERVATION_RAW_LOG_REF => run.raw_log_ref = Some(text),
        OBSERVATION_EVENTS_REF => run.events_ref = Some(text),
        OBSERVATION_RESULT_REF => run.result_ref = Some(text),
        OBSERVATION_PROMPT_SNAPSHOT_REF => run.prompt_snapshot_ref = Some(text),
        OBSERVATION_REPO_PATH => run.repo_path = Some(text),
        OBSERVATION_BASE_BRANCH => run.base_branch = Some(text),
        OBSERVATION_BRANCH_NAME => run.branch_name = Some(text),
        OBSERVATION_WORKTREE_PATH => run.worktree_path = Some(text),
        OBSERVATION_FORCE_PUSH_START_SHA => run.force_push_start_sha = Some(text),
        _ => return Err(StoreError::new(format!("unknown run observation field {field}"))),
      }
    }
    self.write_run_record(session_id, &run)?;
    drop(run_lock);
    self.wait_written(since)?;
    Ok(run)
  }

  /// Record the first terminal fact and mirror it on the run record. A caller takes the run lock before the control
  /// lock; one that did not gets it here only while it is free.
  ///
  /// The fact is appended under `guard`, which this releases: the record and the kept conclusion are written once the
  /// fact is on disk, with only the run lock held, and a failed fsync leaves the record with no end. While the database
  /// decides, "on disk" is the commit of the fact's job, and a refused job leaves the record with no end. In between, the
  /// fact is visible while the record has no end ([`Store::run_finishing`]).
  pub async fn record_finish_locked(
    &self,
    guard: ControlGuard,
    session_id: &str,
    run_id: &str,
    outcome: RunOutcome,
  ) -> StoreResult<RunRecord> {
    self.require_control_guard(&guard)?;
    let since = self.refusals();
    let run_lock = self.run_lock_under_control(&guard, session_id, run_id)?;
    let node_state = self.node_state(session_id)?;
    let run_facts = &node_state.runs;
    let mut run = require_run(self, session_id, run_id)?;
    if run_facts.terminal_outcome(run_id)?.is_some() {
      let input_event_ids = self.first_finish_input_ids(session_id, run_id)?;
      // The repair writes fields derived from the recorded outcome once that fact and every earlier
      // pending line are durable, so a rolled-back fact leaves no finished-looking run record.
      guard.release().await?;
      // The outcome is the last fact's and the payload is the first fact's. An empty `ended_at` is the half-written end
      // record: the caller's `ended_at`
      // and `exit_code` fill it, and values already written stay.
      let mut changed = run.input_event_ids != input_event_ids;
      run.input_event_ids = input_event_ids;
      let newly_ended = run.ended_at.is_none();
      if newly_ended {
        run.ended_at = Some(outcome.ended_at.unwrap_or_else(UtcDateTime::now));
        if outcome.exit_code.is_some() {
          run.exit_code = outcome.exit_code;
        }
        if outcome.error.is_some() {
          run.error = outcome.error.clone();
        }
        changed = true;
      }
      if changed {
        self.write_run_record(session_id, &run)?;
      }
      if newly_ended {
        self.keep_run_conclusion(session_id, run_id)?;
      }
      drop(run_lock);
      self.wait_written(since)?;
      return Ok(run);
    }

    let input_event_ids = self.finish_payload(&run, &outcome.input_event_ids, run_facts)?;
    let mut outcome = outcome;
    if run_facts.stop_requested(run_id, None) {
      outcome.outcome = RunOutcomeKind::Interrupted;
    }
    let event_id = self.next_control_event_id()?;
    let event = control_events::build_control_event(
      event_types::RUN_FINISHED,
      ACTOR_SYSTEM,
      session_id,
      Some(&event_id),
      None,
      [
        (event_types::RUN_ID.to_string(), Value::String(run_id.to_string())),
        (event_types::INPUT_EVENT_IDS.to_string(), json!(input_event_ids)),
        ("outcome".to_string(), Value::String(outcome.outcome.as_str().to_string())),
      ],
    );
    self.append_control_fact(&guard, session_id, event).await?;
    // The record's end fields derive from this fact and the pending lines before it (a manager
    // turn's `master_done` included): they are written only once all are durable.
    guard.release().await?;
    // The terminal fact ends the run's busy interval whichever path wrote it: a stop, a finish or a recovery.
    self.clear_run_busy(session_id, run_id);
    run.ended_at = Some(outcome.ended_at.unwrap_or_else(UtcDateTime::now));
    run.exit_code = outcome.exit_code;
    run.error = outcome.error.clone();
    run.input_event_ids = input_event_ids;
    self.write_run_record(session_id, &run)?;
    self.keep_run_conclusion(session_id, run_id)?;
    drop(run_lock);
    self.mark_sidebar_dirty(session_id);
    // The record was written after the release, so it has a wait of its own. A caller that took the run lock itself
    // ([`Store::record_finish`]) still holds it here, as over the release.
    self.wait_written(since)?;
    Ok(run)
  }

  /// Keep the run's conclusion in its run directory once the run has ended, so it outlives the run's events log.
  fn keep_run_conclusion(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    let run_dir = self.run_dir(session_id, run_id);
    crate::run_conclusion::write_run_conclusion(&run_dir).map_err(|error| {
      StoreError::new(format!("keeping the conclusion of run {run_id}: {error:#}"))
    })
  }

  /// The input ids that a run's terminal fact acknowledges: its registered batch, or the `supplied` ids when it has
  /// none. Supplied ids must be events of the session that no other run acknowledged or claimed.
  fn finish_payload(
    &self,
    run: &RunRecord,
    supplied: &[String],
    run_facts: &RunFacts,
  ) -> StoreResult<Vec<String>> {
    if !run.input_event_ids.is_empty() {
      if !supplied.is_empty() && supplied != run.input_event_ids {
        return Err(StoreError::new(format!(
          "run {} finish payload {:?} does not match its registered input batch {:?}",
          run.id, supplied, run.input_event_ids
        )));
      }
      return Ok(run.input_event_ids.clone());
    }
    // Most turns supply no ids, and the checks below read the history.
    if supplied.is_empty() {
      return Ok(Vec::new());
    }
    let mut unknown = Vec::new();
    for event_id in supplied {
      if self.stored_event_sync(&run.session_id, event_id)?.is_none() {
        unknown.push(event_id);
      }
    }
    if !unknown.is_empty() {
      return Err(StoreError::new(format!(
        "run {} acknowledges unknown input id(s) {:?}: not events of session {} and not its registered batch",
        run.id, unknown, run.session_id
      )));
    }
    let mut foreign = HashSet::new();
    for event in self.chat_facts_of_types_sync(&run.session_id, &[event_types::RUN_FINISHED])? {
      if event
        .get(event_types::RUN_ID)
        .and_then(CompactValue::as_str)
        .is_none_or(|other_run_id| other_run_id != run.id)
      {
        foreign.extend(event_input_ids(&event));
      }
    }
    for other in self.list_run_records_sync(&run.session_id)? {
      if other.id == run.id || run_facts.terminal_outcome(&other.id)?.is_some() {
        continue;
      }
      if other.pid.is_none() && run_facts.stop_requested(&other.id, None) {
        continue;
      }
      foreign.extend(other.input_event_ids);
    }
    let stolen = supplied
      .iter()
      .filter(|event_id| foreign.contains(event_id.as_str()))
      .cloned()
      .collect::<Vec<_>>();
    if !stolen.is_empty() {
      return Err(StoreError::new(format!(
        "run {} cannot acknowledge input(s) {:?}: already the acknowledged payload or claimed batch of another run",
        run.id, stolen
      )));
    }
    Ok(supplied.to_vec())
  }

  /// Append input ids for a caller that already holds the control lock. The claim time is written in the same record
  /// write as the ids, and a later claim replaces it.
  pub fn claim_input_events_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
    event_ids: &[String],
  ) -> StoreResult<RunRecord> {
    self.require_control_guard(guard)?;
    let _run = self.run_lock_under_control(guard, session_id, run_id)?;
    let mut run = require_run(self, session_id, run_id)?;
    run.input_event_ids.extend(event_ids.iter().cloned());
    if !event_ids.is_empty() {
      run.claimed_at = Some(UtcDateTime::now());
    }
    self.write_run_record(session_id, &run)?;
    Ok(run)
  }

  /// Stamp the moment a queued run is first held for disk headroom. A run already stamped keeps its first moment, so a
  /// restart that holds it again leaves its wait where it was.
  pub async fn record_held_since(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    let since = self.refusals();
    let run_lock = self.run_lock(session_id, run_id).await;
    let mut run = require_run(self, session_id, run_id)?;
    if run.held_since.is_none() {
      run.held_since = Some(UtcDateTime::now());
      self.write_run_record(session_id, &run)?;
    }
    drop(run_lock);
    self.wait_written(since)
  }

  /// Whether the session's run carries a durable stop request, whatever its process state.
  pub fn run_stop_requested(&self, session_id: &str, run_id: &str) -> StoreResult<bool> {
    Ok(self.node_state(session_id)?.runs.stop_requested(run_id, None))
  }

  /// Append one durable stop request before checking or signalling the process.
  pub async fn request_stop(
    &self,
    session_id: &str,
    run_id: &str,
    reason: &str,
  ) -> StoreResult<StopRequest> {
    // Warm the run listing outside the lock; the in-lock read answers from the held listing while the session's
    // generations are unchanged.
    let _run_lists = self.hold_session_run_lists(session_id);
    self.list_run_records_sync(session_id)?;
    let run;
    {
      // A finish in progress writes the exit code after its fact: the run lock waits for the record.
      let _run = self.run_lock(session_id, run_id).await;
      let guard = self.control_lock_with_facts(&[session_id]).await?;
      run = require_run(self, session_id, run_id)?;
      let facts = self.node_state(session_id)?;
      if let Some(outcome) = facts.runs.terminal_outcome(run_id)? {
        // A run that a SIGTERM ended before its continuation exists is still open to one: its stop
        // is recorded here, so the continuation check under the control lock sees it. The process
        // has ended, so nothing is signalled.
        let runs = self.list_run_records_sync(session_id)?;
        let continuable = self.outside_stop_continuable_outcome(&run, outcome, &runs)?;
        if continuable {
          self
            .write_stop_request_fact_locked(&guard, session_id, run_id, reason, &facts.runs)
            .await?;
          guard.release().await?;
          return Ok(StopResult {
            run_id: run_id.to_string(),
            stop_requested: true,
            outcome: Some(outcome),
          });
        }
        guard.release().await?;
        return Ok(StopResult {
          run_id: run_id.to_string(),
          stop_requested: false,
          outcome: Some(outcome),
        });
      }
      self
        .append_stop_request_with_facts_locked(&guard, session_id, run_id, reason, &facts.runs)
        .await?;
      guard.release().await?;
    }
    if run.pid.is_none() {
      return Ok(StopResult { run_id: run_id.to_string(), stop_requested: true, outcome: None });
    }
    self.follow_through_stop(session_id, &run).await
  }

  /// Append one durable stop fact while the caller holds the shared control lock.
  pub async fn append_stop_request_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
    request_id: &str,
  ) -> StoreResult<bool> {
    self.require_control_guard(guard)?;
    let facts = self.node_state(session_id)?;
    self
      .append_stop_request_with_facts_locked(guard, session_id, run_id, request_id, &facts.runs)
      .await
  }

  async fn append_stop_request_with_facts_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
    request_id: &str,
    facts: &RunFacts,
  ) -> StoreResult<bool> {
    self.require_control_guard(guard)?;
    if facts.terminal_outcome(run_id)?.is_some() {
      return Ok(false);
    }
    self.write_stop_request_fact_locked(guard, session_id, run_id, request_id, facts).await
  }

  /// Reconcile a durable stop request after a restart.
  pub async fn reconcile_stop_request(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<StopResult> {
    // The answer may rest on a fact whose commit another operation still waits for.
    let since = self.refusals();
    let run = require_run(self, session_id, run_id)?;
    let facts = self.node_state(session_id)?;
    self.wait_written(since)?;
    if let Some(outcome) = facts.runs.terminal_outcome(run_id)? {
      return Ok(StopResult {
        run_id: run_id.to_string(),
        stop_requested: false,
        outcome: Some(outcome),
      });
    }
    if !facts.runs.stop_requested(run_id, None) {
      return Ok(StopResult { run_id: run_id.to_string(), stop_requested: false, outcome: None });
    }
    if run.pid.is_none() {
      return Ok(StopResult { run_id: run_id.to_string(), stop_requested: true, outcome: None });
    }
    self.follow_through_stop(session_id, &run).await
  }

  async fn follow_through_stop(
    &self,
    session_id: &str,
    run: &RunRecord,
  ) -> StoreResult<StopResult> {
    let pid = run.pid.expect("a launched run has a pid");
    let raw_pid = i32::try_from(pid).map_err(|error| StoreError::new(error.to_string()))?;
    let process_group = Pid::from_raw(raw_pid);
    let home = &self.cfg.charliebot_home;
    let mut exited = match stop_target(run, home)? {
      StopTarget::Signal => false,
      StopTarget::Exited => true,
      StopTarget::Left => {
        return Ok(StopResult { run_id: run.id.clone(), stop_requested: true, outcome: None });
      }
    };
    if !exited {
      match killpg(process_group, Signal::SIGTERM) {
        Ok(()) => exited = wait_for_exit(pid, STOP_EXIT_WAIT).await,
        Err(Errno::ESRCH) => exited = !validate_stop_identity(run)?,
        Err(error) => {
          return Err(StoreError::new(format!(
            "signalling run {} with SIGTERM failed: {error}",
            run.id
          )));
        }
      }
    }
    if !exited {
      exited = match stop_target(run, home)? {
        StopTarget::Signal => false,
        StopTarget::Exited => true,
        StopTarget::Left => {
          return Ok(StopResult { run_id: run.id.clone(), stop_requested: true, outcome: None });
        }
      };
    }
    if !exited {
      match killpg(process_group, Signal::SIGKILL) {
        Ok(()) => exited = wait_for_exit(pid, STOP_KILL_EXIT_WAIT).await,
        Err(Errno::ESRCH) => exited = !validate_stop_identity(run)?,
        Err(error) => {
          return Err(StoreError::new(format!(
            "signalling run {} with SIGKILL failed: {error}",
            run.id
          )));
        }
      }
    }
    if exited {
      self.record_finish(session_id, &run.id, RunOutcome::new(RunOutcomeKind::Interrupted)).await?;
      let facts = self.node_state(session_id)?;
      let outcome = facts.runs.terminal_outcome(&run.id)?;
      return Ok(StopResult { run_id: run.id.clone(), stop_requested: true, outcome });
    }
    Ok(StopResult { run_id: run.id.clone(), stop_requested: true, outcome: None })
  }

  pub(crate) fn write_run_record(&self, session_id: &str, run: &RunRecord) -> StoreResult<()> {
    require_session_match(session_id, run)?;
    let path = self.run_metadata_path(session_id, &run.id);
    let key = DocKey::Run(session_id.to_string(), run.id.clone());
    // Held until the record job is queued below.
    let _writing = self.owed.writing(&key);
    let text = off_worker(|| -> StoreResult<String> {
      #[cfg(any(test, feature = "write-faults"))]
      self.fail_run_record_write(run, &path)?;
      let parent = path.parent().expect("run metadata path has a parent");
      fs::create_dir_all(parent).map_err(|error| path_error(parent, error))?;
      let text = run_record_text(run);
      fsutil::atomic_write_text_observed(&path, &text, self.owed.doc_observer(key))
        .map_err(|error| path_error(&path, error))?;
      Ok(text)
    })?;
    // The record job queues under the caller's lock, before it is freed; a mark the file cannot give
    // keeps the note.
    if let Some(mark) = self.file_mark_for_job(&path) {
      self.queue_state_run(session_id, &run.id, text.clone(), mark);
    } else {
      self.note_state_run(session_id, &run.id);
    }
    // The listing keeps what a read of the file gives.
    let record: RunRecord = serde_json::from_str(&text).expect("a written run record parses");
    let written = record.clone();
    self.held_run_lists.write(session_id, record, || self.session_records_gen.bump(session_id));
    self.newest_backends.wrote(session_id, &written);
    // History checks the global generation first, so publish it after the session is stale.
    self.records_generation.fetch_add(1, Ordering::Release);
    Ok(())
  }
}

fn read_run_path(path: &Path) -> StoreResult<Option<RunRecord>> {
  match read_run_record_file(path) {
    Ok(record) => Ok(Some(record)),
    Err(MetadataReadError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(MetadataReadError::Io(error)) => Err(path_error(path, error)),
    Err(error) => {
      Err(StoreError::new(format!("run metadata unreadable at {}: {error}", path.display())))
    }
  }
}

fn read_directory(path: &Path, missing_is_empty: bool) -> StoreResult<Vec<DirEntry>> {
  let entries = match fs::read_dir(path) {
    Ok(entries) => entries,
    Err(error) if missing_is_empty && error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(path_error(path, error)),
  };
  entries.map(|entry| entry.map_err(|error| path_error(path, error))).collect()
}

fn require_session_match(session_id: &str, run: &RunRecord) -> StoreResult<()> {
  if run.session_id != session_id {
    return Err(StoreError::new(format!(
      "run record session_id {:?} does not match requested session {:?}",
      run.session_id, session_id
    )));
  }
  Ok(())
}

/// The task-tree run-miss sentence (API: 404 detail).
pub fn run_not_found_in_task_text(run_id: &str, session_id: &str) -> String {
  format!("run {run_id} not found in task {session_id}")
}

fn require_run(store: &Store, session_id: &str, run_id: &str) -> StoreResult<RunRecord> {
  store
    .read_run_sync(session_id, run_id)?
    .ok_or_else(|| StoreError::not_found(run_not_found_in_task_text(run_id, session_id)))
}

/// The run's run_finished facts in log order.
fn finish_facts<'a, T: AsRef<ChatEvent>>(
  events: &'a [T],
  run_id: &'a str,
) -> impl DoubleEndedIterator<Item = &'a ChatEvent> {
  events.iter().filter_map(move |event| {
    let event = event.as_ref();
    (event.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_FINISHED)
      && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run_id))
    .then_some(event)
  })
}

pub(crate) fn event_input_ids(event: &ChatEvent) -> Vec<String> {
  event
    .get(event_types::INPUT_EVENT_IDS)
    .and_then(CompactValue::as_array)
    .map(|values| values.iter().filter_map(CompactValue::as_str).map(str::to_string).collect())
    .unwrap_or_default()
}

/// The outcome of the run's last run_finished fact. None when the run has no finish fact or its last one carries no
/// outcome. An outcome string outside the known set is an error.
pub fn terminal_outcome<T: AsRef<ChatEvent>>(
  events: &[T],
  run_id: &str,
) -> StoreResult<Option<RunOutcomeKind>> {
  let event = finish_facts(events, run_id).next_back();
  match event.and_then(|event| event.get("outcome")).and_then(CompactValue::as_str) {
    None => Ok(None),
    Some(value) => RunOutcomeKind::parse(value).map(Some).ok_or_else(|| {
      StoreError::new(format!("run {run_id} has unknown terminal outcome {value:?}"))
    }),
  }
}

/// Whether a durable `run_stop_requested` fact exists for the run, and for one request id when one is given. This is
/// the pure fact scan behind the stop checks. The task tree reads the same facts through it.
pub fn stop_requested_in_events<T: AsRef<ChatEvent>>(
  events: &[T],
  run_id: &str,
  request_id: Option<&str>,
) -> bool {
  events.iter().any(|event| {
    let event = event.as_ref();
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_STOP_REQUESTED)
      && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
      && request_id.is_none_or(|request_id| {
        event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
      })
  })
}

async fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
  let deadline = Instant::now() + timeout;
  while Instant::now() < deadline {
    if proc_identity::read_pid_stat(pid).is_none_or(|stat| stat.has_ended()) {
      return true;
    }
    tokio::time::sleep(STOP_EXIT_POLL).await;
  }
  false
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;
  use tempfile::TempDir;

  use crate::store::test_support::make_test_store;

  mod unknown_fields;

  /// A held listing answers the session's run-record reads without a file read, and a run-record write puts the record
  /// in it. The end of the hold sends every read back to disk.
  #[tokio::test]
  async fn a_held_listing_answers_reads_and_takes_each_write_until_the_hold_ends() {
    let (_home, store) = make_test_store();
    let run = |id: &str| {
      serde_json::from_value::<RunRecord>(json!({"id": id, "session_id": "synthetic"})).unwrap()
    };
    let ids = |store: &Store| {
      store
        .list_run_records_sync("synthetic")
        .unwrap()
        .into_iter()
        .map(|run| run.id)
        .collect::<Vec<_>>()
    };
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, "synthetic", run("run-a"), None).await.unwrap();

    let hold = store.hold_session_run_lists("synthetic");
    assert_eq!(ids(&store), ["run-a"], "the hold's first listing reads the disk and is kept");
    let reads = store.run_record_read_count();
    assert_eq!(ids(&store), ["run-a"]);
    assert_eq!(
      store.read_run_sync("synthetic", "run-a").unwrap().map(|run| run.id).as_deref(),
      Some("run-a")
    );
    assert_eq!(store.run_record_read_count(), reads, "a held listing reads no file");

    store.register_run_locked(&guard, "synthetic", run("run-b"), None).await.unwrap();
    assert_eq!(ids(&store), ["run-a", "run-b"], "a write updates the held listing");
    store
      .claim_input_events_locked(&guard, "synthetic", "run-b", &["input-a".to_string()])
      .unwrap();
    assert_eq!(
      store.read_run_sync("synthetic", "run-b").unwrap().unwrap().input_event_ids,
      ["input-a"]
    );
    assert_eq!(
      store.run_record_read_count(),
      reads,
      "a registration and a claim read no kept record"
    );

    drop(hold);
    let reads = store.run_record_read_count();
    assert_eq!(ids(&store), ["run-a", "run-b"]);
    assert!(store.run_record_read_count() > reads, "the end of the hold sends reads back to disk");
  }

  #[test]
  fn test_event_line_round_trips_the_event() {
    let event = json!({
      "type": "assistant",
      "message": {"content": [{"type": "text", "text": "概要 — 100% done"}], "usage": {"input_tokens": 10}},
      "timestamp": "2026-09-11T00:00:00+00:00",
    });
    let line = event_line(&event);
    assert_eq!(serde_json::from_slice::<Value>(&line).expect("the line is JSON"), event);
  }

  /// A run metadata file holding `text` in a fresh temporary directory.
  fn run_metadata_with(text: &[u8]) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join(RUN_METADATA_NAME);
    std::fs::write(&path, text).expect("write the run metadata file");
    (dir, path)
  }

  #[test]
  fn read_run_metadata_reports_a_missing_file_by_kind_and_a_bad_file_as_a_failure() {
    let (dir, path) = run_metadata_with(br#"{"id": "run-a"}"#);
    let value = read_run_metadata(&path).unwrap();
    assert_eq!(value["id"], "run-a");

    let missing = read_run_metadata(&dir.path().join("absent")).unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);

    let (_dir, bad) = run_metadata_with(b"{not json");
    let error = read_run_metadata(&bad).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "key must be a string at line 1 column 2");
  }

  #[test]
  fn read_run_record_file_reports_a_missing_file_by_kind_and_decodes_a_record() {
    let (dir, path) = run_metadata_with(br#"{"id": "run-a", "session_id": "session-a"}"#);
    let record = read_run_record_file(&path).unwrap();
    assert_eq!(record.id, "run-a");
    assert_eq!(record.kind, RunKind::Work);

    let missing = read_run_record_file(&dir.path().join("absent")).unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);

    let (_dir, bad) = run_metadata_with(b"[1]");
    let error = read_run_record_file(&bad).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
  }

  #[test]
  fn write_run_metadata_writes_the_style_the_caller_names() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join(RUN_METADATA_NAME);
    let record = json!({"id": "run-a", "session_id": "s", "kind": "manager_turn"});

    write_run_metadata(&path, &record, &charliebot_core::text_repr::DEFAULT_JSON).unwrap();
    assert_eq!(
      std::fs::read_to_string(&path).unwrap(),
      "{\"id\": \"run-a\", \"session_id\": \"s\", \"kind\": \"manager_turn\"}"
    );

    write_run_metadata(&path, &record, &RUN_MODEL_JSON).unwrap();
    assert_eq!(
      std::fs::read_to_string(&path).unwrap(),
      "{\n  \"id\": \"run-a\",\n  \"session_id\": \"s\",\n  \"kind\": \"manager_turn\"\n}"
    );
  }

  #[test]
  fn run_facts_retain_one_outcome_and_request_set_per_run() {
    let events = [
      json!({"type": "run_finished", "run_id": "run-a", "outcome": "success"}),
      json!({"type": "run_finished", "run_id": "run-b", "outcome": "future-outcome"}),
      json!({"type": "run_stop_requested", "run_id": "run-a", "request_id": "request-a"}),
      json!({"type": "run_stop_requested", "run_id": "run-a"}),
      json!({"type": "run_launch_withheld", "run_id": "run-b", "reason": "closed task"}),
    ];
    let mut facts = RunFacts::default();
    for event in &events {
      facts.observe(&ChatEvent::from_value(event));
    }

    assert_eq!(facts.outcomes.len(), 2, "one last outcome is retained per run");
    assert_eq!(facts.stop_requests.len(), 1, "one request set is retained per stopped run");
    assert_eq!(
      facts.stop_requests["run-a"].len(),
      2,
      "the set preserves both request identity forms"
    );
    assert!(facts.has_unknown_outcome());
    assert!(facts.stop_requested("run-a", None));
    assert!(facts.stop_requested("run-a", Some("request-a")));
    assert!(!facts.stop_requested("run-a", Some("other-request")));
  }

  #[test]
  fn run_facts_memo_keeps_the_sixty_four_list_bound() {
    let mut memo = RunFactsMemo::default();
    let mut first_identity = None;
    let mut first_events = None;
    let mut newest_identity = None;
    for generation in 1..=65 {
      let identity = Arc::new(());
      let events = Arc::new(vec![Arc::new(json!({"generation": generation}).into())]);
      if generation == 1 {
        first_identity = Some(Arc::clone(&identity));
        first_events = Some(Arc::clone(&events));
      }
      newest_identity = Some(Arc::clone(&identity));
      memo.insert(CachedRunFacts {
        identity,
        events,
        covered: 1,
        facts: Arc::new(RunFacts::default()),
      });
    }

    assert_eq!(memo.len(), 64, "the memo retains no more than Python's run-facts bound");
    assert!(memo.get(&first_identity.expect("first list identity was recorded")).is_none());
    assert_eq!(
      Arc::strong_count(&first_events.expect("first event list was recorded")),
      1,
      "evicting a list releases the memo's strong reference"
    );
    assert!(memo.get(&newest_identity.expect("newest list identity was recorded")).is_some());
  }

  #[test]
  fn run_facts_memo_keys_the_list_identity_and_retains_the_current_list() {
    let mut memo = RunFactsMemo::default();
    let identity = Arc::new(());
    let events = Arc::new(vec![Arc::new(json!({"type": "user", "content": "first"}).into())]);
    memo.insert(CachedRunFacts {
      identity: Arc::clone(&identity),
      events: Arc::clone(&events),
      covered: 4,
      facts: Arc::new(RunFacts::default()),
    });
    assert_eq!(
      Arc::strong_count(&events),
      2,
      "the entry retains the event list like Python's memo"
    );

    let appended = Arc::new(vec![
      events[0].clone(),
      Arc::new(json!({"type": "agent_message", "content": "second"}).into()),
    ]);
    memo.refresh_events(&identity, Arc::clone(&appended));
    let hit = memo.get(&identity).expect("an append preserves the list identity");
    assert_eq!(hit.covered, 4, "the memo keeps its suffix cursor across an append");
    assert!(Arc::ptr_eq(&hit.events, &appended), "the memo retains the appended list contents");

    assert!(memo.get(&Arc::new(())).is_none(), "a replacement list has a different identity");
  }

  #[test]
  fn run_record_keeps_field_order_and_the_fields_it_does_not_know() {
    let record = RunRecord {
      charliebot_home: None,
      id: "run-a".to_string(),
      session_id: "session-a".to_string(),
      kind: RunKind::Work,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: None,
      model: None,
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      output_keys: Vec::new(),
      extra: Map::new(),
    };
    let value = serde_json::to_value(&record).unwrap();
    let rendered = text_repr::model_json_dumps(&value, &RUN_MODEL_JSON);
    let keys = value.as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>();
    assert_eq!(
      keys,
      [
        "id",
        "session_id",
        "kind",
        "input_event_ids",
        "task_spec_hash",
        "task_spec_ref",
        "prompt_snapshot_ref",
        "retry_of_run_id",
        "review_of_run_id",
        "backend",
        "model",
        // The serialized key the file's readers import, so this list fails when the two drift apart.
        NATIVE_SESSION_ID_FIELD,
        "pid",
        "pid_start",
        "started_at",
        "ended_at",
        "exit_code",
        "repo_path",
        "base_branch",
        "branch_name",
        "worktree_path",
        "sequence_ref",
        "raw_log_ref",
        "events_ref",
        "result_ref",
      ]
    );
    assert!(rendered.starts_with(
      "{\n  \"id\": \"run-a\",\n  \"session_id\": \"session-a\",\n  \"kind\": \"work\""
    ));
    // A field a newer release wrote is kept in `extra`, so a rolled-back server keeps every run's record.
    let mut kept = record.clone();
    kept.extra.insert("extra".to_string(), json!(true));
    assert_eq!(
      serde_json::from_str::<RunRecord>(
        &rendered.replace("\"result_ref\": null", "\"result_ref\": null,\n  \"extra\": true")
      )
      .unwrap(),
      kept
    );
  }

  #[test]
  fn stable_run_cursor_round_trips_the_boundary() {
    let record = RunRecord {
      charliebot_home: None,
      id: "run-a".to_string(),
      session_id: "session-a".to_string(),
      kind: RunKind::Work,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: None,
      model: None,
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: Some(UtcDateTime::parse("2025-02-03T04:05:06.123456Z").unwrap()),
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      output_keys: Vec::new(),
      extra: Map::new(),
    };
    let boundary = (record.started_at.unwrap(), "run-a".to_string());
    let ascending = run_cursor(&record, RunOrder::Ascending);
    assert_eq!(decode_run_cursor(&ascending).unwrap(), (boundary.clone(), RunOrder::Ascending));
    let descending = run_cursor(&record, RunOrder::Descending);
    assert_eq!(decode_run_cursor(&descending).unwrap(), (boundary, RunOrder::Descending));
  }

  /// The strict read: a missing file is the caller's no-events decision. A blank line or a line that is not JSON
  /// fails the read with that line's parse error. A value that is not an object is still a value.
  #[test]
  fn read_event_values_reports_a_missing_file_and_fails_a_bad_line() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let missing = read_event_values(&path).unwrap_err();
    assert!(
      matches!(missing, EventReadError::Io(ref error) if error.kind() == ErrorKind::NotFound)
    );

    fs::write(&path, "{\"type\":\"system\"}\n\n[1, 2]\n").unwrap();
    let error = read_event_values(&path).unwrap_err();
    let EventReadError::Json(error) = error else {
      panic!("a blank line is a parse error, not an io error")
    };
    assert!(error.to_string().contains("EOF while parsing a value"), "{error}");

    fs::write(&path, "{\"type\":\"system\"}\n[1, 2]\n").unwrap();
    let events = read_event_values(&path).unwrap();
    assert_eq!(events, [serde_json::json!({"type": "system"}), serde_json::json!([1, 2])]);
  }

  /// The lossy line read: each invalid byte becomes U+FFFD, and the lines keep their count.
  #[test]
  fn read_event_lines_lossy_replaces_an_invalid_byte() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    fs::write(&path, b"{\"text\": \"ok\xff\"}\n{\"type\": \"system\"}\n").unwrap();
    let lines = read_event_lines_lossy(&path).unwrap();
    assert_eq!(lines, ["{\"text\": \"ok\u{fffd}\"}", "{\"type\": \"system\"}"]);
    assert!(matches!(read_event_lines_lossy(&path.with_extension("absent")).unwrap_err(),
      EventReadError::Io(error) if error.kind() == ErrorKind::NotFound));
  }
}
