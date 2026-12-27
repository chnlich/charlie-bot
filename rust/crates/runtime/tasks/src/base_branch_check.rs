//! The dispatch check of a task's base branch: a base that the work run's launch would refuse creates no task.
//!
//! It runs the launch's own reads, the base resolution and, for a landing task, the landing base, and judges them as
//! the launch does. A full commit SHA is not judged for publication. The launch keeps its checks, because the branch can move in between. Only a verdict on the base refuses: when a read fails or outlasts
//! [`TIME_LIMIT`], the dispatch goes on and the launch decides.

use std::path::Path;
use std::time::Duration;

use charliebot_store::Store;
use charliebot_store::metadata::TaskSpec;

use crate::work_branch::{self, LandingBaseRefusal};
use crate::{delivery_mode, git};

/// Shorter than the time `charliebot delegate` waits for its answer, which the launch's remote limits are not.
const TIME_LIMIT: Duration = Duration::from_secs(20);

/// Refuses `spec` with the launch's text. A spec without a repository or a base branch has nothing to judge.
/// `remote_tip` is origin's tip of the base branch when the caller has just read it.
pub(crate) async fn check(
  store: &Store,
  dispatcher: &str,
  spec: &TaskSpec,
  remote_tip: Option<&str>,
) -> Result<(), String> {
  let (Some(repo), Some(base)) = (spec.repo_path.as_deref(), spec.base_branch.as_deref()) else {
    return Ok(());
  };
  let repo = Path::new(repo);
  let judged = async {
    let resolution = match git::resolve_base_branch(repo, base, remote_tip).await {
      Ok(resolution) => resolution,
      Err(error) if error.is_unanswered() => return Ok(()),
      Err(error) => return Err(error.to_string()),
    };
    if !delivery_mode::lands(spec.task_type) {
      return Ok(());
    }
    match work_branch::landing_base(store, repo, Some(dispatcher), base).await {
      Ok(landing) if !git::is_full_sha(base.trim()) => delivery_mode::require_published_base(
        spec.task_type,
        &landing,
        landing != base || resolution.published,
      ),
      Ok(_) => Ok(()),
      Err(error) => error
        .downcast_ref::<LandingBaseRefusal>()
        .map_or(Ok(()), |refusal| Err(refusal.to_string())),
    }
  };
  tokio::time::timeout(TIME_LIMIT, judged).await.unwrap_or(Ok(()))
}
