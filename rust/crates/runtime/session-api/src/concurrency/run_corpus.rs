//! The run spans that the history route answers from, kept per session in memory.
//!
//! A home holds far more run records than a request can read in time, so the process reads each
//! session's records once and keeps only what the series needs. A later refresh reads a session
//! again only when it is new, or its run-record generation or its task state moved. The first
//! request that needs the runs makes the first read. A record that another process rewrites inside
//! a known session shows after the next server start.
//!
//! A request with a lookback skips a closed session whose history file and runs directory were both
//! last written before the range: each run that ended in the range appended its finish to that
//! history. An unended run of a closed task counts nowhere, in any range. An open task's session is
//! read whatever its age.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use charliebot_core::parallel_walk;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{Store, StoreResult, path_error};
use time::{Duration, OffsetDateTime};

use super::lookback_seconds;

/// One started run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Run {
  pub(super) start: OffsetDateTime,
  /// `None` while the run has not ended.
  pub(super) end: Option<OffsetDateTime>,
  pub(super) manager: bool,
}

/// One session's started runs, ordered by `(manager, start)`.
pub(super) type SessionRuns = Arc<[Run]>;

/// The runs of every session that has any, shared by every request the corpus answers.
pub(super) type RunRecords = Arc<Vec<SessionRuns>>;

/// The runs of `records` that started, in the corpus's order. A run without `started_at` never ran.
pub(super) fn session_runs<'a>(records: impl IntoIterator<Item = &'a RunRecord>) -> SessionRuns {
  let mut runs: Vec<Run> = records
    .into_iter()
    .filter_map(|record| {
      Some(Run {
        start: record.started_at?.into_inner(),
        end: record.ended_at.map(UtcDateTime::into_inner),
        manager: record.kind == RunKind::ManagerTurn,
      })
    })
    .collect();
  runs.sort_by_key(|run| (run.manager, run.start));
  runs.into()
}

/// What the corpus holds of one session.
enum Entry {
  /// The runs, with the run-record generation and task state they were read under.
  Read { generation: u64, open: bool, runs: SessionRuns },
  /// A closed task's session that no request has needed: `written` is its newest write at
  /// `generation`.
  Skipped { generation: u64, written: Option<SystemTime> },
}

impl Entry {
  fn runs(&self) -> Option<&SessionRuns> {
    match self {
      Entry::Read { runs, .. } if !runs.is_empty() => Some(runs),
      Entry::Read { .. } | Entry::Skipped { .. } => None,
    }
  }

  /// Whether this entry still answers a request that reads back to `since`.
  fn holds(&self, generation: u64, open: bool, since: Option<SystemTime>) -> bool {
    match *self {
      Entry::Read { generation: read, open: state, .. } => read == generation && state == open,
      Entry::Skipped { generation: read, written } => {
        read == generation && !open && since.is_some_and(|since| written < Some(since))
      }
    }
  }
}

/// The runs read so far, with the inputs that key them.
///
/// A committed run-record write moves the store's records generation, a session directory added or
/// removed moves the sessions directory's mtime, and a closed or reopened task moves the tree's
/// revision. While all three hold and no skipped session was written inside the requested range, a
/// refresh reads nothing.
#[derive(Default)]
pub(super) struct Corpus {
  sessions_dir: PathBuf,
  sessions_mtime: Option<SystemTime>,
  records_generation: u64,
  tree_revision: String,
  /// The newest write of any skipped session.
  newest_skipped: Option<SystemTime>,
  any_skipped: bool,
  sessions: HashMap<String, Entry>,
  records: RunRecords,
}

static CORPUS: LazyLock<Mutex<Option<Corpus>>> = LazyLock::new(|| Mutex::new(None));

/// The instant before which no run needs reading for `range` at `now`: `None` reads every record.
pub(super) fn read_since(range: &str, now: UtcDateTime) -> Option<SystemTime> {
  lookback_seconds(range).map(|seconds| (now.into_inner() - Duration::seconds(seconds)).into())
}

/// The runs that may reach into the time from `since` on (`None`: all of history), as current as
/// the store's own writes and the sessions directory. The answer may also hold older runs.
pub(super) fn runs_since(store: &Store, since: Option<SystemTime>) -> StoreResult<RunRecords> {
  let mut corpus = CORPUS.lock().expect("the run corpus mutex is not poisoned");
  refresh(&mut corpus, store, since)
}

