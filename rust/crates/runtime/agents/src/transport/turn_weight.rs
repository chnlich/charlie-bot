//! The cpu weight of a running manager turn's session cgroup. A turn whose input holds a message of the user runs at
//! `USER_TURN_WEIGHT`, every other run at `SESSION_WEIGHT`.
//!
//! A turn holds its [`TurnWeight`] from its start to its end. Every weight write happens under one lock, so a spawn into
//! the cgroup during the turn keeps the raised weight, and no end-of-turn write lands after a later turn's start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use charliebot_core::cgroup::{
  CPU_WEIGHT_FILE_NAME, SESSION_WEIGHT, SessionCgroupConfig, USER_TURN_WEIGHT, agents_slice_dir,
  session_cgroup_path,
};
use charliebot_core::logging::AGENTS_LOG_TARGET;

use super::hierarchy::open_hierarchy;

/// The running turns by session cgroup directory; the value says whether the turn's weight is raised.
static TURNS: Mutex<BTreeMap<PathBuf, bool>> = Mutex::new(BTreeMap::new());

pub(crate) struct Turns(MutexGuard<'static, BTreeMap<PathBuf, bool>>);

impl Turns {
  /// The weight that a spawn writes to the cgroup at `path`.
  pub(crate) fn weight_of(&self, path: &Path) -> u64 {
    if self.0.get(path) == Some(&true) { USER_TURN_WEIGHT } else { SESSION_WEIGHT }
  }
}

pub(crate) fn turns() -> Turns {
  Turns(TURNS.lock().expect("turn weight mutex is not poisoned"))
}

/// The session cgroup whose cpu weight this server manages, or `None` when a spawn would write none.
fn weighted_path(config: &SessionCgroupConfig, session_id: &str) -> Option<PathBuf> {
  (config.enable_cpu_weight && config.memory_max_mb > 0)
    .then(|| session_cgroup_path(&agents_slice_dir(&config.base_dir), session_id))
}

/// Write `weight` to the cgroup at `path`. A cgroup that does not exist takes its weight from the spawn that creates it.
/// A failed write is logged and fails nothing.
fn write_weight(path: &Path, weight: u64) {
  if !path.is_dir() {
    return;
  }
  let written = open_hierarchy(path).and_then(|hierarchy| {
    hierarchy.root().control(CPU_WEIGHT_FILE_NAME)?.write(weight.to_string())
  });
  if let Err(error) = written {
    tracing::warn!(target: AGENTS_LOG_TARGET, path = %path.display(), weight, error = %error, "session_cgroup_weight_failed");
  }
}

/// One manager turn's hold on its session's weight. Dropping it ends the turn and writes `SESSION_WEIGHT`.
#[must_use]
pub struct TurnWeight(Option<PathBuf>);

impl TurnWeight {
  /// Start the turn. `from_user` raises the weight. A turn without it writes nothing here, so a turn that a restarted
  /// server takes over keeps the weight it has.
  pub fn begin(config: &SessionCgroupConfig, session_id: &str, from_user: bool) -> Self {
    let path = weighted_path(config, session_id);
    if let Some(path) = &path {
      let mut turns = turns();
      turns.0.insert(path.clone(), from_user);
      if from_user {
        write_weight(path, USER_TURN_WEIGHT);
      }
    }
    Self(path)
  }

  /// Let the turn's process go on running at its present weight, for the server that takes the turn over.
  pub fn keep(mut self) {
    if let Some(path) = self.0.take() {
      turns().0.remove(&path);
    }
  }
}

impl Drop for TurnWeight {
  fn drop(&mut self) {
    if let Some(path) = self.0.take() {
      let mut turns = turns();
      turns.0.remove(&path);
      write_weight(&path, SESSION_WEIGHT);
    }
  }
}

/// Raise the weight of the session's running turn, which a message of the user joined. A session with no running turn
/// stays as it is.
pub fn raise(config: &SessionCgroupConfig, session_id: &str) {
  let Some(path) = weighted_path(config, session_id) else { return };
  let mut turns = turns();
  if let Some(from_user) = turns.0.get_mut(&path) {
    *from_user = true;
    write_weight(&path, USER_TURN_WEIGHT);
  }
}

/// Write `SESSION_WEIGHT` for a session whose turn ended with no server following it.
pub fn reset(config: &SessionCgroupConfig, session_id: &str) {
  let Some(path) = weighted_path(config, session_id) else { return };
  let turns = turns();
  if !turns.0.contains_key(&path) {
    write_weight(&path, SESSION_WEIGHT);
  }
}
