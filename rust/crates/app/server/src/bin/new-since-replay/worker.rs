//! The worker-profile pieces of the replay: each run under `data/runs/` joins the scratch home once
//! an open passes its creation, its event log (plain or staged `.zst`) cuts at the open's timestamp,
//! and its `metadata.json` is patched to the state the open would have read — a run that had not
//! ended reads `pid: null`, the live queued shape. The worker's older pages are the transcript
//! projection's `slice_before` in its committed-message ordinal space, and `event_counts_as_new_since`
//! is the transcript-position predicate the bootstrap's `new_since_seen_count` counts by.

use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

use charliebot_core::event_types;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::proc_identity::PID_START_FIELD;
use charliebot_session_api::TranscriptEntry;
use charliebot_session_api::api::HAS_MORE_FIELD;
use charliebot_store::layout;
use charliebot_store::metadata::{
  EXIT_CODE_FIELD, MetadataReadError, OBSERVATION_FORCE_PUSH_START_SHA, read_metadata_value,
};
use charliebot_store::run_logs;
use charliebot_store::run_records::{
  ENDED_AT_FIELD, NATIVE_SESSION_ID_FIELD, OBSERVATION_EVENTS_REF, OBSERVATION_RAW_LOG_REF,
  OBSERVATION_RESULT_REF, RUN_TASK_SPEC_NAME, STARTED_AT_FIELD,
};
use charliebot_store::{CompactValue, SharedChatEvent};

use crate::shared::{
  EventFile, FilePlan, FileScan, SEEK_PAGE_MAX, link_into, materialize_span, message_is_new_row,
  project_messages, ts_key,
};

// ---------------------------------------------------------------------------
// Worker sessions: the runs under data/runs/
// ---------------------------------------------------------------------------

/// One run directory the replay manages: it joins the scratch home once an open passes `created_ts`, its
/// event log cuts at each open's timestamp, and its metadata is patched to the state the open would read.
pub(super) struct WorkerRun {
  /// The run's directory name under `data/runs/`.
  id: String,
  /// The real run directory the scratch one mirrors.
  real_dir: PathBuf,
  /// The real `metadata.json`, patched per open.
  metadata: Value,
  /// When the run came to exist, on the opens' microsecond clock: the task spec's write time, else the
  /// earliest file write in the directory, else 0 — always present.
  created_ts: u64,
  /// The run's event log, probed and cut like a chat event file.
  events: Option<WorkerRunLog>,
  /// The scratch run directory exists and its unmanaged files link through.
  prepared: bool,
}

/// A run's `events.jsonl`: the real stored file (plain or `.zst`) that a whole plan links, and the probed
/// event file whose source is the plain log itself or the staged decompression of its `.zst` sibling.
struct WorkerRunLog {
  /// The file that exists in the real run dir: `events.jsonl` or `events.jsonl.zst`.
  stored: PathBuf,
  /// The probed, maybe scanned event file.
  file: EventFile,
  plan: FilePlan,
  /// How many lines the spanning scratch file already holds.
  written: usize,
}

