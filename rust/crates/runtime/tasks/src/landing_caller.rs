//! Who may land a task: the caller check that every landing and merge verb runs before it acts.
//!
//! The caller is the run that the token in `CHARLIEBOT_RUN_TOKEN` names. The token is verified with the operator access
//! key. A call that carries no token is not an agent run and passes. Two rules refuse a verified caller:
//!
//! - a review run whose work run delivered no commit only verifies its report (`landing_refusal`);
//! - the work run of an implement task never lands its own change: the review run lands an implement task after its
//!   clean verdict (`implement_work_refusal`).
//!
//! `charliebot land`, `charliebot land queue run` and `charliebot land queue pr-merge` (and `run --pr-merge`) each call
//! `refuse_caller` before they touch the landing queue, a PR or a trigger, so one check covers every verb that lands or
//! merges.

use std::path::{Path, PathBuf};

use charliebot_core::config::sessions_dir_in;
use charliebot_core::run_kind::RunKind;
use charliebot_store::layout;
use charliebot_store::metadata::{TaskSpec, TaskType};
use charliebot_store::run_logs::RAW_LOG_NAME;
use charliebot_store::run_records::RunRecord;

use crate::caller_identity;

/// The review start a verified repo-review caller recorded on its run: the task-branch head its first review saw.
/// The landing entries compare the branch head against `sha` and refuse a head that moved after the review
/// started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewStart {
  /// The review run that carries the record.
  pub run_id: String,
  /// The full sha of the task-branch head when the first review started.
  pub sha: String,
}

