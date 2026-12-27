//! Replays recorded session opens through the "new since your last visit" marker's inputs.
//!
//! For every open in an `opens_join.json` recording, the tool rebuilds the bootstrap payload the page would have
//! served at that moment: the session's archive files and live `chat_events.jsonl` are truncated at the open's
//! timestamp inside a scratch home whose every other entry links to the real home, the scratch `metadata.json`
//! carries the `last_seen_seq` the read path would have left, and the store's own `build_bootstrap_payload`
//! produces the message window, the `older_for_you` rows, `has_more` and `new_since_seen_count` exactly as the
//! server computed them. Each open's record — the window messages, the older rows, `has_more`, the server's new
//! count and the newest event index the page could have reported — goes to a JSONL file that
//! `dev/new-since-visit-replay/replay.mjs` feeds to the page's real `Chat.NewSince.spec` and `Chat.ForYou.items`,
//! so the marker's answer comes from the shipped code, not a re-implementation. When the count says new rows sit
//! below the window, the record also carries the older pages the events route would have served until the loaded
//! rows cover it or the history ends, so the replay lands the same pages the engine's seek would.
//!
//! The opens this tool replays are the in-page switch opens `extract.json` records: every one lands through
//! `openSession(..., userStarted)`, whose catch-up end posts the read unconditionally, so the position the next
//! open reads is the window's newest event index. Three documented approximations remain: an open sees every
//! event whose timestamp is not past the open's (clock skew at the boundary can move an event across it), the read
//! posts at catch-up end so events landing during the switch count as seen even though the bootstrap window does
//! not hold them, and a session's first recorded open has no known prior position — the node side reports it
//! apart.
//!
//! Usage: new-since-replay --home <charliebot home> --opens <opens_join.json> --out <dir>
//!   --home    the real CHARLIEBOT_HOME whose sessions/ the recording covers (read-only; nothing under it is written)
//!   --opens   the joined open recording: {session_id: {opens: ["YYYY-MM-DD HH:MM:SS.mmm", ...], ...}}
//!   --out     output directory; it receives opens.jsonl and summary.json and holds the scratch home
//!   --only    replay just this session id (repeatable)
//!   --max-open-mb  skip a session whose live log is larger than this many MiB (default 4096)
//!
//! Worker-profile sessions replay too: their transcript folds the runs under `data/runs/` rather than the
//! session event log, so the scratch session manages each run the same way — a run joins the scratch home once
//! the open passes the time its files were written, its `events.jsonl` (plain or decompressed `.zst`) cuts at
//! the open's timestamp, and its `metadata.json` is patched to the state the open would have read: a run that
//! had not ended reads `pid: null`, which the display-state fold answers as the live queued shape rather than
//! the attention a dead pid would give. Run liveness itself cannot be replayed — a run live at the open reads
//! `queued`, not `running` — so the worker answers carry that one documented approximation.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use charliebot_core::config::{CharlieBotConfig, SESSIONS_DIR_NAME, sessions_dir_in};
use charliebot_core::event_types;
use charliebot_core::metadata_slot::{METADATA_FILE_NAME, MetadataSlot};
use charliebot_services::RuntimeHooks;
use charliebot_session_api::api::{HAS_MORE_FIELD, OLDEST_MESSAGE_ORDINAL_FIELD};
use charliebot_session_api::detail::{
  NEW_SINCE_SEEN_COUNT_FIELD, OLDER_FOR_YOU_FIELD, build_bootstrap_payload, counts_as_new_since,
};
use charliebot_session_api::{TranscriptEntry, load_worker_transcript};
use charliebot_store::Store;
use charliebot_store::layout;
use charliebot_store::metadata::{ARCHIVE_OFFSET, LAST_SEEN_SEQ, TaskProfile, read_metadata_value};
use charliebot_store::projection::EVENT_COUNT_FIELD;

#[path = "new-since-replay/shared.rs"]
mod shared;
#[path = "new-since-replay/worker.rs"]
mod worker;

use crate::shared::{
  EventFile, FilePlan, FileScan, SEEK_PAGE_MAX, link_into, materialize_span, message_is_new_row,
  project_messages, ts_key,
};

