//! The landing record that `land` prints and the task session's `landing.json` holds, and the states it can take.
//! A leaf of the landing modules: `land` and its CI verdict module both name these types.

use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::fsutil;
use serde::{Deserialize, Serialize};

use super::ci_gate::CheckRow;
use crate::web_screenshots::ScreenshotCheck;

pub const STATE_LANDED: &str = "landed";
pub const STATE_LANDED_NO_CI: &str = "landed-no-ci";
/// The record state of a branch delivery (`branch_delivery`): the reviewed branch is on origin, the base is unmoved.
pub const STATE_APPROVED_NOT_LANDED: &str = "approved-not-landed";
pub const STATE_WAITING: &str = "waiting";
/// A rebase at landing conflicted, and the landing wrote nothing. `error` names the conflicting paths and the base
/// commit; the task's review run resolves them as a fix round of the chain. At the chain's last fix round the same state
/// is the chain's final step (`final_step_taken`): the review run makes the resolution, which is the
/// task branch rebased onto the base branch with only those paths changed, and the resolved head
/// then takes one final review. A resolution that changes another path is refused.
pub const STATE_REBASE_CONFLICT: &str = "rebase-conflict";
/// The task branch's head has a change that the review run's first review did not read. Nothing is landed or delivered,
/// and the server queues a new independent review of `sha`; `error` names that head and the reviewed one.
pub const STATE_REVIEW_NEEDED: &str = "review-needed";
/// The head that a chain's last review moved past the last fix round, with its own repair of a blocking defect, or the
/// head that a rebase conflict's final resolution leaves changed only at the conflicting paths. The server queues one
/// final review of `sha`, which makes no commit; a head that moves after that review is refused.
pub const STATE_FINAL_REVIEW_NEEDED: &str = "final-review-needed";
pub const STATE_CI_FAILED: &str = "ci-failed";
pub const STATE_CI_NOT_STARTED: &str = "ci-not-started";
pub const STATE_CI_TIMEOUT: &str = "ci-timeout";
pub const STATE_PR_MERGE_REQUIRED: &str = "pr-merge-required";
/// A queued landing that ended in an error with no verdict on its commit: before its write, or after it. A record
/// in this state names its cause in `error`, and its queue entry is gone. When `pushed_at` is set, main holds the
/// commit and its CI was not observed. A rebase conflict after the chain's final step also ends here, with its paths in
/// `error`.
pub const STATE_LANDING_ERROR: &str = "landing-error";
/// Fix rounds one landing chain may make: each landing that follows a write of the chain, a rebase conflict, or a head
/// that moved after its review is one. The landing past the last allowed round is refused: main keeps the head that the
/// chain last wrote, and the task ends blocked. The exceptions take the chain's one final step instead of a round: a
/// head that the chain's last review moved by its own repair takes one final review (`STATE_FINAL_REVIEW_NEEDED`), and a
/// rebase conflict at the last round takes its final resolution (`STATE_REBASE_CONFLICT`).
pub const MAX_FIX_ROUNDS: i64 = 2;
/// Whether a record names a commit that its write put on main. A CI or `landing-error` state names one only when
/// `pushed_at` is set: a head refused before its write has no `pushed_at`, so it names no landed commit.
pub fn names_landed_commit(record: &LandingRecord) -> bool {
  match record.state.as_str() {
    STATE_LANDED | STATE_LANDED_NO_CI => true,
    STATE_CI_FAILED | STATE_CI_NOT_STARTED | STATE_CI_TIMEOUT | STATE_LANDING_ERROR => record.pushed_at.is_some(),
    _ => false,
  }
}

/// A check failure that the landed commit adds over its parent, as `land` reads it back from GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewFailure {
  /// The required check that failed.
  pub check: String,
  /// The failing test's name, or `None` when the check names no test.
  pub test: Option<String>,
  /// The failed job step when the report names no failing test.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub step: Option<String>,
  /// The URL of the failing job.
  pub url: Option<String>,
  /// The note of the time limit that cut the job's JUnit report off: the step and its limit. Such a failure names no
  /// test.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cut_off: Option<String>,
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
  /// The fix rounds of this landing chain: 0 for its first landing, and each landing that follows a write, a rebase
  /// conflict or a head that moved after its review adds one.
  #[serde(default)]
  pub fix_rounds: i64,
  /// The sha that the chain's previous write put on main, which this landing's head fixes. A fix round whose base is
  /// that commit judges its failures as new: the commit it answers failed them, so none is inherited.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub prior_write: Option<String>,
  /// The change that the chain's latest approving landing approved: the review start of the landing whose review-start
  /// check passed. A head that equals it, or its clean rebase, lands without a fix round, whichever review started it.
  /// Every record that the chain writes after that landing carries it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub approved_sha: Option<String>,
  /// Whether the chain has taken its final step: the final review of a head that a review moved past the last fix round
  /// (`STATE_FINAL_REVIEW_NEEDED`), or the final resolution of a rebase conflict at the last fix round (a
  /// `STATE_REBASE_CONFLICT` record with this flag). A chain takes one. Every record the chain writes after that step
  /// carries the flag, since a queued landing reads only its waiting record, and a conflict after the step ends blocked.
  #[serde(default)]
  pub final_step_taken: bool,
  /// The new failures of a `ci-failed` record, or the failures a `landed` record's newest main repaired. A landed write's
  /// failures are read back from GitHub and not stored. A head that the gate refused before its write keeps them in its
  /// record, since no later read judges it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub new_failures: Option<Vec<NewFailure>>,
  /// The inputs of the landing's screenshot check (`review_gate`). The queued push judges them again before it writes
  /// main.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub screenshot_check: Option<ScreenshotCheck>,
  /// The cause of a `landing-error` record, as the landing names it; a `ci-timeout` record names the newest main's
  /// pending runs here when the head's failures wait on them; a `rebase-conflict` record names its conflicting paths
  /// and the base commit; a `landed` record names here the newest main commit that repaired the failures listed in
  /// `new_failures`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
}

