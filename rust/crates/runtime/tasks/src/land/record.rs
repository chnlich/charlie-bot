//! The landing record that `land` prints and the task session's `landing.json` holds, the states it can take, and the
//! record writes the landing's ends share. `land` and its gate modules both name these types.

use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::fsutil;
use serde::{Deserialize, Serialize};

use super::ci_gate::{self, CheckRow, ObservedRun};
use crate::web_screenshots::ScreenshotCheck;

pub const STATE_LANDED: &str = "landed";
pub const STATE_LANDED_NO_CI: &str = "landed-no-ci";
/// The record state of a branch delivery (`branch_delivery`): the reviewed branch is on origin, the base is unmoved.
pub const STATE_APPROVED_NOT_LANDED: &str = "approved-not-landed";
pub const STATE_WAITING: &str = "waiting";
/// A rebase at landing conflicted, and the landing wrote nothing. `error` names the conflicting paths and the base
/// commit; the task's review run resolves them as a conflict round of the chain. A conflict past the chain's last
/// conflict round records `landing-error` instead (`rebase_conflict`).
pub const STATE_REBASE_CONFLICT: &str = "rebase-conflict";
/// The task branch's head has a change that the review run's first review did not read. Nothing is landed or delivered,
/// and the server queues a new independent review of `sha`; `error` names that head and the reviewed one.
pub const STATE_REVIEW_NEEDED: &str = "review-needed";
pub const STATE_CI_FAILED: &str = "ci-failed";
pub const STATE_CI_NOT_STARTED: &str = "ci-not-started";
pub const STATE_CI_TIMEOUT: &str = "ci-timeout";
pub const STATE_PR_MERGE_REQUIRED: &str = "pr-merge-required";
/// A queued landing that ended in an error with no verdict on its commit: before its write, or after it. A record
/// in this state names its cause in `error`, and its queue entry is gone. When `pushed_at` is set, main holds the
/// commit. A rebase conflict past the chain's last conflict round also ends here, with its paths in `error`.
pub const STATE_LANDING_ERROR: &str = "landing-error";
/// Fix rounds one landing chain may make: each landing that follows a write of the chain, a rebase conflict, or a head
/// that moved after its review is one. A landing past the last allowed round is refused: main keeps the head that the
/// chain last wrote, and the task ends blocked. A head that a review moved past the limit is not refused: the limit
/// bounds the reviews a chain queues, and that head lands as usual (`review_rebase`).
pub const MAX_FIX_ROUNDS: i64 = 2;
/// The conflict rounds of one landing chain, counted apart from its fix rounds.
pub const MAX_CONFLICT_ROUNDS: i64 = 2;
/// Whether a record names a commit that its write put on main. A CI or `landing-error` state names one only when
/// `pushed_at` is set: a head refused before its write has no `pushed_at`, so it names no landed commit.
pub fn names_landed_commit(record: &LandingRecord) -> bool {
  match record.state.as_str() {
    STATE_LANDED | STATE_LANDED_NO_CI => true,
    STATE_CI_FAILED | STATE_CI_NOT_STARTED | STATE_CI_TIMEOUT | STATE_LANDING_ERROR => {
      record.pushed_at.is_some()
    }
    _ => false,
  }
}

/// A check failure that the head's red runs name and the reds it is judged against did not hold, as the head gate's
/// verdict reads it from GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewFailure {
  /// The required check that failed.
  pub check: String,
  /// The failing test's name, or `None` when the failure is not a test.
  pub test: Option<String>,
  /// The failed job step, when the failure is a step.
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
  pub pushed_at: Option<String>,
  pub rebase_retries: i64,
  /// The waiting entry of the landing queue this landing is in (`refs/land-queue/...`), while it waits.
  pub queue_ref: Option<String>,
  /// The main tip that the write of this commit replaced. Set once the commit is on main; it can sit several commits
  /// below the head when main moved between the head's push and the write.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub base_before: Option<String>,
  /// The fix rounds of this landing chain: 0 for its first landing, and each landing that follows a write or a head
  /// that moved after its review adds one.
  #[serde(default)]
  pub fix_rounds: i64,
  /// The conflict rounds of this landing chain: each landing that follows a rebase conflict adds one.
  #[serde(default)]
  pub conflict_rounds: i64,
  /// The sha that the chain's previous write put on main, which this landing's head fixes. A fix round whose base is
  /// that commit judges its failures as new: the commit it answers failed them, so none is inherited.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub prior_write: Option<String>,
  /// The change that the chain's latest approving landing approved: the review start of the landing whose review-start
  /// check passed. A head that equals it, or its clean rebase, lands without a fix round, whichever review started it.
  /// Every record that the chain writes after that landing carries it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub approved_sha: Option<String>,
  /// The new failures of a `ci-failed` record: a head the gate refused before its write keeps them in its record,
  /// since no later read judges it. A landed write's record holds none.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub new_failures: Option<Vec<NewFailure>>,
  /// The inputs of the landing's screenshot check (`review_gate`). The queued push judges them again before it writes
  /// main.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub screenshot_check: Option<ScreenshotCheck>,
  /// The cause of a `landing-error` record, as the landing names it; a `ci-failed` record of the pre-land check quotes its
  /// output here; a `ci-not-started` or `ci-timeout` record names the unsettled checks here; a `rebase-conflict` record names its conflicting paths and the base commit.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
}

/// The landing record's file beside a task session's `metadata.json` (`LANDING_FILE_NAME`).
pub const LANDING_FILE_NAME: &str = "landing.json";

/// How a queued landing ended: its record, or no record because a newer landing call of the task owns the landing.
#[derive(Debug)]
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
  serde_json::from_str(&text)
    .map(Some)
    .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
}