const USAGE: &str = "\
new-since-replay --home <charliebot home> --opens <opens_join.json> --out <dir>
  --home    the real CHARLIEBOT_HOME whose sessions/ the recording covers (read-only)
  --opens   the joined open recording: {session_id: {opens: [\"YYYY-MM-DD HH:MM:SS.mmm\", ...]}}
  --out     output directory; it receives opens.jsonl and summary.json and holds the scratch home
  --only    replay just this session id (repeatable)
  --max-open-mb  skip a session whose live log is larger than this many MiB (default 4096)";

fn main() {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  let args: Vec<String> = std::env::args().skip(1).collect();
  let mut home: Option<PathBuf> = None;
  let mut opens_path: Option<PathBuf> = None;
  let mut out_dir: Option<PathBuf> = None;
  let mut only: Vec<String> = Vec::new();
  let mut max_open_mb: u64 = 4096;
  let mut i = 0;
  while i < args.len() {
    let value = |i: &mut usize| -> String {
      *i += 1;
      args.get(*i).unwrap_or_else(|| panic!("{} needs a value", args[*i - 1])).clone()
    };
    match args[i].as_str() {
      "--home" => home = Some(PathBuf::from(value(&mut i))),
      "--opens" => opens_path = Some(PathBuf::from(value(&mut i))),
      "--out" => out_dir = Some(PathBuf::from(value(&mut i))),
      "--only" => only.push(value(&mut i)),
      "--max-open-mb" => {
        max_open_mb = value(&mut i).parse().expect("--max-open-mb is a whole number")
      }
      "-h" | "--help" => {
        eprintln!("{USAGE}");
        return;
      }
      other => panic!("unknown argument {other}\n{USAGE}"),
    }
    i += 1;
  }
  let home = home.expect("--home is required");
  let opens_path = opens_path.expect("--opens is required");
  let out_dir = out_dir.expect("--out is required");
  fs::create_dir_all(&out_dir).expect("the output directory is created");

  let opens_text = fs::read_to_string(&opens_path)
    .unwrap_or_else(|error| panic!("{}: {error}", opens_path.display()));
  let opens: Map<String, Value> =
    serde_json::from_str(&opens_text).expect("opens_join.json is a JSON object");

  let registry = charliebot_wiring::hooks().expect("the package registrations run");
  let scratch_home = out_dir.join("home");
  prepare_scratch_home(&home, &scratch_home);
  let cfg = registry.load_config(&scratch_home).expect("the scratch home's config loads");
  let slots = registry.metadata_slots();

  let out_path = out_dir.join("opens.jsonl");
  let mut out = BufWriter::new(File::create(&out_path).expect("opens.jsonl is created"));
  let mut summary = json!({"sessions": {}, "skipped": {}});
  let replay = Replay {
    registry: &registry,
    cfg: &cfg,
    slots: &slots,
    home: &home,
    scratch_home: &scratch_home,
  };
  let mut sids: Vec<&String> = opens.keys().collect();
  sids.sort();
  for sid in sids {
    if !only.is_empty() && !only.iter().any(|want| want == sid) {
      continue;
    }
    let record = opens.get(sid).expect("the session's open record exists");
    replay
      .session(sid, record, max_open_mb, &mut out, &mut summary)
      .unwrap_or_else(|error| panic!("{sid}: {error}"));
  }
  out.flush().expect("opens.jsonl flushes");
  fs::write(out_dir.join("summary.json"), serde_json::to_string_pretty(&summary).unwrap())
    .expect("summary.json is written");
  eprintln!("wrote {}", out_path.display());
}

// ---------------------------------------------------------------------------
// One session's replay
// ---------------------------------------------------------------------------

/// The run's shared context: the package registry, the scratch home's config and metadata slots, and the
/// real and scratch home roots.
struct Replay<'a> {
  registry: &'a Arc<RuntimeHooks>,
  cfg: &'a CharlieBotConfig,
  slots: &'a [MetadataSlot],
  home: &'a Path,
  scratch_home: &'a Path,
}

impl Replay<'_> {
  fn session(
    &self,
    sid: &str,
    record: &Value,
    max_open_mb: u64,
    out: &mut BufWriter<File>,
    summary: &mut Value,
  ) -> Result<(), String> {
    let open_strings: Vec<String> = record["opens"]
      .as_array()
      .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
      .unwrap_or_default();
    if open_strings.is_empty() {
      return Ok(());
    }
    let session_dir = sessions_dir_in(self.home).join(sid);
    let metadata_value = read_metadata_value(&layout::metadata_path(&session_dir))
      .map_err(|error| format!("metadata.json: {error}"))?;
    let worker = metadata_value["profile"].as_str() == Some(TaskProfile::Worker.as_str());
    let live_path = layout::chat_events_path(&session_dir);
    let live_bytes = fs::metadata(&live_path).map(|meta| meta.len()).unwrap_or(0);
    if live_bytes > max_open_mb * 1024 * 1024 {
      summary["skipped"][sid] = json!(format!("live log over {max_open_mb} MiB"));
      return Ok(());
    }
    let mut opens_pairs: Vec<(u64, String)> = open_strings
      .iter()
      .map(|open| ts_key(open).map(|ts| (ts, open.clone())))
      .collect::<Option<Vec<_>>>()
      .ok_or_else(|| "an open timestamp does not parse".to_string())?;
    opens_pairs.sort_by_key(|(ts, _)| *ts);
    let first_open = opens_pairs[0].0;
    let last_open = opens_pairs.last().expect("opens is non-empty").0;

    // The event files in index order: the archives by name, then the live log.
    let mut files: Vec<EventFile> = Vec::new();
    let archives_dir = layout::archives_dir(&session_dir);
    if let Ok(entries) = fs::read_dir(&archives_dir) {
      let mut archive_paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
          path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(charliebot_store::chat_events::is_chat_events_archive)
        })
        .collect();
      archive_paths.sort();
      for path in archive_paths {
        files.push(EventFile::probe(&path, false)?);
      }
    }
    if live_bytes > 0 {
      files.push(EventFile::probe(&live_path, true)?);
    }

    // Whole files link through untouched; spanning files get a managed copy that grows to each open's cut;
    // absent files stay absent. Only a spanning file pays the per-line timestamp scan.
    let mut plans = Vec::with_capacity(files.len());
    for file in &files {
      let plan = match (file.first_ts, file.last_ts) {
        (Some(_), Some(last)) if last <= first_open => FilePlan::Whole,
        (Some(first), _) if first > last_open => FilePlan::Absent,
        _ => FilePlan::Span,
      };
      plans.push(plan);
    }
    for (file, plan) in files.iter_mut().zip(&plans) {
      if *plan == FilePlan::Span {
        file.scan = Some(FileScan::read(&file.source, last_open)?);
      }
    }

    let scratch_session =
      prepare_session_dir(self.scratch_home, sid, &session_dir, &files, &plans, worker);
    // A worker session's runs join the scratch home once an open passes their creation; each run's event
    // log and metadata are managed per open exactly like the chat event files.
    let mut runs = if worker {
      Some(worker::prepare_worker_runs(
        &layout::runs_dir(&session_dir),
        &layout::runs_dir(&scratch_session),
        &self.scratch_home.join("run-logs"),
        sid,
        first_open,
        last_open,
      )?)
    } else {
      None
    };
    let mut written: Vec<usize> = vec![0; files.len()];
    let mut session_opens = 0u64;
    let mut session_errors = 0u64;
    // The `last_seen_seq` the read path would have left: this open's window max, carried forward only while a
    // window holds an indexed message — the same model replay.mjs applies to the spec's `lastSeenSeq`.
    let mut seen_seq: Option<u64> = None;
    let live_file = files.iter().position(|file| file.live);
    let scratch_metadata = layout::metadata_path(&scratch_session);

    for (open_index, (open_ts, open_string)) in opens_pairs.iter().enumerate() {
      // Each file's cut at this open, and the archive offset the metadata must claim for the kept archives.
      let mut archive_offset = 0i64;
      let mut history_lines = 0usize;
      let mut cutoffs = Vec::with_capacity(files.len());
      for (index, file) in files.iter().enumerate() {
        let cutoff = match plans[index] {
          FilePlan::Whole => file.line_count,
          FilePlan::Absent => 0,
          FilePlan::Span => file.scan.as_ref().map_or(0, |scan| scan.cutoff_at(*open_ts)),
        };
        cutoffs.push(cutoff);
        if !file.live {
          archive_offset += cutoff as i64;
        }
        history_lines += cutoff;
      }
      let scratch_archives = layout::archives_dir(&scratch_session);
      for (index, file) in files.iter().enumerate() {
        if plans[index] == FilePlan::Span {
          let target = if file.live {
            layout::chat_events_path(&scratch_session)
          } else {
            scratch_archives.join(file.source.file_name().expect("an archive file has a name"))
          };
          let scan = file.scan.as_ref().expect("a spanning file was scanned");
          materialize_span(file, scan, &target, cutoffs[index], &mut written[index])?;
        }
      }
      // The first recorded open has no known prior position; later opens read what the previous open's
      // catch-up posted.
      let last_seen_for_open = if open_index == 0 { None } else { seen_seq };
      write_metadata(&scratch_metadata, &metadata_value, archive_offset, last_seen_for_open)?;
      if let Some(runs) = runs.as_mut() {
        worker::materialize_worker_runs(runs, &scratch_session, *open_ts)?;
      }

      let store = Store::new(self.cfg.clone(), self.slots.to_vec(), self.registry.store_hooks())
        .expect("the scratch store builds");
      let meta = match store.read_metadata_fresh(sid) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
          eprintln!("{sid}: scratch metadata missing at open {}", open_index + 1);
          session_errors += 1;
          continue;
        }
        Err(error) => {
          eprintln!("{sid}: metadata read failed at open {}: {error}", open_index + 1);
          session_errors += 1;
          continue;
        }
      };
      // The worker transcript is the route's own fold: its events carry the counted positions the
      // independent check reads, and its projection serves the page's message-ordinal older pages.
      let transcript = if worker {
        match load_worker_transcript(&store, sid) {
          Ok(transcript) => Some(transcript),
          Err(error) => {
            eprintln!("{sid}: worker transcript failed at open {}: {error}", open_index + 1);
            session_errors += 1;
            continue;
          }
        }
      } else {
        None
      };
      let payload = match build_bootstrap_payload(&store, self.registry, self.cfg, &meta) {
        Ok(payload) => payload,
        Err(error) => {
          eprintln!("{sid}: bootstrap failed at open {}: {error}", open_index + 1);
          session_errors += 1;
          continue;
        }
      };
      let value = &payload.value;
      let messages = project_messages(value["messages"].as_array());
      let older = project_messages(value[OLDER_FOR_YOU_FIELD].as_array());
      let has_more = value[HAS_MORE_FIELD].as_bool().unwrap_or(false);
      let max_event_index =
        messages.iter().filter_map(|message| message[event_types::EVENT_INDEX].as_u64()).max();
      let new_since_seen_count = value[NEW_SINCE_SEEN_COUNT_FIELD].as_u64();
      // The marker's seek lands older pages while the loaded rows cannot cover the server's count. The bin
      // serves the same pages the events route would: the Everything view's event-index pages for a manager,
      // the transcript projection's message-ordinal pages for a worker — bounded on the Everything view,
      // the stricter of the two, since For you only ever adds its head rows to the same entries.
      let total = archive_offset + live_file.map_or(0, |index| cutoffs[index]) as i64;
      let seen = last_seen_for_open.zip(new_since_seen_count);
      let window = OpenWindow {
        total,
        oldest_ordinal: value[OLDEST_MESSAGE_ORDINAL_FIELD].as_u64().unwrap_or(0) as usize,
        has_more,
        seen,
        messages: &messages,
        transcript: transcript.as_deref(),
      };
      let older_pages = older_pages(&store, sid, &window)?;
      let mut record = json!({
        "sid": sid,
        "open": open_string,
        "first": open_index == 0,
        "profile": metadata_value["profile"].as_str().unwrap_or(TaskProfile::Manager.as_str()),
        "history_lines": history_lines,
        HAS_MORE_FIELD: has_more,
        "max_event_index": max_event_index,
        LAST_SEEN_SEQ: last_seen_for_open,
        NEW_SINCE_SEEN_COUNT_FIELD: new_since_seen_count,
        (EVENT_COUNT_FIELD): value[EVENT_COUNT_FIELD].as_u64(),
        "messages": messages,
        OLDER_FOR_YOU_FIELD: older,
      });
      if let Some(transcript) = &transcript {
        // The transcript positions of the events the marker counts — the worker index space the
        // independent check recomputes the count from without trusting the server's number.
        let positions: Vec<u64> = transcript
          .events
          .iter()
          .enumerate()
          .filter(|&(_, event)| counts_as_new_since(event))
          .map(|(index, _)| index as u64)
          .collect();
        if !positions.is_empty() {
          record["new_since_positions"] = json!(positions);
        }
      }
      if !older_pages.is_empty() {
        record["older_pages"] = Value::Array(older_pages);
      }
      write_open_record(out, &record)?;
      session_opens += 1;
      if max_event_index.is_some() {
        seen_seq = max_event_index;
      }
    }
    summary["sessions"][sid] = json!({"opens": session_opens, "errors": session_errors});
    eprintln!("{sid}: {session_opens} opens replayed");
    Ok(())
  }
}