/// The landing record's file beside a task session's `metadata.json` (`LANDING_FILE_NAME`).
pub const LANDING_FILE_NAME: &str = "landing.json";

/// How a queued landing ended: its record, or no record because a newer landing call of the task owns the landing.
pub enum QueueEnd {
  Record(Box<LandingRecord>),
  Superseded,
}

/// Read the task session directory's `landing.json`. A malformed record is an error, never a
/// silently fresh landing.
pub fn read_landing_record(session_dir: &Path) -> anyhow::Result<Option<LandingRecord>> {
  let path = session_dir.join(LANDING_FILE_NAME);
  let text = match std::fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(anyhow::anyhow!("{}: {error}", path.display())),
  };
  serde_json::from_str(&text).map(Some).map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
}

/// Writes the landing record whole: a queued command reads it while `land` may write it, so the text is staged under a
/// fresh name and renamed over the record in one step.
pub(crate) fn write_landing_record(session_dir: &Path, record: &LandingRecord) -> anyhow::Result<()> {
  let path = session_dir.join(LANDING_FILE_NAME);
  let text = serde_json::to_string_pretty(record).expect("the landing record serializes") + "\n";
  fsutil::atomic_write_text(&path, &text).map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
}

/// Whether a newer `land` call of the task replaced the landing that `queued` serves. `land` writes the session's
/// landing record for each head before it arms that head's command, so the record names the current head. The check
/// reads the record and never the session's worktree, which may hold any checkout or commit.
pub(super) fn superseded(session_dir: &Path, queued: &str) -> anyhow::Result<bool> {
  let record = read_landing_record(session_dir)?
    .ok_or_else(|| anyhow::anyhow!("{} holds no landing record", session_dir.display()))?;
  Ok(record.sha != queued)
}

/// The check a queued command of `sha` passes before it works: the session's landing record must exist and name
/// `sha`. `charliebot land` writes that record for the head it judged, so a `land queue run` for any other sha
/// names a head no landing checked, and is refused before a scratch worktree exists.
pub(super) fn require_queued_head(session_dir: &Path, sha: &str) -> anyhow::Result<()> {
  let record = read_landing_record(session_dir)?.ok_or_else(|| {
    anyhow::anyhow!(
      "{} holds no landing record; `charliebot land` writes it before the queue runs",
      session_dir.display()
    )
  })?;
  anyhow::ensure!(
    record.sha == sha,
    "the landing record names {}, but `charliebot land queue run` was called for {sha}; \
     run `charliebot land` for the head the review approved",
    record.sha
  );
  Ok(())
}

/// Writes `record`, a state of the queued landing of `queued`, only while the session's record still names `queued`, so
/// a command that a newer call superseded never overwrites that call's record. Returns whether the record was written.
pub(super) fn write_queued_record(session_dir: &Path, queued: &str, record: &LandingRecord) -> anyhow::Result<bool> {
  if superseded(session_dir, queued)? {
    return Ok(false);
  }
  write_landing_record(session_dir, record)?;
  Ok(true)
}

/// The fix rounds that a chain still has after `prev`: a commit that moves the head opens one more (`moved_head`), so
/// a review may commit a fix while this is at least 1. With none left, a review's repair of a blocking defect is the
/// chain's last commit and takes the final review. A chain with no record has all `MAX_FIX_ROUNDS`.
pub(crate) fn fix_rounds_left(prev: Option<&LandingRecord>) -> i64 {
  MAX_FIX_ROUNDS - prev.map_or(0, |record| record.fix_rounds)
}

/// Whether a landing state names a head that the server queues a review of: `review-needed`, or the chain's
/// `final-review-needed`.
pub fn is_moved_head_state(state: &str) -> bool {
  matches!(state, STATE_REVIEW_NEEDED | STATE_FINAL_REVIEW_NEEDED)
}

/// Whether the landing that wrote `record`, or the conflict it recorded, opened a fix round that the next landing counts.
/// A conflict at the last round is the chain's final step, which opens no round, as the final review opens none.
pub(crate) fn opens_round(record: &LandingRecord) -> bool {
  record.pushed_at.is_some() || (record.state == STATE_REBASE_CONFLICT && !record.final_step_taken)
}

/// The fix round and the chain's previous write that a landing after `prev` carries. A landing that follows a write of the
/// chain is one more fix round, whatever state that write ended in, and so is a landing that follows a conflict, which
/// opened the round (`rebase_conflict`). A record carries its chain's count, so no state resets the cap. A record that
/// never wrote carries the write it was carrying.
pub(crate) fn chain_after(prev: Option<&LandingRecord>) -> anyhow::Result<(i64, Option<String>)> {
  let Some(record) = prev else {
    return Ok((0, None));
  };
  let wrote = record.pushed_at.is_some();
  let rounds = record.fix_rounds + i64::from(opens_round(record));
  if rounds > MAX_FIX_ROUNDS {
    anyhow::bail!(
      "the base branch holds {} after {} fix rounds; the next fix is refused and the task ends blocked",
      record.sha,
      record.fix_rounds
    );
  }
  let prior_write = if wrote { Some(record.sha.clone()) } else { record.prior_write.clone() };
  Ok((rounds, prior_write))
}