/// Inventory a worker session's runs and probe each run's event log. A `.zst` log is decompressed once into
/// the scratch home's `run-logs/` so the same probe/scan/cut machinery the chat files use applies to it; a
/// whole plan still links the real `.zst`, which the store's resolver reads exactly as the server does.
pub(super) fn prepare_worker_runs(
  real_runs: &Path,
  scratch_runs: &Path,
  stage_dir: &Path,
  sid: &str,
  first_open: u64,
  last_open: u64,
) -> Result<Vec<WorkerRun>, String> {
  fs::create_dir_all(scratch_runs)
    .map_err(|error| format!("{}: {error}", scratch_runs.display()))?;
  fs::create_dir_all(stage_dir).map_err(|error| format!("{}: {error}", stage_dir.display()))?;
  let mut runs = Vec::new();
  let entries = match fs::read_dir(real_runs) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(runs),
    Err(error) => return Err(format!("{}: {error}", real_runs.display())),
  };
  for entry in entries.flatten() {
    let run_dir = entry.path();
    // `file_type` does not follow links, so a `latest`-style symlink never reads as a run.
    if !entry.file_type().map_err(|error| error.to_string())?.is_dir() {
      continue;
    }
    let meta_file = layout::metadata_path(&run_dir);
    let metadata = match read_metadata_value(&meta_file) {
      Ok(value) => value,
      Err(MetadataReadError::Io(_)) => continue,
      Err(error) => return Err(format!("{}: {error}", meta_file.display())),
    };
    let id = entry.file_name().to_string_lossy().into_owned();
    let plain = run_dir.join(run_logs::RUN_EVENTS_NAME);
    // The stored file a whole plan links, and the file the probes and cuts read: the plain log itself,
    // or — for a compressed-only log — the staged decompression under the scratch home's run-logs/.
    let events = if plain.is_file() {
      Some(probe_run_log(plain.clone(), plain, first_open, last_open)?)
    } else {
      let compressed = run_logs::compressed_path(&plain);
      if compressed.is_file() {
        let staged = stage_dir.join(format!("{sid}-{id}.events.jsonl"));
        stage_run_log(&plain, &staged)?;
        Some(probe_run_log(compressed, staged, first_open, last_open)?)
      } else {
        None
      }
    };
    runs.push(WorkerRun {
      id,
      created_ts: run_created_ts(&run_dir),
      real_dir: run_dir,
      metadata,
      events,
      prepared: false,
    });
  }
  Ok(runs)
}

/// Probe one run's event log and fix its plan against the opens, exactly the chat files' rule: whole when
/// every line precedes the first open, absent when the first line follows the last, spanning otherwise.
fn probe_run_log(
  stored: PathBuf,
  source: PathBuf,
  first_open: u64,
  last_open: u64,
) -> Result<WorkerRunLog, String> {
  let mut file = EventFile::probe(&source, false)?;
  let plan = match (file.first_ts, file.last_ts) {
    (Some(_), Some(last)) if last <= first_open => FilePlan::Whole,
    (Some(first), _) if first > last_open => FilePlan::Absent,
    _ => FilePlan::Span,
  };
  if plan == FilePlan::Span {
    file.scan = Some(FileScan::read(&source, last_open)?);
  }
  Ok(WorkerRunLog { stored, file, plan, written: 0 })
}

/// Decompress a run's `.zst` event log into `staged`, the plain file the probes and cuts then read. Only a
/// compressed-only log reaches here — the caller checked the plain file is absent, so the store's resolver
/// opens the `.zst` exactly as the server does.
fn stage_run_log(plain: &Path, staged: &Path) -> Result<(), String> {
  let mut reader = run_logs::open(plain)
    .map_err(|error| format!("{}: {error}", plain.display()))?
    .ok_or_else(|| format!("{}: no stored run log", plain.display()))?;
  let mut sink = File::create(staged).map_err(|error| format!("{}: {error}", staged.display()))?;
  std::io::copy(&mut reader, &mut sink)
    .map_err(|error| format!("{}: {error}", staged.display()))?;
  Ok(())
}

/// When the run came to exist, on the opens' clock: the task spec's write time — pinned when the run is
/// reserved, before any launch — else the earliest file write in the directory, else 0.
fn run_created_ts(run_dir: &Path) -> u64 {
  let spec = run_dir.join(RUN_TASK_SPEC_NAME);
  if let Ok(metadata) = fs::metadata(&spec) {
    return mtime_micros(&metadata);
  }
  let mut earliest = u64::MAX;
  if let Ok(entries) = fs::read_dir(run_dir) {
    for entry in entries.flatten() {
      if let Ok(metadata) = entry.metadata()
        && metadata.is_file()
      {
        earliest = earliest.min(mtime_micros(&metadata));
      }
    }
  }
  if earliest == u64::MAX { 0 } else { earliest }
}

