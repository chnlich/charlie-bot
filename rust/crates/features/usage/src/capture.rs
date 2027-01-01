use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::{
  RESULT, USAGE_CACHE_READ_INPUT_TOKENS, USAGE_CACHED_INPUT_TOKENS, USAGE_INPUT_TOKENS,
  USAGE_OUTPUT_TOKENS,
};
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::text_repr::is_truthy;
use charliebot_core::{io_ledger, parallel_walk, paths};
use charliebot_services::RuntimeHooks;
use charliebot_services::log_vanished::LogVanished;
use charliebot_services::usage::{
  CODEX_TURN_COMPLETED, NativeCacheRead, NativeInput, NativeScope, RecordKind, UsageSource,
  UsageSourceImpl, file_signature,
};
use charliebot_store::layout;
use charliebot_store::metadata::read_metadata_object;
use charliebot_store::run_logs as run_log_files;
use charliebot_store::run_records::{
  ENDED_AT_FIELD, RAW_LOG_NAME, RUN_EVENTS_NAME, STARTED_AT_FIELD,
};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::capture_cache::split_captured;
use crate::capture_phases::CapturePhases;
use crate::count::Count;
use crate::ledger::{StoredRecord, UsageLedger, clock_stamp, default_ledger_path};
use crate::ndjson;
use crate::page_snapshot;
use crate::record_id::{MASTER_PREFIX, RUN_PREFIX, THREAD_PREFIX};
use crate::run_fields::{
  CHARLIE_BOT_SOURCE, LiveSessions, Verdict, admitted, as_object, backend_source, backend_verdict,
  bare_model, cache_write_1h_of_counts, count, is_type, last_result, metadata_read_error, run_id,
  run_logs_only, run_markers, run_metadata, run_session_ids, session_text, sorted_ids, text_value,
  thread_row_model, truthy_string, usage_counts, usage_object, verdict_counts,
};
use crate::run_split;
use crate::run_stamp::{RunStamp, archived};

