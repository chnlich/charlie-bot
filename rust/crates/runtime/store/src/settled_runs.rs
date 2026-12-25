//! The runs that a session's fact checkpoint already settles, so a probe skips their run records.
//!
//! A run with a terminal `run_finished` fact is displayed by that fact, whatever its record says
//! ([`crate::run_facts::RunFacts::display_state`]), and an activity verdict counts it as neither running nor waiting.
//! History only grows, so the fact stays. A long-lived session has thousands of such runs with one metadata file each.
//! Its checkpoint lists their outcomes in its facts line, ahead of the event index, so one sequential read of the two
//! first lines replaces those files' reads. A checkpoint that does not cover the live log settles nothing.
//!
//! Only parsed checkpoint data is memoized. Each lookup checks the current history. The switch `USE_CHECKPOINT_SETTLED_RUNS` turns it off.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use charliebot_core::env_switch;
use charliebot_core::off_worker::off_worker;
use serde::Deserialize;

use crate::events_indexed::note_thread_history_bytes;
use crate::fact_checkpoint::FactCheckpoint;
use crate::lock::lock;
use crate::log_prefix::LogPrefix;
use crate::read_memos::{FileSignature, StatSignatureMemo, clock_ns};
use crate::run_record::RunRecord;
use crate::run_records::RunOutcomeKind;
use crate::{Store, StoreResult};

/// The environment switch for the skip.
const USE_CHECKPOINT_SETTLED_RUNS: &str = "USE_CHECKPOINT_SETTLED_RUNS";

/// The fewest run records that make reading a checkpoint's facts line pay.
const MIN_RUNS: usize = 64;

const MEMO_LIMIT: usize = 1024;

type ParsedRuns = (Arc<LogPrefix>, Arc<HashSet<String>>);
type Memo = StatSignatureMemo<PathBuf, ParsedRuns>;

static MEMO: LazyLock<Mutex<Memo>> =
  LazyLock::new(|| Mutex::new(StatSignatureMemo::new(MEMO_LIMIT)));

#[derive(Deserialize)]
struct FactsLine {
  runs: Runs,
}

#[derive(Deserialize)]
struct Runs {
  outcomes: HashMap<String, Option<String>>,
}

fn enabled() -> bool {
  static ENABLED: OnceLock<bool> = OnceLock::new();
  *ENABLED.get_or_init(|| env_switch::on_unless_off(USE_CHECKPOINT_SETTLED_RUNS))
}

impl Store {
  /// The ids of the session's runs that its fact checkpoint records as ended, for a session with `run_count` run
  /// directories. Empty for a session with few runs, without a usable checkpoint, or with the switch off.
  pub fn settled_run_ids(&self, session_id: &str, run_count: usize) -> Arc<HashSet<String>> {
    if !enabled() || run_count < MIN_RUNS {
      return Arc::default();
    }
    let path = self.fact_checkpoint_path(session_id);
    let observed_ns = clock_ns();
    let Ok(metadata) = fs::metadata(&path) else {
      return Arc::default();
    };
    let signature = FileSignature::from_metadata(&metadata);
    let cached = lock(&MEMO, "settled runs memo mutex").fresh(&path, signature);
    let (log, ids) = if let Some(parsed) = cached {
      parsed
    } else {
      let Ok(Some(parsed)) = self.read_settled_run_ids(session_id) else {
        return Arc::default();
      };
      if signature.is_settled(observed_ns) {
        lock(&MEMO, "settled runs memo mutex").record(path, signature, parsed.clone());
      }
      parsed
    };
    if self.matches_run_history(session_id, &log).unwrap_or(false) { ids } else { Arc::default() }
  }

  /// The run records an activity verdict needs: every record, less those of the settled runs.
  pub(crate) fn list_run_records_for_activity(
    &self,
    session_id: &str,
  ) -> StoreResult<Vec<RunRecord>> {
    let run_count = fs::read_dir(self.runs_root(session_id)).map_or(0, Iterator::count);
    let settled = self.settled_run_ids(session_id, run_count);
    if settled.is_empty() {
      return self.list_run_records_sync(session_id);
    }
    off_worker(|| self.scan_run_records(session_id, &settled))
  }

  fn read_settled_run_ids(&self, session_id: &str) -> anyhow::Result<Option<ParsedRuns>> {
    let mut reader = BufReader::new(File::open(self.fact_checkpoint_path(session_id))?);
    let (mut header, mut facts) = (Vec::new(), Vec::new());
    reader.read_until(b'\n', &mut header)?;
    reader.read_until(b'\n', &mut facts)?;
    note_thread_history_bytes((header.len() + facts.len()) as u64);
    // A line without its newline is torn.
    if header.pop() != Some(b'\n') || facts.pop() != Some(b'\n') {
      return Ok(None);
    }
    let Some(checkpoint) = FactCheckpoint::from_header(&header) else {
      return Ok(None);
    };
    let line: FactsLine = serde_json::from_slice(&facts)?;
    let ids = line
      .runs
      .outcomes
      .into_iter()
      .filter(|(_, outcome)| outcome.as_deref().and_then(RunOutcomeKind::parse).is_some())
      .map(|(run_id, _)| run_id)
      .collect();
    Ok(Some((Arc::new(checkpoint.log), Arc::new(ids))))
  }

  fn matches_run_history(&self, session_id: &str, log: &LogPrefix) -> anyhow::Result<bool> {
    let archived = self.read_archive_offset(session_id)?;
    let marks = if archived > 0 { self.archive_marks(session_id)? } else { Vec::new() };
    // [`LogPrefix::holds`] on the one window of the log that it digests.
    let start = LogPrefix::window_start(log.offset);
    let mut window = vec![0; usize::try_from(log.offset - start)?];
    if !window.is_empty() {
      let mut live = File::open(self.chat_events_path(session_id))?;
      live.seek(SeekFrom::Start(start))?;
      live.read_exact(&mut window)?;
      note_thread_history_bytes(window.len() as u64);
    }
    Ok(log.holds(&window, archived, &marks))
  }
}