/// A file's mtime in the opens' microsecond clock.
fn mtime_micros(metadata: &Metadata) -> u64 {
  metadata
    .modified()
    .ok()
    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    .map_or(0, |duration| duration.as_micros() as u64)
}

/// Bring every existing run's scratch state to this open: create the run directory on first inclusion, cut
/// its event log at the open's timestamp, and rewrite its metadata to the state the open would read.
pub(super) fn materialize_worker_runs(
  runs: &mut [WorkerRun],
  scratch_session: &Path,
  open_ts: u64,
) -> Result<(), String> {
  let scratch_runs = layout::runs_dir(scratch_session);
  for run in runs.iter_mut() {
    if run.created_ts > open_ts {
      continue;
    }
    if !run.prepared {
      prepare_run_dir(run, &scratch_runs)?;
      run.prepared = true;
    }
    let scratch_run = scratch_runs.join(&run.id);
    if let Some(log) = run.events.as_mut() {
      let cutoff = match log.plan {
        FilePlan::Whole => log.file.line_count,
        FilePlan::Absent => 0,
        FilePlan::Span => log.file.scan.as_ref().map_or(0, |scan| scan.cutoff_at(open_ts)),
      };
      match log.plan {
        FilePlan::Whole => {
          let name = log.stored.file_name().expect("a stored run log has a name");
          link_into(&log.stored, &scratch_run.join(name));
        }
        FilePlan::Span => {
          let scan = log.file.scan.as_ref().expect("a spanning run log was scanned");
          materialize_span(
            &log.file,
            scan,
            &scratch_run.join(run_logs::RUN_EVENTS_NAME),
            cutoff,
            &mut log.written,
          )?;
        }
        FilePlan::Absent => {}
      }
    }
    write_run_metadata(run, &layout::metadata_path(&scratch_run), open_ts)?;
  }
  Ok(())
}

/// Create the scratch run directory and link every file the transcript does not manage: all but
/// `metadata.json` (patched per open) and the event logs (cut per open).
fn prepare_run_dir(run: &WorkerRun, scratch_runs: &Path) -> Result<(), String> {
  let scratch_run = scratch_runs.join(&run.id);
  fs::create_dir_all(&scratch_run)
    .map_err(|error| format!("{}: {error}", scratch_run.display()))?;
  let compressed_name = format!("{}{}", run_logs::RUN_EVENTS_NAME, run_logs::COMPRESSED_SUFFIX);
  if let Ok(entries) = fs::read_dir(&run.real_dir) {
    for entry in entries.flatten() {
      let name = entry.file_name();
      if name == METADATA_FILE_NAME
        || name == run_logs::RUN_EVENTS_NAME
        || name == compressed_name.as_str()
      {
        continue;
      }
      link_into(&entry.path(), &scratch_run.join(&name));
    }
  }
  Ok(())
}

