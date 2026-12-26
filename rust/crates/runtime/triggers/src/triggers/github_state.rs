//! What the `github_tests` watches hold across reads: the `gh` runner, the read interval and each target's last good
//! read. A leaf of the trigger modules, so the manager's state can name it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use charliebot_tasks::commit_tests::FailedTest;
use charliebot_tasks::github_api::{GhOutput, run_host_gh};
use futures_util::future::BoxFuture;

/// The time between two reads of one watch. A read is at most five requests, and GitHub does not count the unchanged
/// ones against the 5000 requests an hour.
const GITHUB_POLL: Duration = Duration::from_secs(60);

/// Runs `gh` with the given arguments.
pub(super) type GhRunner =
  Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, anyhow::Result<GhOutput>> + Send + Sync>;

/// What the last good read of one target showed.
pub(super) struct LastRead {
  /// The target's label with its counts, such as `o/r#1: 3 passed / 1 FAILED / 0 other`.
  pub(super) summary: String,
  pub(super) failed: Vec<FailedTest>,
  pub(super) done: bool,
}

pub(super) struct GithubWatches {
  pub(super) run: GhRunner,
  pub(super) interval: Duration,
  /// The last good read of each target, by trigger id and target label.
  last: StdMutex<HashMap<(String, String), LastRead>>,
}

impl GithubWatches {
  pub(super) fn new(home: PathBuf) -> Self {
    let run: GhRunner = Arc::new(move |args| {
      let home = home.clone();
      Box::pin(async move { run_host_gh(&home, &args).await })
    });
    Self { run, interval: GITHUB_POLL, last: StdMutex::new(HashMap::new()) }
  }

  pub(super) fn forget(&self, trigger_id: &str) {
    self.lock().retain(|(id, _), _| id != trigger_id);
  }

  pub(super) fn lock(&self) -> MutexGuard<'_, HashMap<(String, String), LastRead>> {
    self.last.lock().expect("the GitHub watch map is not poisoned")
  }
}