/// Bring `corpus` up to date for [`runs_since`] and return its runs. A failed refresh leaves
/// `corpus` as it was.
pub(super) fn refresh(
  corpus: &mut Option<Corpus>,
  store: &Store,
  since: Option<SystemTime>,
) -> StoreResult<RunRecords> {
  let sessions_dir = store.config().sessions_dir();
  let sessions_mtime = modified(&sessions_dir)?;
  // The generations are read before the files, so a write that lands during a read leaves a stale key behind.
  let records_generation = store.records_generation();
  let tree = store.task_tree_snapshot()?;
  let held = corpus.as_ref().filter(|held| held.sessions_dir == sessions_dir);
  if let Some(held) = held
    && held.records_generation == records_generation
    && held.sessions_mtime == sessions_mtime
    && held.tree_revision == tree.revision()
    && (!held.any_skipped || since.is_some_and(|since| held.newest_skipped < Some(since)))
  {
    return Ok(Arc::clone(&held.records));
  }
  // A new session can share the previous directory timestamp and write its first run in that tick.
  let listed = session_ids(&sessions_dir)?;
  let moved: Vec<(&String, u64, bool)> = listed
    .iter()
    .filter_map(|id| {
      let generation = store.session_records_generation(id);
      let open = tree.is_task_open(id);
      let read = held.and_then(|held| held.sessions.get(id));
      (!read.is_some_and(|entry| entry.holds(generation, open, since)))
        .then_some((id, generation, open))
    })
    .collect();
  let reads = parallel_walk::map(&moved, |&(id, generation, open)| {
    if !open && let Some(since) = since {
      let written = newest_write(store, id)?;
      if written < Some(since) {
        return Ok(Entry::Skipped { generation, written });
      }
    }
    let mut records = store.list_run_records_sync(id)?;
    records.retain(|record| open || record.ended_at.is_some());
    Ok(Entry::Read { generation, open, runs: session_runs(&records) })
  });
  let reads = reads.into_iter().collect::<StoreResult<Vec<_>>>()?;
  let moved: Vec<String> = moved.into_iter().map(|(id, _, _)| id.clone()).collect();
  let held = corpus.take().filter(|held| held.sessions_dir == sessions_dir);
  let (mut known, records) = held.map(|held| (held.sessions, held.records)).unwrap_or_default();
  let mut sessions: HashMap<String, Entry> =
    listed.into_iter().filter_map(|id| known.remove_entry(&id)).collect();
  // What is left in `known` are the removed sessions. The shared runs stay the same allocation, and the history body
  // built from them stays valid, unless some session's runs differ.
  let mut changed = known.values().any(|entry| entry.runs().is_some());
  for (id, entry) in moved.into_iter().zip(reads) {
    let runs = entry.runs().cloned();
    let read = sessions.insert(id, entry);
    changed |= read.as_ref().and_then(Entry::runs) != runs.as_ref();
  }
  let skipped = sessions.values().filter_map(|entry| match entry {
    Entry::Skipped { written, .. } => Some(*written),
    Entry::Read { .. } => None,
  });
  let newest_skipped = skipped.clone().max();
  let any_skipped = newest_skipped.is_some();
  let newest_skipped = newest_skipped.flatten();
  let records = if changed {
    Arc::new(sessions.values().filter_map(|entry| entry.runs().cloned()).collect())
  } else {
    records
  };
  *corpus = Some(Corpus {
    sessions_dir,
    sessions_mtime,
    records_generation,
    tree_revision: tree.revision().to_string(),
    newest_skipped,
    any_skipped,
    sessions,
    records: Arc::clone(&records),
  });
  Ok(records)
}

/// When the session's history or its runs directory was last written: `None` when it holds neither.
fn newest_write(store: &Store, session_id: &str) -> StoreResult<Option<SystemTime>> {
  let history = modified(&store.chat_events_path(session_id))?;
  Ok(history.max(modified(&store.runs_root(session_id))?))
}

/// The path's mtime, or `None` when it does not exist.
fn modified(path: &Path) -> StoreResult<Option<SystemTime>> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(Some(metadata.modified().map_err(|error| path_error(path, error))?)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(path_error(path, error)),
  }
}

/// The names of the session directories. A missing sessions directory holds no sessions.
fn session_ids(sessions_dir: &Path) -> StoreResult<Vec<String>> {
  let entries = match fs::read_dir(sessions_dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(path_error(sessions_dir, error)),
  };
  let mut ids = Vec::new();
  for entry in entries {
    let entry = entry.map_err(|error| path_error(sessions_dir, error))?;
    if entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir() {
      ids.push(entry.file_name().to_string_lossy().into_owned());
    }
  }
  Ok(ids)
}

#[cfg(test)]
mod tests {
  use std::time::UNIX_EPOCH;

  use charliebot_store::metadata::TaskProfile;
  use serde_json::json;

  use super::*;
  use crate::concurrency::tests::write_running_run;
  use crate::test_support;

  /// A lookback leaves a closed task's old session unread, and no range counts a closed task's
  /// unended run.
  #[tokio::test]
  async fn a_lookback_skips_only_closed_sessions_written_before_it() {
    let (_home, handles) = test_support::feature_context();
    let features = Arc::clone(&handles.features);
    let store = &features.store;
    let open = test_support::create_node(store, "open-task", None, TaskProfile::Worker).await;
    write_running_run(store, &open.id, "work");
    let closed = test_support::create_node(store, "closed-task", None, TaskProfile::Worker).await;
    write_running_run(store, &closed.id, "work");
    let ended = store.run_metadata_path(&closed.id, "ended-run");
    fs::create_dir_all(ended.parent().unwrap()).unwrap();
    let record = json!({"id": "ended-run", "session_id": closed.id, "kind": "work",
      "started_at": "2026-01-01T00:00:00Z", "ended_at": "2026-01-01T01:00:00Z"});
    fs::write(&ended, record.to_string()).unwrap();
    let guard = store.control_lock().await;
    let close = charliebot_store::control_events::build_control_event(
      charliebot_core::event_types::TASK_CLOSED,
      "agent",
      &closed.id,
      None,
      None,
      [("outcome".to_string(), json!("completed"))],
    );
    store.append_control_fact(&guard, &closed.id, close).await.unwrap();
    drop(guard);
    for path in [store.chat_events_path(&closed.id), store.runs_root(&closed.id)] {
      fs::File::open(path).unwrap().set_modified(UNIX_EPOCH).unwrap();
    }

    let mut corpus = None;
    let day_ago = SystemTime::now() - std::time::Duration::from_secs(24 * 60 * 60);
    let recent = refresh(&mut corpus, store, Some(day_ago)).unwrap();
    assert_eq!(recent.len(), 1, "the old closed session is not read");
    let all = refresh(&mut corpus, store, None).unwrap();
    assert_eq!(all.len(), 2, "reading all of history reaches it");
    assert_eq!(
      all.iter().map(|runs| runs.len()).sum::<usize>(),
      2,
      "its unended run does not count"
    );
  }
}