// ---------------------------------------------------------------------------
// The scratch home
// ---------------------------------------------------------------------------

/// Link every top-level entry of the real home into the scratch home except `sessions`, which the replay
/// populates with only the sessions it replays. Config, credentials and package data then resolve exactly as
/// the server's own load resolves them.
fn prepare_scratch_home(real_home: &Path, scratch_home: &Path) {
  fs::create_dir_all(sessions_dir_in(scratch_home)).expect("the scratch sessions dir is created");
  for entry in fs::read_dir(real_home).expect("the real home lists").flatten() {
    let name = entry.file_name();
    if name == SESSIONS_DIR_NAME {
      continue;
    }
    link_into(&entry.path(), &scratch_home.join(&name));
  }
}

/// Build the scratch session's static shape: every real entry links through except `metadata.json` (managed
/// per open) and `data/` (managed event files inside), `data/archives/` holds a managed file per archive, and
/// the live log's managed file waits for its first cut. A worker session's `data/runs/` is managed per open
/// too, so it starts as an empty real directory the run materialization fills.
fn prepare_session_dir(
  scratch_home: &Path,
  sid: &str,
  real_session: &Path,
  files: &[EventFile],
  plans: &[FilePlan],
  worker: bool,
) -> PathBuf {
  let scratch_session = sessions_dir_in(scratch_home).join(sid);
  let scratch_data = layout::data_dir(&scratch_session);
  fs::create_dir_all(&scratch_data).expect("the scratch data dir is created");

  if let Ok(entries) = fs::read_dir(real_session) {
    for entry in entries.flatten() {
      let name = entry.file_name();
      if name == METADATA_FILE_NAME || name == layout::DATA_DIR_NAME {
        continue;
      }
      link_into(&entry.path(), &scratch_session.join(&name));
    }
  }
  let real_data = layout::data_dir(real_session);
  if let Ok(entries) = fs::read_dir(&real_data) {
    for entry in entries.flatten() {
      let name = entry.file_name();
      if name == layout::CHAT_EVENTS_FILE_NAME
        || name == layout::ARCHIVES_DIR_NAME
        || (worker && name == layout::RUNS_DIR_NAME)
      {
        continue;
      }
      link_into(&entry.path(), &scratch_data.join(&name));
    }
  }
  if worker {
    fs::create_dir_all(layout::runs_dir(&scratch_session))
      .expect("the scratch runs dir is created");
  }

  let scratch_archives = layout::archives_dir(&scratch_session);
  fs::create_dir_all(&scratch_archives).expect("the scratch archives dir is created");
  // Every managed target is removed before it is rebuilt: a rerun into the same output directory must not
  // leave a stale link or file, and `remove_file` on a symlink drops the link, never its target.
  for (file, plan) in files.iter().zip(plans.iter()) {
    if file.live {
      continue;
    }
    let name = file.source.file_name().expect("an archive file has a name");
    let target = scratch_archives.join(name);
    let _ = fs::remove_file(&target);
    match plan {
      FilePlan::Whole => link_into(&file.source, &target),
      FilePlan::Span => {
        File::create(&target).expect("the spanning archive file is created");
      }
      FilePlan::Absent => {}
    }
  }
  let live_target = layout::chat_events_path(&scratch_session);
  let _ = fs::remove_file(&live_target);
  if let Some((index, file)) = files.iter().enumerate().find(|(_, file)| file.live) {
    match plans[index] {
      FilePlan::Whole => link_into(&file.source, &live_target),
      FilePlan::Span => {
        File::create(&live_target).expect("the live log file is created");
      }
      FilePlan::Absent => {}
    }
  } else {
    // No live log in the recording's window: the session still reads, with an empty tail.
    File::create(&live_target).expect("an empty live log is created");
  }
  scratch_session
}