const CLC_MASTER_ACCOUNT: &str = "clc-master";
/// The charlie-code CLI's cache-hit count in a result's usage, a part of its input count.
const CACHED_TOKENS: &str = "cached_tokens";
const THREAD_MARKERS: [&[u8]; 3] = [b"\"assistant\"", b"\"type\": \"result\"", b"\"session_id\""];
const MASTER_MARKERS: [&[u8]; 2] = [b"\"type\": \"context\"", b"\"type\": \"result\""];
/// The log event for a run that a capture could not read. The capture goes on to the other runs.
const RUN_CAPTURE_FAILED_EVENT: &str = "usage_run_capture_failed";
pub fn capture_usage(
  ledger: &mut UsageLedger,
  host: &str,
  sessions_dir: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<Vec<(String, usize)>> {
  capture_timed(ledger, host, sessions_dir, config, registry, &mut CapturePhases::start())
}

fn capture_timed(
  ledger: &mut UsageLedger,
  host: &str,
  sessions_dir: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  phases: &mut CapturePhases,
) -> anyhow::Result<Vec<(String, usize)>> {
  let sources = registry.usage_sources().collect::<Vec<_>>();
  if sources.is_empty() {
    bail!("no usage source is registered: the entry point must call registrations.register_all()");
  }
  let captured = ledger.captured_sigs(host)?;
  page_snapshot::batch_storing_snapshot(ledger, host, phases, |ledger, phases| {
    phases.open_ms = phases.lap();
    let mut written = Vec::new();
    for source in sources {
      let Some(implementation) = source.implementation.as_ref() else {
        continue;
      };
      let ops = implementation.ops();
      if ops.logs && ops.read {
        let count =
          capture_source(ledger, host, config, source, implementation.as_ref(), &captured);
        let elapsed = phases.lap();
        phases.transcripts_ms.push((source.name, elapsed));
        written.push((source.name.to_string(), count?));
      }
    }
    let charliebot_count =
      capture_charliebot(ledger, host, sessions_dir, config, registry, &captured);
    phases.charliebot_logs_ms = phases.lap();
    let charliebot_count = charliebot_count?;
    let run_count = capture_runs(ledger, host, sessions_dir, config, registry, &captured, phases);
    phases.run_loop_ms += phases.lap();
    let run_count = run_count?;
    let count = charliebot_count + run_count;
    written.push((CHARLIE_BOT_SOURCE.to_string(), count));
    ledger.mark_capture_finished(host)?;
    Ok(written)
  })
}

pub fn capture_local(
  ledger: &mut UsageLedger,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<Vec<(String, usize)>> {
  capture_usage(ledger, &host_name()?, &config.sessions_dir(), config, registry)
}

/// The capture the usage-ledger scheduled handler runs: this host's sources into the default ledger.
pub(crate) fn capture_into_default_ledger(
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<Vec<(String, usize)>> {
  let mut phases = CapturePhases::start();
  let mut ledger = UsageLedger::open(default_ledger_path(&config.charliebot_home))?;
  let written = capture_timed(
    &mut ledger,
    &host_name()?,
    &config.sessions_dir(),
    config,
    registry,
    &mut phases,
  )?;
  let closed = ledger.close();
  phases.commit_ms += phases.lap();
  closed?;
  Ok(written)
}

/// This host's name, as the ledger keys its capture times.
pub fn host_name() -> anyhow::Result<String> {
  charliebot_core::hostname::os_name()?
    .into_string()
    .map_err(|hostname| anyhow!("hostname is not valid UTF-8: {}", hostname.to_string_lossy()))
}

pub fn capture_charliebot(
  ledger: &mut UsageLedger,
  host: &str,
  sessions_dir: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  captured: &BTreeMap<String, String>,
) -> anyhow::Result<usize> {
  let mut live = LiveSessions::default();
  let mut written = 0;
  for (kind, path, metadata) in charliebot_logs(sessions_dir)? {
    let signature = format!("p2:{}", file_signature(&metadata));
    let path_text =
      paths::utf8(&path).ok_or_else(|| anyhow!("path is not valid UTF-8: {}", path.display()))?;
    if captured.get(path_text) == Some(&signature) {
      continue;
    }
    let records = match kind {
      CharlieLogKind::Thread => thread_records(&path, config, registry, &mut live, true)?,
      CharlieLogKind::Master => master_records(&path, config, registry)?,
    };
    written += ledger.record_stored_file(host, path_text, &signature, &records, &clock_stamp())?;
  }
  Ok(written)
}

pub(crate) fn capture_runs(
  ledger: &mut UsageLedger,
  host: &str,
  sessions_dir: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  captured: &BTreeMap<String, String>,
  phases: &mut CapturePhases,
) -> anyhow::Result<usize> {
  let mut live = LiveSessions::default();
  let mut written = 0;
  let mut conversations = ConversationRuns::new(sessions_dir);
  let mut origins = None;
  let mut failed = Vec::new();
  let logs = run_logs(sessions_dir, captured, phases);
  phases.run_listing_ms = phases.lap();
  for (path, stamp) in logs? {
    let path_text =
      paths::utf8(&path).ok_or_else(|| anyhow!("path is not valid UTF-8: {}", path.display()))?;
    let signature = stamp.signature();
    let prior = captured.get(path_text).map(String::as_str);
    if prior == Some(&signature) {
      continue;
    }
    // Earlier captures used the same rule for both storage forms. Upgrade a matching
    // archive without decompressing it or touching the rows already attributed to it.
    if prior.is_some_and(|sig| stamp.matches_old_format(sig)) {
      ledger.record_stored_file(host, path_text, &signature, &[], &clock_stamp())?;
      continue;
    }
    let stat = stamp.stat;
    let legacy = prior.is_some_and(|sig| sig.strip_prefix("p2:").unwrap_or(sig) == stat);
    // A run whose record has no end time is still writing its log: the capture leaves it uncaptured without an
    // error, and a later fire records it once the record carries ended_at. A run that cannot be read stays
    // uncaptured the same way, but the capture fails at the end, naming each run that it could not read.
    let ended = run_metadata(&path)
      .and_then(|metadata| Ok(truthy_string(&metadata, ENDED_AT_FIELD)?.map(|_| metadata)));
    // Only an ended run reads the origins: the query scans the usage table.
    if legacy && origins.is_none() && matches!(ended, Ok(Some(_))) {
      phases.run_loop_ms += phases.lap();
      let lookup = ledger.run_origins(host);
      phases.run_origins_ms = phases.lap();
      origins = Some(lookup?);
    }
    let read = ended.and_then(|ended| {
      let Some(metadata) = ended else {
        return Ok(None);
      };
      if legacy {
        let backend = truthy_string(&metadata, "backend")?;
        let source =
          backend.as_deref().map(|id| backend_source(id, config, registry)).transpose()?.flatten();
        let existing = origins.as_ref().is_some_and(|paths| paths.contains(path_text));
        let revisit = match source.map(|s| s.name) {
          Some(charliebot_services::usage::DEVIN_SOURCE) => true,
          Some(charliebot_services::usage::CLAUDE_CODE_SOURCE) if !existing => {
            let events = ndjson::parse_marker_lines(&path, &run_markers())?;
            let whole = crate::run_parts::whole_run(&path, &events, &run_markers())?;
            crate::run_fields::result_objects(&whole)?.is_empty()
          }
          _ if !existing && prior == Some(&stat) => {
            let responses = ndjson::parse_marker_lines(&path, &[b"\"id\""])?;
            crate::acp_capture::run_counts(&path, &responses, false)?.is_some()
          }
          _ => false,
        };
        if !revisit {
          return Ok(Some(Vec::new()));
        }
      }
      run_file_records(&path, config, registry, &mut live, &mut conversations, ledger).map(Some)
    });
    let records = match read {
      Ok(Some(records)) => records,
      Ok(None) => continue,
      Err(error) => {
        let run = run_id(&path).unwrap_or("unknown");
        let error = error.context(format!("capturing run {run}"));
        tracing::error!(run = %run, error = %format!("{error:#}"), "{}", RUN_CAPTURE_FAILED_EVENT);
        failed.push(format!("{error:#}"));
        continue;
      }
    };
    written += run_split::record_run_file(
      ledger,
      host,
      &path,
      path_text,
      &signature,
      &records,
      &clock_stamp(),
    )?;
  }
  if !failed.is_empty() {
    bail!(
      "{} run(s) could not be captured; the other runs were recorded: {}",
      failed.len(),
      failed.join("; ")
    );
  }
  Ok(written)
}

/// The records a run's raw log holds: a Claude Code run that splits gives its per-call rows, and any other run gives
/// its own row. A run without a backend gives none.
pub(crate) fn run_file_records(
  path: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  live: &mut LiveSessions,
  conversations: &mut ConversationRuns,
  ledger: &UsageLedger,
) -> anyhow::Result<Vec<StoredRecord>> {
  let objects = ndjson::parse_marker_lines(path, &run_markers())?;
  let metadata = run_metadata(path)?;
  let backend = truthy_string(&metadata, "backend")?;
  if let Some(backend) = backend.as_deref()
    && let Some(calls) =
      run_split::claude_call_records(ledger, path, &objects, &metadata, backend, config, registry)?
  {
    return Ok(calls);
  }
  let record = backend
    .as_deref()
    .map(|backend| {
      run_record(&objects, &metadata, config, registry, backend, path, (live, conversations))
    })
    .transpose()?
    .flatten();
  Ok(record.into_iter().collect())
}

fn capture_source(
  ledger: &mut UsageLedger,
  host: &str,
  config: &CharlieBotConfig,
  source: &UsageSource,
  implementation: &dyn UsageSourceImpl,
  captured: &BTreeMap<String, String>,
) -> anyhow::Result<usize> {
  let mut written = 0;
  for (path, account) in
    implementation.logs(config).with_context(|| format!("listing {} usage logs", source.name))?
  {
    let path_text =
      paths::utf8(&path).ok_or_else(|| anyhow!("path is not valid UTF-8: {}", path.display()))?;
    let metadata = match fs::metadata(&path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        log_vanished(&path);
        continue;
      }
      Err(error) => return Err(error).with_context(|| format!("statting {}", path.display())),
    };
    let previous = captured.get(path_text);
    let stat_signature = file_signature(&metadata);
    if previous == Some(&stat_signature) {
      continue;
    }
    let (signature, records) =
      match implementation.read(&path, &account, previous.map(String::as_str)) {
        Ok(read) => read,
        Err(error) if error.downcast_ref::<LogVanished>().is_some() => {
          log_vanished(&path);
          continue;
        }
        Err(error) => {
          return Err(error)
            .with_context(|| format!("reading {} usage log {}", source.name, path.display()));
        }
      };
    if previous == Some(&signature) && records.is_empty() {
      continue;
    }
    written += ledger.record_file(host, path_text, &signature, &records)?;
  }
  Ok(written)
}

/// The event for a listed log that a disk sweep deleted before the capture reached it. The
/// capture skips the log and keeps the rows it recorded for it earlier.
fn log_vanished(path: &Path) {
  tracing::info!(path = %path.display(), "usage_log_vanished");
}

fn charliebot_logs(
  sessions_dir: &Path,
) -> anyhow::Result<Vec<(CharlieLogKind, PathBuf, Metadata)>> {
  let Some(sessions) = subdirs(sessions_dir)? else {
    return Ok(Vec::new());
  };
  let mut logs = Vec::new();
  for session in sessions {
    let containers: [(CharlieLogKind, PathBuf, LogPathFn); 2] = [
      (CharlieLogKind::Thread, layout::threads_dir(&session), thread_log),
      (CharlieLogKind::Master, layout::master_runs_dir(&session), master_log),
    ];
    for (kind, container, log_of) in containers {
      let Some(entries) = subdirs(&container)? else {
        continue;
      };
      for entry in entries {
        let path = log_of(&entry);
        // The plain path keys the ledger, so compressing a log re-records the same rows under the same key.
        // Its signature comes from the file that holds the bytes now.
        match run_log_files::stored_metadata(&path) {
          Ok(Some(metadata)) => logs.push((kind, path, metadata)),
          Ok(None) => {}
          Err(error) => return Err(error).with_context(|| format!("statting {}", path.display())),
        }
      }
    }
  }
  Ok(logs)
}

/// The mapping from a container entry's directory to the log file that holds its usage.
type LogPathFn = fn(&Path) -> PathBuf;

/// The event log of one thread directory.
fn thread_log(thread: &Path) -> PathBuf {
  layout::data_dir(thread).join(RUN_EVENTS_NAME)
}

/// The raw log of one master-run directory.
fn master_log(master_run: &Path) -> PathBuf {
  master_run.join(RAW_LOG_NAME)
}

/// The threads that list the run directories and stat their raw logs. The disk that serves them also serves user
/// messages under one request limit, so more threads would delay those.
const LISTING_THREADS: usize = 8;

/// The raw logs that may hold uncaptured usage, in the order of one thread walking the sessions and their runs. The
/// first error in that order fails the listing.
fn run_logs(
  sessions_dir: &Path,
  captured: &BTreeMap<String, String>,
  phases: &mut CapturePhases,
) -> anyhow::Result<Vec<(PathBuf, RunStamp)>> {
  let Some(sessions) = subdirs(sessions_dir)? else {
    return Ok(Vec::new());
  };
  let stat_calls = AtomicU64::new(0);
  let read_bytes = AtomicU64::new(0);
  let unreadable = AtomicBool::new(false);
  let count_reads = |work: &mut dyn FnMut()| {
    let before = io_ledger::thread_reads();
    work();
    match before.zip(io_ledger::thread_reads()) {
      Some((before, after)) => {
        read_bytes.fetch_add(after.0 - before.0, Ordering::Relaxed);
      }
      None => unreadable.store(true, Ordering::Relaxed),
    }
  };

  let listings = parallel_walk::map_on(LISTING_THREADS, &sessions, &count_reads, |session| {
    subdirs(&layout::runs_dir(session))
  });
  let mut paths = Vec::new();
  // Held until the runs listed before it are statted: an error among those comes first.
  let mut listing_error = None;
  for listing in listings {
    match listing {
      Ok(runs) => {
        paths.extend(runs.into_iter().flatten().map(|run| run.join(RAW_LOG_NAME)).filter(|path| {
          !paths::utf8(path).and_then(|key| captured.get(key)).is_some_and(|sig| archived(sig))
        }))
      }
      Err(error) => {
        listing_error = Some(error);
        break;
      }
    }
  }
  let stamps = parallel_walk::map_on(LISTING_THREADS, &paths, &count_reads, |path| {
    RunStamp::read_counted(path, &stat_calls)
  });
  phases.run_listing_stat_calls = stat_calls.into_inner();
  phases.run_listing_read_bytes = (!unreadable.into_inner()).then(|| read_bytes.into_inner());

  let mut logs = Vec::new();
  for (path, stamp) in paths.into_iter().zip(stamps) {
    match stamp {
      Ok(Some(stamp)) => logs.push((path, stamp)),
      Ok(None) => {}
      Err(error) => return Err(error).with_context(|| format!("statting {}", path.display())),
    }
  }
  listing_error.map_or(Ok(logs), Err)
}

pub(crate) fn subdirs(path: &Path) -> anyhow::Result<Option<Vec<PathBuf>>> {
  let entries = match fs::read_dir(path) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("listing {}", path.display())),
  };
  let mut dirs = Vec::new();
  for entry in entries {
    let entry = entry.with_context(|| format!("listing {}", path.display()))?;
    let file_type =
      entry.file_type().with_context(|| format!("reading entry under {}", path.display()))?;
    if file_type.is_dir() && !file_type.is_symlink() {
      dirs.push(entry.path());
    }
  }
  Ok(Some(dirs))
}