/// The run metadata the open would have read. A run that had not ended by the open loses its end-state
/// fields and its pid — the display-state fold then answers the live queued shape instead of the attention
/// a dead pid would give, and no `run_end` event lands in the transcript. A run that had not launched
/// loses its launch-time fields too, so it sorts and reads as the queued record it was. Fields the open
/// already saw keep their real values.
fn patched_run_metadata(metadata: &Value, open_ts: u64) -> Value {
  let mut value = metadata.clone();
  let started = value[STARTED_AT_FIELD].as_str().and_then(ts_key);
  let ended = value[ENDED_AT_FIELD].as_str().and_then(ts_key);
  let claimed = value["claimed_at"].as_str().and_then(ts_key);
  if !ended.is_some_and(|ts| ts <= open_ts) {
    for key in [
      ENDED_AT_FIELD,
      EXIT_CODE_FIELD,
      "error",
      OBSERVATION_EVENTS_REF,
      OBSERVATION_RAW_LOG_REF,
      OBSERVATION_RESULT_REF,
      "pid",
      PID_START_FIELD,
    ] {
      value[key] = Value::Null;
    }
  }
  if !started.is_some_and(|ts| ts <= open_ts) {
    for key in [
      STARTED_AT_FIELD,
      NATIVE_SESSION_ID_FIELD,
      "work_commits",
      "review_start_sha",
      OBSERVATION_FORCE_PUSH_START_SHA,
    ] {
      value[key] = Value::Null;
    }
  }
  // A claim binds the run's inputs when it lands, so one stamped past the open had not happened: the record
  // the open read held no claim stamp and no bound inputs. A record without the stamp keeps its fields — the
  // claim time is unknowable, and the ids may predate the field's existence.
  if claimed.is_some_and(|ts| ts > open_ts) {
    value["claimed_at"] = Value::Null;
    value[event_types::INPUT_EVENT_IDS] = json!([]);
  }
  if value["held_since"].as_str().and_then(ts_key).is_some_and(|ts| ts > open_ts) {
    value["held_since"] = Value::Null;
  }
  value
}

/// Write the open's patched run `metadata.json`, skipping the write when the scratch file already holds it —
/// an unchanged file keeps its mtime, so the transcript memo answers the same signature it answered before.
fn write_run_metadata(run: &WorkerRun, meta_path: &Path, open_ts: u64) -> Result<(), String> {
  let value = patched_run_metadata(&run.metadata, open_ts);
  let text = serde_json::to_string(&value).map_err(|error| error.to_string())?;
  if fs::read_to_string(meta_path).ok().as_deref() == Some(text.as_str()) {
    return Ok(());
  }
  fs::write(meta_path, text).map_err(|error| format!("{}: {error}", meta_path.display()))
}

/// Whether a transcript event renders one of the rows the marker counts — the same set
/// `detail::bootstrap_payload::counts_as_new_since` names, checked on the compact event the worker
/// transcript holds.
pub(super) fn event_counts_as_new_since(event: &SharedChatEvent) -> bool {
  matches!(
    event.get("type").and_then(CompactValue::as_str),
    Some(
      event_types::WEB_REPLY
        | event_types::WEB_REPLY_NOTICE
        | event_types::ERROR
        | event_types::ASSISTANT_ERROR
        | event_types::RUN_ERROR
    )
  )
}

/// The worker session's older pages: `slice_before` slices the transcript projection's committed messages
/// at the message ordinal the page's cursor counts, with the seek's whole-transcript ask clamped to the
/// route's page size. Each page's `has_more` is the projection's own flag, which the page hands
/// `setHasMoreOlder`.
pub(super) fn worker_older_pages(
  transcript: &TranscriptEntry,
  oldest_ordinal: usize,
  has_more: bool,
  last_seen: u64,
  count: u64,
  indices: &mut HashSet<u64>,
  mut fresh: u64,
) -> Result<Vec<Value>, String> {
  let mut pages = Vec::new();
  let mut before = oldest_ordinal;
  let mut more = has_more;
  let limit = transcript.projection.event_count().clamp(1, SEEK_PAGE_MAX);
  while more && fresh < count {
    let (page_messages, next_before, page_has_more) =
      transcript.projection.slice_before(before, limit);
    if next_before >= before && page_has_more {
      return Err("a worker older page does not move below its cursor".to_string());
    }
    let projected = project_messages(Some(&page_messages));
    for message in &projected {
      if !message_is_new_row(message, last_seen) {
        continue;
      }
      let index = message[event_types::EVENT_INDEX].as_u64().expect("a new row carries its index");
      if indices.insert(index) {
        fresh += 1;
      }
    }
    more = page_has_more;
    before = next_before;
    pages.push(json!({"messages": projected, HAS_MORE_FIELD: page_has_more}));
  }
  Ok(pages)
}