/// The open's `metadata.json`: the real document with `archive_offset` set to the kept archives' line count
/// and `last_seen_seq` set to the position the read path would have stored (`None` writes null, which the
/// metadata reader takes as no stored position).
fn write_metadata(
  meta_path: &Path,
  metadata_value: &Value,
  archive_offset: i64,
  last_seen_seq: Option<u64>,
) -> Result<(), String> {
  let mut value = metadata_value.clone();
  value[ARCHIVE_OFFSET] = json!(archive_offset);
  value[LAST_SEEN_SEQ] = json!(last_seen_seq);
  let text = serde_json::to_string(&value).map_err(|error| error.to_string())?;
  fs::write(meta_path, text).map_err(|error| format!("metadata.json: {error}"))
}

/// Write one open's record as a JSONL line.
fn write_open_record(out: &mut BufWriter<File>, record: &Value) -> Result<(), String> {
  serde_json::to_writer(&mut *out, record).map_err(|error| error.to_string())?;
  out.write_all(b"\n").map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// The marker's older-page seek
// ---------------------------------------------------------------------------

/// The open's served window and the paging inputs the older-page model reads: the index-space total the
/// manager's pages count against, the window's first-slot ordinal, its `has_more`, the stored read position
/// paired with the server's count, the window's messages, and the worker transcript when the session is one.
struct OpenWindow<'a> {
  total: i64,
  oldest_ordinal: usize,
  has_more: bool,
  seen: Option<(u64, u64)>,
  messages: &'a [Value],
  transcript: Option<&'a TranscriptEntry>,
}