fn path_parts(path: &Path) -> anyhow::Result<Vec<String>> {
  let parts = path
    .components()
    .map(|component| {
      component
        .as_os_str()
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("path component is not valid UTF-8 in {}", path.display()))
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
  if parts.len() < 5 {
    bail!("{} does not have the expected usage-log path shape", path.display());
  }
  Ok(parts)
}

fn thread_records(
  path: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  live: &mut LiveSessions,
  require_1h_split: bool,
) -> anyhow::Result<Vec<StoredRecord>> {
  let Some(metadata) = thread_metadata(path)? else {
    return Ok(Vec::new());
  };
  let Some(backend) = truthy_string(&metadata, "backend")? else {
    return Ok(Vec::new());
  };
  let Some((verdict, source)) = backend_verdict(&backend, config, registry)? else {
    return Ok(Vec::new());
  };
  let lines = ndjson::parse_marker_lines(path, &THREAD_MARKERS)?;
  let mut results = Vec::new();
  let mut ids = HashSet::new();
  let mut start = 0;
  for (index, line) in lines.iter().enumerate() {
    let object = as_object(line, "thread event")?;
    if is_type(object, RESULT) {
      let calls = if source.name == charliebot_services::usage::CLAUDE_CODE_SOURCE {
        crate::run_calls::message_count(&lines[start..index])
      } else {
        None
      };
      results.push((object, calls));
      start = index + 1;
    } else if let Some(session) = session_text(object, "session_id") {
      ids.insert(session);
    }
  }
  if !admitted(verdict, source, &ids, live, config)? {
    return Ok(Vec::new());
  }
  let model = thread_row_model(&metadata, config, registry, &backend)?;
  let parts = path_parts(path)?;
  let session = &parts[parts.len() - 5];
  let thread = &parts[parts.len() - 3];
  let mut records = Vec::with_capacity(results.len());
  let indexed_results = results.into_iter().enumerate();
  for (index, (result, calls)) in indexed_results {
    let usage = usage_object(result.get("usage"))?;
    let (in_fresh, cache_write, cache_read, output, in_unsplit) = verdict_counts(usage, verdict)?;
    let record_id = format!("{THREAD_PREFIX}{session}/{thread}/{index}");
    let cache_write_1h = match cache_write_1h_of_counts(usage, cache_write, &record_id) {
      Err(error) if require_1h_split => return Err(error),
      split => split.unwrap_or(None),
    };
    let ts = text_value(result, "timestamp")?;
    let (in_fresh, cache_write) = split_captured(&model, &ts, in_fresh, cache_write, cache_read)
      .with_context(|| record_id.clone())?;
    let sessions = if verdict == Verdict::Native { Vec::new() } else { sorted_ids(&ids) };
    records.push(StoredRecord {
      calls,
      record_id,
      kind: if verdict == Verdict::Native { RecordKind::Native } else { RecordKind::Fallback },
      source: CHARLIE_BOT_SOURCE.to_string(),
      model: model.clone(),
      account: backend.clone(),
      ts,
      in_fresh,
      cache_write,
      cache_write_1h,
      cache_read,
      output,
      in_unsplit,
      sessions,
    });
  }
  Ok(records)
}

fn thread_metadata(path: &Path) -> anyhow::Result<Option<Map<String, Value>>> {
  let metadata_path = path
    .parent()
    .and_then(Path::parent)
    .ok_or_else(|| anyhow!("{} has no thread metadata path", path.display()))?
    .join(METADATA_FILE_NAME);
  match read_metadata_object(&metadata_path) {
    Ok(Some(object)) => Ok(Some(object)),
    Ok(None) => Err(anyhow!("{}: metadata is not an object", metadata_path.display())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(metadata_read_error(error, &metadata_path)),
  }
}

fn master_records(
  path: &Path,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<Vec<StoredRecord>> {
  let lines = ndjson::parse_marker_lines(path, &MASTER_MARKERS)?;
  let mut model = None;
  let mut last_result = None;
  for line in &lines {
    let object = as_object(line, "master event")?;
    if is_type(object, "context") {
      // The last truthy model wins, so a non-string model before a string one is never read as a name.
      if let Some(named) = object.get("model").filter(|named| is_truthy(*named)) {
        model = Some(named);
      }
    } else if is_type(object, RESULT) {
      last_result = Some(object);
    }
  }
  let (Some(model), Some(result)) = (model, last_result) else {
    return Ok(Vec::new());
  };
  let model = model.as_str().ok_or_else(|| anyhow!("master context model is not a string"))?;
  let usage = usage_object(result.get("usage"))?;
  let input = count(usage, USAGE_INPUT_TOKENS)?;
  let cached = count(usage, CACHED_TOKENS)?;
  let output = count(usage, USAGE_OUTPUT_TOKENS)?;
  let mut account = CLC_MASTER_ACCOUNT.to_string();
  for option in &config.backends.options {
    if option.model == model && run_logs_only(option, registry)? {
      account = option.id.clone();
      break;
    }
  }
  let parts = path_parts(path)?;
  let session = &parts[parts.len() - 5];
  let started = &parts[parts.len() - 2];
  let model = bare_model(model);
  let ts = SqlValue::Text(started.clone());
  let (in_fresh, cache_write) =
    split_captured(&model, &ts, input.sub(cached, "master cached tokens")?, Count::Int(0), cached)
      .with_context(|| format!("{MASTER_PREFIX}{session}/{started}"))?;
  Ok(vec![StoredRecord {
    calls: result_calls(&lines),
    record_id: format!("{MASTER_PREFIX}{session}/{started}"),
    kind: RecordKind::Native,
    source: CHARLIE_BOT_SOURCE.to_string(),
    model,
    account,
    ts,
    in_fresh,
    cache_write,
    cache_write_1h: Some(0),
    cache_read: cached,
    output,
    in_unsplit: Count::Int(0),
    sessions: Vec::new(),
  }])
}

fn result_calls(objects: &[Value]) -> Option<i64> {
  let mut results = objects.iter().filter(|line| line["type"] == RESULT).peekable();
  results.peek()?;
  results.try_fold(0_i64, |sum, line| {
    sum.checked_add(line.pointer("/usage/n_calls")?.as_i64().filter(|n| *n >= 0)?)
  })
}

fn run_record(
  objects: &[Value],
  metadata: &Map<String, Value>,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  backend: &str,
  path: &Path,
  state: (&mut LiveSessions, &mut ConversationRuns),
) -> anyhow::Result<Option<StoredRecord>> {
  let (live, conversations) = state;
  let id = run_id(path)?;
  let Some((verdict, source)) = backend_verdict(backend, config, registry)? else {
    return Ok(None);
  };
  // Only a fallback run writes cache tokens; the other verdicts carry a zero cache-write count.
  let mut calls = None;
  let mut cache_write_1h: Option<i64> = Some(0);
  let (in_fresh, cache_write, cache_read, output, kind, sessions) =
    if let Some((input, write, read, output, inferences)) = crate::acp_capture::run_counts(
      path,
      objects,
      source.name == charliebot_services::usage::DEVIN_SOURCE,
    )? {
      calls = inferences;
      let ids = run_session_ids(objects, metadata)?;
      if !admitted(verdict, source, &ids, live, config)? {
        return Ok(None);
      }
      let kind = if verdict == Verdict::Native { RecordKind::Native } else { RecordKind::Fallback };
      let sessions = if verdict == Verdict::Native { Vec::new() } else { sorted_ids(&ids) };
      (input, write, read, output, kind, sessions)
    } else {
      if verdict != Verdict::CodexRule {
        let whole = crate::run_parts::whole_run(path, objects, &run_markers())?;
        calls = if source.name == charliebot_services::usage::CLAUDE_CODE_SOURCE {
          crate::run_calls::message_count(&whole)
        } else {
          result_calls(&whole)
        };
      }
      match verdict {
        Verdict::Native => {
          let Some(result) = last_result(objects)? else {
            return Ok(None);
          };
          let usage = usage_object(result.get("usage"))?;
          let mut counts = native_counts(usage, source)?;
          if source.native_scope == NativeScope::Conversation
            && let Some((previous, previous_objects)) =
              conversations.previous(path, objects, metadata, source, config, registry)?
          {
            let result =
              last_result(&previous_objects)?.expect("previous returns a run with a result");
            let previous_counts = native_counts(usage_object(result.get("usage"))?, source)?;
            let pairs = counts.iter_mut().zip(previous_counts);
            for (current, prior) in pairs {
              if current.compare(prior).is_lt() {
                bail!(
                  "run {id} has a lower cumulative snapshot than predecessor run {}",
                  run_id(&previous)?
                );
              }
              *current = current.sub(prior, "cumulative usage")?;
            }
          }
          (counts[0], Count::Int(0), counts[1], counts[2], RecordKind::Native, Vec::new())
        }
        Verdict::CodexRule => {
          let Some((in_fresh, cache_read, output)) = turn_sums(objects)? else {
            return Ok(None);
          };
          let ids = run_session_ids(objects, metadata)?;
          if !admitted(verdict, source, &ids, live, config)? {
            return Ok(None);
          }
          (in_fresh, Count::Int(0), cache_read, output, RecordKind::Fallback, sorted_ids(&ids))
        }
        Verdict::Fallback => {
          let Some(result) = last_result(objects)? else {
            return Ok(None);
          };
          let usage = usage_object(result.get("usage"))?;
          let (in_fresh, cache_write, cache_read, output) = usage_counts(usage)?;
          cache_write_1h =
            cache_write_1h_of_counts(usage, cache_write, &format!("{RUN_PREFIX}{id}"))?;
          let ids = run_session_ids(objects, metadata)?;
          if !admitted(verdict, source, &ids, live, config)? {
            return Ok(None);
          }
          (in_fresh, cache_write, cache_read, output, RecordKind::Fallback, sorted_ids(&ids))
        }
      }
    };
  let model = thread_row_model(metadata, config, registry, backend)?;
  Ok(Some(StoredRecord {
    calls,
    record_id: format!("{RUN_PREFIX}{id}"),
    kind,
    source: CHARLIE_BOT_SOURCE.to_string(),
    model,
    account: backend.to_string(),
    ts: text_value(metadata, STARTED_AT_FIELD)?,
    in_fresh,
    cache_write,
    cache_write_1h,
    cache_read,
    output,
    in_unsplit: Count::Int(0),
    sessions,
  }))
}

/// The fresh input, cache reads and output in one native result snapshot.
fn native_counts(usage: &Map<String, Value>, source: &UsageSource) -> anyhow::Result<[Count; 3]> {
  let input = count(usage, USAGE_INPUT_TOKENS)?;
  let cache_field = match source.native_cache_read {
    NativeCacheRead::CachedTokens => CACHED_TOKENS,
    NativeCacheRead::CacheReadInputTokens => USAGE_CACHE_READ_INPUT_TOKENS,
  };
  let cache_read = count(usage, cache_field)?;
  let fresh = match source.native_input {
    NativeInput::Inclusive => input.sub(cache_read, "native run cached tokens")?,
    NativeInput::Exclusive => input,
  };
  Ok([fresh, cache_read, count(usage, USAGE_OUTPUT_TOKENS)?])
}

type ConversationIndex = HashMap<(String, String), Vec<(String, String, PathBuf)>>;

/// Indexes native conversations from run metadata, retaining paths even when their raw logs are missing.
pub(crate) struct ConversationRuns<'a> {
  sessions_dir: &'a Path,
  entries: Option<ConversationIndex>,
}

impl<'a> ConversationRuns<'a> {
  pub(crate) fn new(sessions_dir: &'a Path) -> Self {
    Self { sessions_dir, entries: None }
  }

  fn previous(
    &mut self,
    path: &Path,
    objects: &[Value],
    metadata: &Map<String, Value>,
    source: &UsageSource,
    config: &CharlieBotConfig,
    registry: &RuntimeHooks,
  ) -> anyhow::Result<Option<(PathBuf, Vec<Value>)>> {
    if self.entries.is_none() {
      let mut entries = ConversationIndex::new();
      for session in subdirs(self.sessions_dir)?.unwrap_or_default() {
        for run in subdirs(&layout::runs_dir(&session))?.unwrap_or_default() {
          let candidate = run.join(RAW_LOG_NAME);
          if !layout::run_metadata_path(&run).try_exists()?
            && run_log_files::stored_metadata(&candidate)?.is_none()
          {
            continue;
          }
          let meta = run_metadata(&candidate)?;
          let Some(backend) = truthy_string(&meta, "backend")? else { continue };
          let Some(candidate_source) = backend_source(&backend, config, registry)? else {
            continue;
          };
          if candidate_source.native_scope != NativeScope::Conversation {
            continue;
          }
          let mut ids = run_session_ids(&[], &meta)?;
          if ids.is_empty() && run_log_files::stored_metadata(&candidate)?.is_some() {
            ids = run_session_ids(&ndjson::parse_marker_lines(&candidate, &run_markers())?, &meta)?;
          }
          for id in ids {
            let candidate_id = run_id(&candidate)?;
            let started = truthy_string(&meta, STARTED_AT_FIELD)?
              .ok_or_else(|| anyhow!("run {} has no start time", candidate_id))?;
            entries.entry((candidate_source.name.to_string(), id)).or_default().push((
              started,
              run_id(&candidate)?.to_string(),
              candidate.clone(),
            ));
          }
        }
      }
      for runs in entries.values_mut() {
        runs.sort();
      }
      self.entries = Some(entries);
    }
    let ids = run_session_ids(objects, metadata)?;
    if ids.len() != 1 {
      bail!("run {} names {} conversations", run_id(path)?, ids.len());
    }
    let id = ids.into_iter().next().expect("one conversation id");
    let current_id = run_id(path)?;
    let runs = self
      .entries
      .as_ref()
      .expect("index built")
      .get(&(source.name.to_string(), id))
      .ok_or_else(|| anyhow!("run {} is absent from the conversation index", current_id))?;
    let mut index = runs
      .iter()
      .position(|(_, _, candidate)| candidate == path)
      .ok_or_else(|| anyhow!("run {} is absent from its conversation", current_id))?;
    while index > 0 {
      index -= 1;
      let candidate = runs[index].2.clone();
      let candidate_objects =
        ndjson::parse_marker_lines(&candidate, &run_markers()).with_context(|| {
          format!("reading predecessor run {}", run_id(&candidate).unwrap_or("unknown"))
        })?;
      if last_result(&candidate_objects)?.is_some() {
        return Ok(Some((candidate, candidate_objects)));
      }
    }
    Ok(None)
  }
}

fn turn_sums(objects: &[Value]) -> anyhow::Result<Option<(Count, Count, Count)>> {
  let mut totals = (Count::Int(0), Count::Int(0), Count::Int(0));
  let mut seen = false;
  for value in objects {
    let object = as_object(value, "run event")?;
    if !is_type(object, CODEX_TURN_COMPLETED) {
      continue;
    }
    seen = true;
    let usage = usage_object(object.get("usage"))?;
    let cached = count(usage, USAGE_CACHED_INPUT_TOKENS)?;
    let fresh = count(usage, USAGE_INPUT_TOKENS)?.sub(cached, "Codex cached tokens")?;
    totals.0 = totals.0.add(fresh, "Codex input tokens")?;
    totals.1 = totals.1.add(cached, "Codex cached tokens")?;
    totals.2 = totals.2.add(count(usage, USAGE_OUTPUT_TOKENS)?, "Codex output tokens")?;
  }
  Ok(seen.then_some(totals))
}

#[path = "backfill_calls.rs"]
mod backfill_calls;
pub use backfill_calls::backfill_calls;

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharlieLogKind {
  Thread,
  Master,
}
