//! Landing the work branch after a loop, and the iteration's commit delta.

use std::path::Path;

use charliebot_store::metadata::{BASE_BRANCH_FIELD, UtcDateTime};
use charliebot_tasks::git;
use serde_json::{Value, json};

use crate::LOG_TARGET;
use crate::wire;

/// The tip after an iteration and the commits it added over `tip_before`. A failed count leaves the commit count at
/// zero.
pub async fn commit_delta(wt_path: &Path, tip_before: &str) -> (String, i64) {
  let tip_after = git::git_rev_parse(wt_path, "HEAD").await.unwrap_or_default();
  let mut commits_added = 0;
  if !tip_before.is_empty() && !tip_after.is_empty() {
    let range = format!("{tip_before}..{tip_after}");
    if let Some(count) = git::git_rev_list_count(wt_path, &range).await {
      commits_added = count;
    }
  }
  (tip_after, commits_added)
}

/// The branch tip at `time`, from the branch's reflog; empty when git cannot say. It is the tip an iteration that
/// started at `time` began from.
pub(crate) async fn tip_at(wt_path: &Path, work_branch: &str, time: UtcDateTime) -> String {
  let at = format!("{work_branch}@{{{} +0000}}", time.into_inner().unix_timestamp());
  git::git_rev_parse(wt_path, &at).await.unwrap_or_default()
}

/// Whether origin's `base_branch` already holds the tip of `work_branch`.
async fn remote_holds(repo: &Path, base_branch: &str, work_branch: &str) -> bool {
  let Some(tip) = git::git_rev_parse(repo, work_branch).await else { return false };
  let base = charliebot_core::git::remote_ref(base_branch);
  git::git_verify_commit_landed(repo, &base, &tip).await.0
}

/// The fixed sentence a blocked loop's report opens with.
pub fn blocked_loop_summary(iteration: i64, reason: &str) -> String {
  format!(
    "Improve loop blocked on iteration {iteration}: {reason}. \
     No further iterations were spawned; decide whether to wait, switch backend, or relaunch."
  )
}

/// The landing decision of a finished loop and the end error its report carries.
pub struct Landing {
  /// The merge result the payload carries, `None` when no landing was decided (a best-effort branch push only).
  pub merge_result: Option<Value>,
  /// The text the final report carries after the sentence, `None` when every push succeeded.
  pub end_error: Option<String>,
}

/// The landing decision for the work branch once the iteration loop ends. A merge-back with summaries and no stop
/// fast-forwards `work_branch` onto `base_branch`. When that push fails, the bare branch is pushed for the parent to
/// land by hand. Otherwise the branch is pushed best-effort.
pub async fn land_work_branch_after_loop(
  resolved_repo: &Path,
  work_branch: &str,
  base_branch: &str,
  merge_back: bool,
  stopped_by_user: bool,
  summary_count: usize,
  session_id: &str,
) -> Landing {
  if merge_back && !stopped_by_user && summary_count > 0 {
    let (ok, push_err) = git::git_push_refspec(resolved_repo, work_branch, base_branch).await;
    // A server that stopped after the push lands finds the base moved on past the work: it is landed all the same.
    if ok || remote_holds(resolved_repo, base_branch, work_branch).await {
      return Landing {
        merge_result: Some(json!({"merged": true, (BASE_BRANCH_FIELD): base_branch})),
        end_error: None,
      };
    }
    tracing::warn!(
      target: LOG_TARGET,
      session = session_id,
      error = push_err.as_str(),
      "improve_loop_landing_ff_push_failed"
    );
    let (ok_push, push_branch_err) = git::git_push_branch(resolved_repo, work_branch).await;
    let end_error = if ok_push {
      format!(
        "The fast-forward landing onto {base_branch} failed ({push_err}); \
         the work branch was pushed to origin."
      )
    } else {
      tracing::warn!(
        target: LOG_TARGET,
        session = session_id,
        error = push_branch_err.as_str(),
        "improve_loop_work_branch_push_failed"
      );
      format!(
        "The fast-forward landing onto {base_branch} failed ({push_err}); \
         pushing the work branch to origin also failed ({push_branch_err})."
      )
    };
    return Landing {
      merge_result: Some(json!({
        "merged": false,
        "error": push_err,
        (wire::WORK_BRANCH): work_branch,
        (BASE_BRANCH_FIELD): base_branch,
      })),
      end_error: Some(end_error),
    };
  }
  let (ok, push_err) = git::git_push_branch(resolved_repo, work_branch).await;
  if !ok {
    tracing::warn!(target: LOG_TARGET, session = session_id, error = push_err.as_str(), "improve_loop_push_failed");
    return Landing {
      merge_result: None,
      end_error: Some(format!("Pushing the work branch to origin failed ({push_err}).")),
    };
  }
  Landing { merge_result: None, end_error: None }
}