/// The older pages the events route would serve while the spec's count stays uncovered, in fetch order —
/// each entry `{messages, has_more}` with `has_more` the flag the page would hand `setHasMoreOlder` after
/// it lands. Empty when the window already covers the count, the history is exhausted, or no position is
/// stored. The seek runs until coverage or the history's end, as the engine's pager does; a page that does not
/// move the cursor is an error.
///
/// A manager's pages are the event-index range reads the route serves: each request asks for the gap between
/// its cursor and the stored position, capped at the route's page size — the page's
/// `newSinceSeekLimit`/`olderSeekLimit` pair. A worker's pages are the transcript projection's
/// message-ordinal slices (`slice_before`), the space its `oldest_message_ordinal` cursor counts; the seek's
/// ask is the whole transcript (`newSinceOpenEnd`), which the route clamps to the same page size. The
/// coverage count dedups by `event_index`, the same key the engine's prepend dedups on.
fn older_pages(
  store: &Store,
  session_id: &str,
  window: &OpenWindow<'_>,
) -> Result<Vec<Value>, String> {
  let Some((last_seen, count)) = window.seen else {
    return Ok(Vec::new());
  };
  if count == 0 || !window.has_more {
    return Ok(Vec::new());
  }
  let mut indices = HashSet::new();
  let mut fresh = 0u64;
  for message in window.messages {
    if !message_is_new_row(message, last_seen) {
      continue;
    }
    let index = message[event_types::EVENT_INDEX].as_u64().expect("a new row carries its index");
    if indices.insert(index) {
      fresh += 1;
    }
  }
  if fresh >= count {
    return Ok(Vec::new());
  }
  if let Some(transcript) = window.transcript {
    return worker::worker_older_pages(
      transcript,
      window.oldest_ordinal,
      window.has_more,
      last_seen,
      count,
      &mut indices,
      fresh,
    );
  }
  let mut pages = Vec::new();
  let mut before = window.oldest_ordinal;
  let mut more = window.has_more;
  while more && fresh < count {
    let end = before.min(window.total.max(0) as usize);
    // The seek's ask: every event between the cursor and the stored position, capped at the route's
    // page size. The receipt-safe cut can only widen the page, so one capped request covers the gap.
    let limit = before.saturating_sub(last_seen as usize).clamp(1, SEEK_PAGE_MAX);
    let start = store
      .receipt_safe_window_start(session_id, end.saturating_sub(limit), end)
      .map_err(|error| format!("receipt_safe_window_start: {error}"))?;
    if start >= end {
      return Err(format!("older page of session {session_id} does not move below event {end}"));
    }
    let (events, page_has_more) = store
      .load_chat_events_range_indexed(session_id, start, end)
      .map_err(|error| format!("load_chat_events_range_indexed: {error}"))?;
    let page_messages = store
      .events_to_messages_at(&events, start)
      .map_err(|error| format!("events_to_messages_at: {error}"))?;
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
    before = start;
    pages.push(json!({"messages": projected, HAS_MORE_FIELD: page_has_more}));
  }
  Ok(pages)
}
