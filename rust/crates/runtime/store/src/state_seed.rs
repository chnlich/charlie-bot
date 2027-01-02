//! The task states that a process's first index build takes from the state database instead of the chat logs.
//!
//! [`Store::start_state_seed`] loads every session row's state and file marks on a thread of its own. The files
//! still decide: a row answers only while both marks equal the files on disk, so a session that changed, or has no
//! row, is read as always. The rows are a local of the first build and go with it, so no later build and no request
//! reads them.
//!
//! Only the prewarm, which starts after recovery, may use the rows ([`Store::arm_state_seed`]). A build that runs
//! earlier serves a decision of the recovery, so it drops them unread.
//!
//! The load opens the file without `quick_check`. When the background comparison later finds the file damaged,
//! [`Store::discard_seeded_states`] drops every state that came from a row and builds the index again.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::Builder;
use std::time::{Duration, Instant};

use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::text_repr::sha256_hex;
use charliebot_state_db::{FILE_NAME, FileMark, SessionSeed, stream_sessions};

use crate::event_types::FileIdentity;
use crate::lock::lock;
use crate::state_notes::{PendingSeed, SeedLoad};
use crate::task_tree_state::TaskState;
use crate::{Store, StoreResult};

type Rows = HashMap<String, SessionSeed>;

/// The rows of one start, held by its first index build.
pub(crate) struct SeedRows {
  rows: Rows,
  load_time: Duration,
  /// Why there are no rows.
  refusal: Option<String>,
  asked: AtomicUsize,
  answered: AtomicUsize,
}

impl Store {
  /// Start loading the session rows for the first index build of this process.
  pub fn start_state_seed(&self) {
    let path = self.cfg.charliebot_home.join(FILE_NAME);
    let spawned = Builder::new().name("state-seed".to_string()).spawn(move || load(path));
    match spawned {
      Ok(load) => {
        *lock(&self.state_live.seed.pending, "state seed") =
          Some(PendingSeed { load, armed: false });
      }
      Err(error) => {
        tracing::warn!(target: STORE_LOG_TARGET, %error, "state_seed_thread_failed");
      }
    }
  }

  /// Let the next index build use the rows. Recovery has finished.
  pub(crate) fn arm_state_seed(&self) {
    if let Some(pending) = lock(&self.state_live.seed.pending, "state seed").as_mut() {
      pending.armed = true;
    }
  }

  /// The rows for the index build that starts now: `Some` for the first build after a load started, waiting for the
  /// load to end.
  pub(crate) fn take_state_seed(&self) -> Option<SeedRows> {
    let pending = lock(&self.state_live.seed.pending, "state seed").take()?;
    let (loaded, load_time) = if pending.armed {
      pending
        .load
        .join()
        .unwrap_or_else(|_| (Err("the row load panicked".to_string()), Duration::ZERO))
    } else {
      (Err("an index was built before recovery ended".to_string()), Duration::ZERO)
    };
    let (rows, refusal) = match loaded {
      Ok(rows) => (rows, None),
      Err(refusal) => (Rows::new(), Some(refusal)),
    };
    let (asked, answered) = Default::default();
    Some(SeedRows { rows, load_time, refusal, asked, answered })
  }

  /// The state of `session_id` from its row, when the row's marks equal the present files: `identity` is the live
  /// log's, taken just before. The state enters the state cache under that identity.
  pub(crate) fn seeded_task_state(
    &self,
    seed: &SeedRows,
    session_id: &str,
    identity: Option<FileIdentity>,
    archive_offset: i64,
  ) -> StoreResult<Option<TaskState>> {
    seed.asked.fetch_add(1, Ordering::Relaxed);
    let Some(row) = seed.rows.get(session_id) else { return Ok(None) };
    let log = identity.map(|log| FileMark::agreed(log.size, log.mtime_ns as i64));
    // A metadata file whose stat fails matches no row, and the file read that follows reports it.
    let meta = FileMark::of(&self.metadata_path(session_id)).ok().flatten();
    if row.log_sig != log || meta.is_none() || row.meta_sig != meta {
      return Ok(None);
    }
    // A session with no archived event skips the archive listing. A wrong empty digest only makes the next append
    // walk the whole history.
    let archive_digest =
      if archive_offset == 0 { sha256_hex("") } else { self.archive_digest(session_id)? };
    let mut used = lock(&self.state_live.seed.used, "state seed use");
    if used.condemned {
      return Ok(None);
    }
    used.sessions.insert(session_id.to_string());
    self.cache_task_state_tail(session_id, identity, Some(archive_digest), &row.state);
    seed.answered.fetch_add(1, Ordering::Relaxed);
    Ok(Some(row.state.clone()))
  }

  /// The database is damaged: drop every state that came from a row, and build the index again from the files.
  pub(crate) fn discard_seeded_states(&self) {
    let sessions = {
      let mut used = lock(&self.state_live.seed.used, "state seed use");
      used.condemned = true;
      let sessions = std::mem::take(&mut used.sessions);
      let mut cache =
        self.task_state_tail_cache.lock().expect("task-state tail cache mutex is not poisoned");
      for session in &sessions {
        cache.remove(session);
      }
      sessions.len()
    };
    if sessions == 0 {
      return;
    }
    tracing::warn!(target: STORE_LOG_TARGET, sessions, "state_seed_discarded");
    self.discard_tree_index("state_db_damaged");
    if let Some(store) = self.self_handle.get().and_then(Weak::upgrade)
      && let Err(error) = store.spawn_tree_index_prewarm()
    {
      tracing::warn!(target: STORE_LOG_TARGET, %error, "tree_index_prewarm_failed");
    }
  }
}

impl SeedRows {
  /// The one line of a start: what the rows answered in a build of `sessions` sessions.
  pub(crate) fn log(&self, sessions: usize, states_time: Duration) {
    let rows_used = self.answered.load(Ordering::Relaxed);
    let reason = match &self.refusal {
      Some(refusal) => refusal.as_str(),
      None if self.asked.load(Ordering::Relaxed) == 0 => "every state was already held",
      None if rows_used == 0 => "no row matched its files",
      None => "",
    };
    tracing::info!(
      target: STORE_LOG_TARGET,
      rows_used,
      sessions_from_files = sessions - rows_used,
      load_ms = self.load_time.as_millis() as u64,
      states_ms = states_time.as_millis() as u64,
      reason,
      "task_state_seed"
    );
  }
}

/// Every session row of the database at `path`, all or none.
fn load(path: PathBuf) -> SeedLoad {
  let started = Instant::now();
  let mut rows = Rows::new();
  let read = stream_sessions(&path, false, |row| {
    rows.insert(row.id.clone(), row);
    Ok::<(), Infallible>(())
  });
  (read.map(|()| rows).map_err(|error| error.to_string()), started.elapsed())
}

#[cfg(test)]
#[path = "state_seed_tests.rs"]
mod tests;