/// Writes the landing record whole: a queued command reads it while `land` may write it, so the text is staged under a
/// fresh name and renamed over the record in one step.
pub(crate) fn write_landing_record(
  session_dir: &Path,
  record: &LandingRecord,
) -> anyhow::Result<()> {
  let path = session_dir.join(LANDING_FILE_NAME);
  let text = serde_json::to_string_pretty(record).expect("the landing record serializes") + "\n";
  fsutil::atomic_write_text_renamed(&path, &text)
    .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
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
pub(super) fn write_queued_record(
  session_dir: &Path,
  queued: &str,
  record: &LandingRecord,
) -> anyhow::Result<bool> {
  if superseded(session_dir, queued)? {
    return Ok(false);
  }
  write_landing_record(session_dir, record)?;
  Ok(true)
}

/// The fix rounds that a chain still has after `prev`: a commit that moves the head opens one more (`moved_head`), so
/// a review may commit a fix while this is at least 1. With none left, a repair the review commits lands as usual, with
/// no further review. A chain with no record has all `MAX_FIX_ROUNDS`. A rebase conflict uses none of them.
pub(crate) fn fix_rounds_left(prev: Option<&LandingRecord>) -> i64 {
  MAX_FIX_ROUNDS - prev.map_or(0, |record| record.fix_rounds)
}

/// Whether the landing that wrote `record`, or the conflict it recorded, opened a round that the next landing
/// counts.
pub(crate) fn opens_round(record: &LandingRecord) -> bool {
  record.pushed_at.is_some() || record.state == STATE_REBASE_CONFLICT
}

/// What a landing carries from its chain's earlier landings.
pub(crate) struct Chain {
  pub fix_rounds: i64,
  pub conflict_rounds: i64,
  /// The chain's previous write (`LandingRecord::prior_write`).
  pub prior_write: Option<String>,
}

/// The rounds and the previous write that a landing after `prev` carries. A landing that follows a write of the chain is
/// one more fix round, whatever state that write ended in. A landing that follows a rebase conflict is one more conflict
/// round, which `rebase_conflict` opened. A record carries its chain's counts, so no state resets a cap. A record that
/// never wrote carries the write it was carrying.
pub(crate) fn chain_after(prev: Option<&LandingRecord>) -> anyhow::Result<Chain> {
  let Some(record) = prev else {
    return Ok(Chain { fix_rounds: 0, conflict_rounds: 0, prior_write: None });
  };
  let wrote = record.pushed_at.is_some();
  let fix_rounds = record.fix_rounds + i64::from(wrote);
  if fix_rounds > MAX_FIX_ROUNDS {
    anyhow::bail!(
      "the base branch holds {} after {} fix rounds; the next fix is refused and the task ends blocked",
      record.sha,
      record.fix_rounds
    );
  }
  Ok(Chain {
    fix_rounds,
    conflict_rounds: record.conflict_rounds + i64::from(record.state == STATE_REBASE_CONFLICT),
    prior_write: if wrote { Some(record.sha.clone()) } else { record.prior_write.clone() },
  })
}

/// The `landing-error` record of a landing that stopped on the commit of `template`, with its cause named. The record
/// holds no queue entry: the queued command released its own, or names in `error` why it could not.
pub(crate) fn errored(template: LandingRecord, error: &anyhow::Error) -> LandingRecord {
  LandingRecord {
    state: STATE_LANDING_ERROR.to_string(),
    error: Some(format!("{error:#}")),
    queue_ref: None,
    ..template
  }
}

/// The landing record `template` becomes once `runs` settled: the state, the check rows, and no queue entry, since
/// the entry is released by the write. A superseded or replaced run keeps no row: it holds no verdict, so the record
/// would otherwise read a cancelled check as a failure.
pub(crate) fn with_checks(
  template: LandingRecord,
  state: &str,
  runs: &[ObservedRun],
) -> LandingRecord {
  let held: Vec<&ObservedRun> = runs
    .iter()
    .filter(|run| {
      !ci_gate::superseded(run)
        && !ci_gate::replaced(run)
        && run.run_conclusion.as_deref() != Some("skipped")
    })
    .collect();
  LandingRecord {
    state: state.to_string(),
    checks: held.iter().map(|run| run.row()).collect(),
    queue_ref: None,
    new_failures: None,
    error: None,
    ..template
  }
}

/// The end of a queued command, once its claim is released. `named` is the sha that the command's record names: the
/// queued head before the command writes main, the written commit after it. An error ends that `waiting` record as
/// `landing-error` with its cause, so no record stays `waiting` once the command ends. A landing that failed before its
/// write keeps its error as the command's end. One that failed after its write, while main holds the commit, ends as
/// its record. A record that a newer call replaced, and an end that is not an error, keep their end.
pub(crate) fn end_queued(
  session_dir: &Path,
  named: &str,
  end: anyhow::Result<QueueEnd>,
) -> anyhow::Result<QueueEnd> {
  let Err(error) = &end else {
    return end;
  };
  let Some(record) = read_landing_record(session_dir)? else {
    return end;
  };
  if record.state != STATE_WAITING || record.sha != named {
    return end;
  }
  let cause = format!("{error:#}");
  tracing::error!(target: "charliebot_tasks", sha = %named, cause = %cause, "land_queued_command_ended_in_error");
  let written = record.pushed_at.is_some();
  let record = errored(record, error);
  if !write_queued_record(session_dir, named, &record)? {
    return Ok(QueueEnd::Superseded);
  }
  if written { Ok(QueueEnd::Record(Box::new(record))) } else { end }
}
