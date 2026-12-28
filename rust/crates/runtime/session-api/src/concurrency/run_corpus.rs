//! The run spans that the history route answers from, kept per session in memory.
//!
//! A home holds far more run records than a request can read in time, so the process reads each session's records once
//! and keeps only what the series needs. A later refresh reads a session again only when it is new or its run-record
//! generation moved. [`CorpusLoadService`] makes the first read at server start, so that no request has to start it.
//! A record that another process rewrites inside a known session shows after the next server start.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Instant, SystemTime};

use charliebot_core::parallel_walk;
use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{Store, StoreResult, path_error};
use futures_util::future::BoxFuture;
use time::OffsetDateTime;
use tokio::task::JoinHandle;

use crate::Handles;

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

/// One session's runs and the run-record generation they were read under.
struct Entry {
  generation: u64,
  runs: SessionRuns,
}

/// The runs read so far, with the inputs that key them.
///
/// A committed run-record write moves the store's records generation, and a session directory added or removed moves
/// the sessions directory's mtime. While both hold, a refresh reads nothing.
#[derive(Default)]
pub(super) struct Corpus {
  sessions_dir: PathBuf,
  sessions_mtime: Option<SystemTime>,
  records_generation: u64,
  sessions: HashMap<String, Entry>,
  records: RunRecords,
}

static CORPUS: LazyLock<Mutex<Option<Corpus>>> = LazyLock::new(|| Mutex::new(None));

/// Every session's runs, as current as the store's own writes and the sessions directory.
pub(super) fn all_runs(store: &Store) -> StoreResult<RunRecords> {
  let mut corpus = CORPUS.lock().expect("the run corpus mutex is not poisoned");
  let records = refresh(&mut corpus, store, &|| false)?;
  Ok(records.expect("a refresh without a stop request completes"))
}

/// Bring `corpus` up to date and return its runs, or `None` when `should_stop` ended the reads. A stopped or failed
/// refresh leaves `corpus` as it was.
pub(super) fn refresh(
  corpus: &mut Option<Corpus>,
  store: &Store,
  should_stop: &(dyn Fn() -> bool + Sync),
) -> StoreResult<Option<RunRecords>> {
  let sessions_dir = store.config().sessions_dir();
  let sessions_mtime = sessions_directory_mtime(&sessions_dir)?;
  // The generations are read before the files, so a write that lands during a read leaves a stale key behind.
  let records_generation = store.records_generation();
  let held = corpus.as_ref().filter(|held| held.sessions_dir == sessions_dir);
  if let Some(held) = held
    && held.records_generation == records_generation
    && held.sessions_mtime == sessions_mtime
  {
    return Ok(Some(Arc::clone(&held.records)));
  }
  // A new session can share the previous directory timestamp and write its first run in that tick.
  let listed = session_ids(&sessions_dir)?;
  let moved: Vec<(&String, u64)> = listed
    .iter()
    .filter_map(|id| {
      let generation = store.session_records_generation(id);
      let read = held.and_then(|held| held.sessions.get(id));
      (read.is_none_or(|entry| entry.generation != generation)).then_some((id, generation))
    })
    .collect();
  let Some(reads) = parallel_walk::map_until(&moved, should_stop, |(id, _)| {
    store.list_run_records_sync(id).map(|records| session_runs(&records))
  }) else {
    return Ok(None);
  };
  let reads = reads.into_iter().collect::<StoreResult<Vec<_>>>()?;
  let moved: Vec<(String, u64)> =
    moved.into_iter().map(|(id, generation)| (id.clone(), generation)).collect();
  let held = corpus.take().filter(|held| held.sessions_dir == sessions_dir);
  let (mut known, records) = held.map(|held| (held.sessions, held.records)).unwrap_or_default();
  let mut sessions: HashMap<String, Entry> =
    listed.into_iter().filter_map(|id| known.remove_entry(&id)).collect();
  // What is left in `known` are the removed sessions. The shared runs stay the same allocation, and the history body
  // built from them stays valid, unless some session's runs differ.
  let mut changed = known.values().any(|entry| !entry.runs.is_empty());
  for ((id, generation), runs) in moved.into_iter().zip(reads) {
    let read = sessions.insert(id, Entry { generation, runs: Arc::clone(&runs) });
    changed |= read.map_or(!runs.is_empty(), |read| read.runs != runs);
  }
  let records = if changed {
    Arc::new(
      sessions
        .values()
        .filter(|entry| !entry.runs.is_empty())
        .map(|entry| Arc::clone(&entry.runs))
        .collect(),
    )
  } else {
    records
  };
  *corpus = Some(Corpus {
    sessions_dir,
    sessions_mtime,
    records_generation,
    sessions,
    records: Arc::clone(&records),
  });
  Ok(Some(records))
}

/// The sessions directory's mtime, or `None` when it does not exist.
fn sessions_directory_mtime(sessions_dir: &Path) -> StoreResult<Option<SystemTime>> {
  match fs::metadata(sessions_dir) {
    Ok(metadata) => Ok(Some(metadata.modified().map_err(|error| path_error(sessions_dir, error))?)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(path_error(sessions_dir, error)),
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

/// The server-start read of the corpus, in the background.
pub(crate) struct CorpusLoadService {
  handles: Late<Handles>,
  stop: Arc<AtomicBool>,
  task: Mutex<Option<JoinHandle<()>>>,
}

impl CorpusLoadService {
  pub(crate) fn new(handles: Late<Handles>) -> Self {
    Self { handles, stop: Arc::default(), task: Mutex::new(None) }
  }
}

impl Service for CorpusLoadService {
  fn name(&self) -> &'static str {
    "concurrency_corpus_load"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, _context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    let handles = self.handles.get();
    let stop = Arc::clone(&self.stop);
    Box::pin(async move {
      let task = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let store = &handles.features.store;
        let mut corpus = CORPUS.lock().expect("the run corpus mutex is not poisoned");
        match refresh(&mut corpus, store, &|| stop.load(Ordering::Relaxed)) {
          Ok(Some(records)) => tracing::info!(
            sessions = records.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "concurrency_corpus_loaded"
          ),
          Ok(None) => {}
          Err(error) => tracing::error!(error = %error, "concurrency_corpus_load_failed"),
        }
      });
      *self.task.lock().expect("the corpus task lock is never poisoned") = Some(task);
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      self.stop.store(true, Ordering::Relaxed);
      let task = self.task.lock().expect("the corpus task lock is never poisoned").take();
      if let Some(task) = task {
        task.await?;
      }
      Ok(())
    })
  }
}
