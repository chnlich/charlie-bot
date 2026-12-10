//! The landing record that `land` prints and the task session's `landing.json` holds, and the states it can take.
//! A leaf of the landing modules: `land` and its CI verdict module both name these types.

use serde::{Deserialize, Serialize};

use super::ci_gate::CheckRow;
use crate::web_screenshots::ScreenshotCheck;

pub const STATE_LANDED: &str = "landed";
pub const STATE_LANDED_NO_CI: &str = "landed-no-ci";
/// The record state of a branch delivery (`branch_delivery`): the reviewed branch is on origin, the base is unmoved.
pub const STATE_APPROVED_NOT_LANDED: &str = "approved-not-landed";
pub const STATE_WAITING: &str = "waiting";
pub const STATE_REBASE_CONFLICT: &str = "rebase-conflict";
pub const STATE_CI_FAILED: &str = "ci-failed";
pub const STATE_CI_NOT_STARTED: &str = "ci-not-started";
pub const STATE_CI_TIMEOUT: &str = "ci-timeout";
pub const STATE_PR_MERGE_REQUIRED: &str = "pr-merge-required";
/// A landing that failed after or while it wrote main, with no verdict on its commit. A record in this state names its
/// cause in `error`. When `pushed_at` is set, main holds the commit and its CI was not observed.
pub const STATE_LANDING_ERROR: &str = "landing-error";

/// A check failure that the landed commit adds over its parent, as `land` reads it back from GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewFailure {
  /// The required check that failed.
  pub check: String,
  /// The failing test's name, or `None` when the check names no test.
  pub test: Option<String>,
  /// The URL of the failing job.
  pub url: Option<String>,
}

/// The landing record the plan's schema pins: one JSON object on stdout, the same content in the
/// task session directory's `landing.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingRecord {
  pub state: String,
  pub repo: String,
  pub base: String,
  pub sha: String,
  pub pr_url: Option<String>,
  pub checks: Vec<CheckRow>,
  pub head_pushed_at: Option<String>,
  pub ci_passed_at: Option<String>,
  pub pushed_at: Option<String>,
  pub rebase_retries: i64,
  /// The waiting entry of the landing queue this landing is in (`refs/land-queue/...`), while it waits.
  pub queue_ref: Option<String>,
  /// The main tip that the write of this commit replaced. Set once the commit is on main; a `ci-failed` record reads
  /// its new failures back against this commit, which may be several commits below the head.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub base_before: Option<String>,
  /// The fix rounds of this landing chain: 0 for its first landing, and each landing after a write adds one.
  #[serde(default)]
  pub fix_rounds: i64,
  /// The new failures of a `ci-failed` record, read back from GitHub by `land`. Never written to `landing.json`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub new_failures: Option<Vec<NewFailure>>,
  /// The inputs of the landing's screenshot check (`review_gate`). The queued push judges them again before it writes
  /// main.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub screenshot_check: Option<ScreenshotCheck>,
  /// The cause of a `landing-error` record, as the landing names it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
}