/// Verify the caller of a landing or merge call. A call that names its session (`call_session`) needs a token that
/// binds that session; a call that names none acts on the token's own session. A call without a token is not an agent
/// run and returns `None`. The work run of an implement task is refused here.
pub fn verify_caller(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<caller_identity::CallerIdentity>> {
  let Some(token) = caller_run_token else {
    return Ok(None);
  };
  let caller = caller_identity::verify(home, token)?;
  if let Some(session) = call_session {
    anyhow::ensure!(
      caller.claims.session_id == session,
      "the run token names session {} but the landing call acts on session {session}",
      caller.claims.session_id
    );
  }
  if let Some(refusal) = implement_work_refusal(&caller.run, caller.task.as_ref()) {
    anyhow::bail!("{refusal}");
  }
  Ok(Some(caller))
}

/// Refuse a landing or merge call from a run whose review record refuses it, and return the review start a repo
/// review run recorded. `land` makes the same checks apart from this function: it reads the landing record first, so
/// a repeat call of a head that already landed or waits returns that record (`ReviewGuard::check_head`).
pub fn refuse_caller(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<ReviewStart>> {
  let Some(caller) = verify_caller(home, caller_run_token, call_session)? else {
    return Ok(None);
  };
  let guard = ReviewGuard::of_run(Some(&caller.run));
  guard.refuse_landing(&sessions_dir_in(home).join(&caller.claims.session_id))?;
  Ok(guard.start)
}

/// The review start of a caller that is a repo review run: `Some` only when its record holds the sha its first
/// review recorded. Every other caller — a work run, a manager turn, a review of a task without a repository —
/// carries none, and `landing_refusal` refuses a repo review run whose record lacks the sha.
fn review_start_of(caller: &RunRecord) -> Option<ReviewStart> {
  if caller.kind != RunKind::Review || caller.repo_path.as_deref().is_none_or(str::is_empty) {
    return None;
  }
  let sha = caller.review_start_sha.clone()?;
  Some(ReviewStart { run_id: caller.id.clone(), sha })
}

/// The review guard of a landing call: the review start a repo review run recorded, and the refusal its record earns.
/// `land` computes it from the verified caller before the landing record is read, and `land_in` checks it after the
/// settled return of a repeat call, so a refusal never blocks a head that already landed or waits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewGuard {
  /// The review start that `refuse_moved_review_head` compares the head with.
  pub start: Option<ReviewStart>,
  /// The refusal `landing_refusal` gives the caller's record, without the clause that names the landing record.
  pub refusal: Option<String>,
}

impl ReviewGuard {
  /// The guard of a call from `run`, the run its token names. A call that no run makes has none.
  pub fn of_run(run: Option<&RunRecord>) -> Self {
    let Some(run) = run else {
      return Self::default();
    };
    Self { start: review_start_of(run), refusal: landing_refusal(run) }
  }

  /// Raise the refusal, if the record has one, and name the landing record in `session_dir` that it leaves unchanged.
  pub fn refuse_landing(&self, session_dir: &Path) -> anyhow::Result<()> {
    if let Some(refusal) = &self.refusal {
      anyhow::bail!("{refusal} {}", unchanged_note(session_dir)?);
    }
    Ok(())
  }

  /// Refuse the record's refusal, then a head that moved past the review start.
  pub fn check_head(&self, head: &str, session_dir: &Path) -> anyhow::Result<()> {
    self.refuse_landing(session_dir)?;
    refuse_moved_review_head(self.start.as_ref(), head, session_dir)
  }
}

/// Refuse a landing whose worktree head moved past the sha the caller's first review recorded: a commit, an amend
/// or a rebase after the review started needs a new independent review of the new head. `head` is the worktree's
/// current head, which the caller reads before this check; a call with no review start passes.
pub fn refuse_moved_review_head(
  review_start: Option<&ReviewStart>,
  head: &str,
  session_dir: &Path,
) -> anyhow::Result<()> {
  let Some(start) = review_start else {
    return Ok(());
  };
  if head != start.sha {
    let note = unchanged_note(session_dir)?;
    anyhow::bail!(
      "review run {} refuses to land: the task branch head is {head}, but its first review recorded {}; \
       a commit, amend or rebase after the review started needs a new independent review of the new head. \
       The delegator should re-dispatch the task. {note}",
      start.run_id,
      start.sha
    );
  }
  Ok(())
}

/// The clause a refusal adds to name the landing record it leaves unchanged: the state and commit the record holds,
/// or that the session holds none.
fn unchanged_note(session_dir: &Path) -> anyhow::Result<String> {
  Ok(match crate::land::read_landing_record(session_dir)? {
    Some(record) => {
      format!("The landing record is unchanged: it holds state {} at commit {}.", record.state, record.sha)
    }
    None => "The session holds no landing record, so none is changed.".to_string(),
  })
}

/// The review run that lands a web page change: its token must verify and its run kind must be review. Returns the run's raw
/// event stream, which shows the reads that the screenshot check judges. A call with no token, and a call from any other
/// run, is refused, because the landing of a web page change is the review's step after it reads the screenshots.
pub fn require_review_caller(home: &Path, caller_run_token: Option<&str>) -> anyhow::Result<PathBuf> {
  let token = caller_run_token.ok_or_else(|| {
    anyhow::anyhow!(
      "a landing of a web page change is made by the task's review run, which carries CHARLIEBOT_RUN_TOKEN; this call \
       carries no token"
    )
  })?;
  let caller = caller_identity::verify(home, token)?;
  anyhow::ensure!(
    caller.run.kind == RunKind::Review,
    "run {} refuses to land a web page change: only the task's review run lands one, after it reads the screenshots",
    caller.run.id
  );
  let session_dir = sessions_dir_in(home).join(&caller.claims.session_id);
  Ok(layout::runs_dir(&session_dir).join(&caller.claims.run_id).join(RAW_LOG_NAME))
}

/// The refusal for a `charliebot land` call that a review run of a repo task makes when its work delivered no commit,
/// or when its record holds no count. `None` lets the call through, and every other caller passes unchanged.
pub(crate) fn landing_refusal(caller: &RunRecord) -> Option<String> {
  if caller.kind != RunKind::Review || caller.repo_path.as_deref().is_none_or(str::is_empty) {
    return None;
  }
  let work = caller.review_of_run_id.as_deref().unwrap_or_default();
  match caller.work_commits {
    Some(count) if count > 0 => match &caller.review_start_sha {
      Some(_) => None,
      None => Some(format!(
        "review run {} refuses to land: its record holds no review start sha for work run {work}, so the branch \
         head it reviewed cannot be verified. The delegator should re-dispatch the task.",
        caller.id
      )),
    },
    Some(_) => Some(format!(
      "review run {} refuses to land: work run {work} delivered no commit, so this review only verifies its report \
       and does not land. The delegator should resolve the blocker the report names and re-dispatch the task.",
      caller.id
    )),
    None => Some(format!(
      "review run {} refuses to land: its record holds no commit count for work run {work}, so the work side's \
       delivery cannot be verified. The delegator should re-dispatch the task.",
      caller.id
    )),
  }
}

/// The refusal for the work run of an implement task that calls a landing or merge verb. Every other run passes: the
/// work run of a quick-edit or script-run task, and of a task whose record names no type, lands as it always has.
pub(crate) fn implement_work_refusal(caller: &RunRecord, task: Option<&TaskSpec>) -> Option<String> {
  let implement = task.and_then(|task| task.task_type) == Some(TaskType::Implement);
  (caller.kind == RunKind::Work && implement).then(|| {
    format!(
      "work run {} refuses to land: the review run lands an implement task after its clean verdict. This run stops \
       after its commit and reports it; the review run lands the change.",
      caller.id
    )
  })
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn run(kind: &str) -> RunRecord {
    serde_json::from_value(json!({
      "id": "run-1",
      "session_id": "task-session",
      "kind": kind,
    }))
    .expect("the run record parses")
  }

  fn task(task_type: Option<&str>) -> TaskSpec {
    serde_json::from_value(json!({ "goal": "a synthetic goal", "task_type": task_type })).expect("the task spec parses")
  }

  #[test]
  fn the_work_run_of_an_implement_task_is_the_only_work_run_refused() {
    let implement = task(Some("implement"));
    assert!(implement_work_refusal(&run("work"), Some(&implement)).is_some_and(|refusal| refusal.contains("run-1")));
    assert_eq!(implement_work_refusal(&run("review"), Some(&implement)), None);
    assert_eq!(implement_work_refusal(&run("manager_turn"), Some(&implement)), None);
    for quick in [Some("quick-edit"), Some("script-run"), None] {
      assert_eq!(implement_work_refusal(&run("work"), Some(&task(quick))), None);
    }
    assert_eq!(implement_work_refusal(&run("work"), None), None);
  }

  #[test]
  fn a_run_without_a_repository_has_no_count_and_no_refusal() {
    let run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
    }))
    .expect("the review run record parses");
    assert_eq!(landing_refusal(&run), None);
  }

  #[test]
  fn a_review_run_refuses_on_a_zero_count_and_on_a_missing_count_and_passes_on_a_commit() {
    let mut run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/repo",
      "work_commits": 0,
    }))
    .expect("the review run record parses");
    assert!(landing_refusal(&run).is_some_and(|refusal| refusal.contains("work-run")));
    run.work_commits = None;
    assert!(landing_refusal(&run).is_some());
    run.work_commits = Some(2);
    run.review_start_sha = Some("a".repeat(40));
    assert_eq!(landing_refusal(&run), None);
  }

  #[test]
  fn a_review_run_whose_record_predates_the_review_start_is_refused() {
    let mut run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/repo",
      "work_commits": 2,
    }))
    .expect("the review run record parses");
    let refusal = landing_refusal(&run).expect("a record without the review start is refused");
    assert!(refusal.contains("no review start sha"), "{refusal}");
    assert!(refusal.contains("work-run"), "{refusal}");
    run.review_start_sha = Some("b".repeat(40));
    assert_eq!(landing_refusal(&run), None);
  }

  #[test]
  fn the_review_start_reaches_only_a_repo_review_run_whose_record_holds_it() {
    let review: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/repo",
      "work_commits": 2,
      "review_start_sha": "c".repeat(40),
    }))
    .expect("the review run record parses");
    assert_eq!(review_start_of(&review), Some(ReviewStart { run_id: "review-run".to_string(), sha: "c".repeat(40) }));

    let mut no_repo: RunRecord = review.clone();
    no_repo.repo_path = None;
    assert_eq!(review_start_of(&no_repo), None, "a review without a repository carries no start");

    let mut no_sha: RunRecord = review.clone();
    no_sha.review_start_sha = None;
    assert_eq!(review_start_of(&no_sha), None);

    let work: RunRecord = serde_json::from_value(json!({
      "id": "work-run",
      "session_id": "task-session",
      "kind": "work",
      "repo_path": "/repo",
      "review_start_sha": "d".repeat(40),
    }))
    .expect("the work run record parses");
    assert_eq!(review_start_of(&work), None, "only a review run carries a review start");
  }

  #[test]
  fn a_review_guard_names_the_landing_record_its_refusals_leave_unchanged() {
    let session = tempfile::tempdir().expect("temporary directory is available");
    let mut review: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/repo",
      "work_commits": 2,
    }))
    .expect("the review run record parses");
    let refusal = ReviewGuard::of_run(Some(&review))
      .refuse_landing(session.path())
      .expect_err("a review run without a review start is refused")
      .to_string();
    assert!(refusal.contains("no review start sha"), "{refusal}");
    assert!(refusal.ends_with("The session holds no landing record, so none is changed."), "{refusal}");

    review.review_start_sha = Some("a".repeat(40));
    let guard = ReviewGuard::of_run(Some(&review));
    guard.refuse_landing(session.path()).expect("a review run with its review start passes");
    guard.check_head(&"a".repeat(40), session.path()).expect("the reviewed head passes");
    let moved = guard
      .check_head(&"b".repeat(40), session.path())
      .expect_err("a head that moved past the review start is refused")
      .to_string();
    assert!(moved.contains("re-dispatch the task"), "{moved}");
    assert!(moved.ends_with("The session holds no landing record, so none is changed."), "{moved}");
    assert_eq!(ReviewGuard::of_run(None), ReviewGuard::default());
  }
}
