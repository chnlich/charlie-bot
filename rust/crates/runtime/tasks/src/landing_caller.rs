//! Who may land a task: the caller check that every landing and merge verb runs before it acts.
//!
//! The caller is the run that the token in `CHARLIEBOT_RUN_TOKEN` names. The token is verified with the operator access
//! key. A call that carries no token is not an agent run and passes. Two verbs gate a verified caller, and they differ
//! in which runs they admit:
//!
//! - `charliebot land` (and its branch delivery, and `charliebot land queue run --sha`) admits only an unarchived review
//!   run. An archived review session and a work run of any task type, a manager turn, an iteration or a scheduled step
//!   are refused before landing state is read. The gate is `verify_land_caller`, and `refuse_land_caller` for the calls
//!   that also refuse a review run whose record refuses it.
//! - `charliebot land queue pr-merge` and `run --pr-merge` merge an existing pull request. They admit every run except
//!   the work run of an implement task, which never lands its own change (`implement_work_refusal`), and a review run
//!   whose work run delivered no commit (`landing_refusal`). The gate is `verify_caller` and `refuse_caller`.
//!
//! The review record refusal (`ReviewGuard::refuse_landing`) runs in `land_in` after the landed and waiting returns of a
//! repeat `charliebot land` call, so that call returns its record instead of a refusal.

use std::path::{Path, PathBuf};

use charliebot_core::config::sessions_dir_in;
use charliebot_core::run_kind::RunKind;
use charliebot_store::layout;
use charliebot_store::metadata::{TaskSpec, TaskType};
use charliebot_store::run_logs::RAW_LOG_NAME;
use charliebot_store::run_records::RunRecord;

use crate::caller_identity::{self, CallerIdentity};

/// The review start a verified repo-review caller recorded on its run: the task-branch head that the review run read.
/// The landing entries compare the branch head against `sha`. A head that moved after the review started lands only
/// when its change is the reviewed one (`land/review_rebase.rs`); any other head is recorded as `review-needed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewStart {
  /// The review run that carries the record.
  pub run_id: String,
  /// The full sha of the task-branch head that the review run read when it started (its `review_start_sha`).
  pub sha: String,
}

/// Verify the token of a landing or merge call and the session it binds. A call that names its session
/// (`call_session`) needs a token that binds that session; a call that names none acts on the token's own session. A
/// call without a token is not an agent run and returns `None`.
fn verify_token(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<CallerIdentity>> {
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
  Ok(Some(caller))
}

/// Verify the caller of a `charliebot land queue pr-merge` or `run --pr-merge` call. The work run of an implement task
/// is refused here; every other run passes.
pub fn verify_caller(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<CallerIdentity>> {
  let Some(caller) = verify_token(home, caller_run_token, call_session)? else {
    return Ok(None);
  };
  if let Some(refusal) = implement_work_refusal(&caller.run, caller.task.as_ref()) {
    anyhow::bail!("{refusal}");
  }
  Ok(Some(caller))
}

/// Verify the caller of a `charliebot land` call, which admits only an unarchived review run. `land` calls it before it
/// reads the session's landing record or the venue, so a refused caller touches no git, queue or PR state.
pub fn verify_land_caller(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<CallerIdentity>> {
  let Some(caller) = verify_token(home, caller_run_token, call_session)? else {
    return Ok(None);
  };
  if caller.run.kind == RunKind::Review && caller.archived {
    anyhow::bail!("review task session {} is archived and cannot land", caller.claims.session_id);
  }
  if let Some(refusal) = land_kind_refusal(&caller.run) {
    anyhow::bail!("{refusal}");
  }
  Ok(Some(caller))
}

/// Refuse a `charliebot land queue pr-merge` or `run --pr-merge` call from a run whose review record refuses it, and
/// return the review start a repo review run recorded.
pub fn refuse_caller(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<ReviewStart>> {
  let Some(caller) = verify_caller(home, caller_run_token, call_session)? else {
    return Ok(None);
  };
  refuse_on_record(home, &caller)
}

/// Refuse a `charliebot land` call (a branch delivery, `land queue run --sha`) that is not from a review run, or that a
/// review run whose record refuses it makes, and return the review start a repo review run recorded. A repeat call of a
/// head that already landed or waits returns its record: `land` runs the record refusal in `land_in` for that case.
pub fn refuse_land_caller(
  home: &Path,
  caller_run_token: Option<&str>,
  call_session: Option<&str>,
) -> anyhow::Result<Option<ReviewStart>> {
  let Some(caller) = verify_land_caller(home, caller_run_token, call_session)? else {
    return Ok(None);
  };
  refuse_on_record(home, &caller)
}

/// Raise the refusal of the caller's review record, and return the review start it holds.
fn refuse_on_record(home: &Path, caller: &CallerIdentity) -> anyhow::Result<Option<ReviewStart>> {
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
  /// The review start that `land/review_rebase.rs` compares the head with.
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
}

/// The clause a refusal adds to name the landing record it leaves unchanged: the state and commit the record holds,
/// or that the session holds none.
fn unchanged_note(session_dir: &Path) -> anyhow::Result<String> {
  Ok(match crate::land::read_landing_record(session_dir)? {
    Some(record) => {
      format!(
        "The landing record is unchanged: it holds state {} at commit {}.",
        record.state, record.sha
      )
    }
    None => "The session holds no landing record, so none is changed.".to_string(),
  })
}

/// The review run that lands a web page change: its token must verify and its run kind must be review. Returns the run's raw
/// event stream, which shows the reads that the screenshot check judges. A call with no token, and a call from any other
/// run, is refused, because the landing of a web page change is the review's step after it reads the screenshots.
pub fn require_review_caller(
  home: &Path,
  caller_run_token: Option<&str>,
) -> anyhow::Result<PathBuf> {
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

/// The refusal for a `charliebot land` call from a run that is not a review run: a work run of any task type, a manager
/// turn, an iteration and a scheduled step. `None` lets the call through, and only a review run passes.
pub(crate) fn land_kind_refusal(caller: &RunRecord) -> Option<String> {
  (caller.kind != RunKind::Review).then(|| {
    format!(
      "run {} refuses to land: its kind is {}, and `charliebot land` only allows review runs (work runs of any task \
       type and manager turns may not run `charliebot land`). The task's review run lands the work after its clean \
       verdict.",
      caller.id,
      caller.kind.as_str()
    )
  })
}

/// The refusal for the work run of an implement task that calls a `charliebot land queue pr-merge` verb. Every other run
/// passes: the work run of a quick-edit or script-run task, and of a task whose record names no type, merges as it did.
pub(crate) fn implement_work_refusal(
  caller: &RunRecord,
  task: Option<&TaskSpec>,
) -> Option<String> {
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
  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_store::run_records;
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
    serde_json::from_value(json!({ "goal": "a synthetic goal", "task_type": task_type }))
      .expect("the task spec parses")
  }

  #[test]
  fn the_work_run_of_an_implement_task_is_the_only_work_run_refused() {
    let implement = task(Some("implement"));
    assert!(
      implement_work_refusal(&run("work"), Some(&implement))
        .is_some_and(|refusal| refusal.contains("run-1"))
    );
    assert_eq!(implement_work_refusal(&run("review"), Some(&implement)), None);
    assert_eq!(implement_work_refusal(&run("manager_turn"), Some(&implement)), None);
    for quick in [Some("quick-edit"), Some("script-run"), None] {
      assert_eq!(implement_work_refusal(&run("work"), Some(&task(quick))), None);
    }
    assert_eq!(implement_work_refusal(&run("work"), None), None);
  }

  /// A profile home whose session `synthetic-session` holds a task of `task_type` (a wire name, or none) and a run of
  /// `kind` with a repository, one commit and a review start. Returns the home and the token that names the run.
  fn signed_caller(kind: &str, task_type: Option<&str>) -> (tempfile::TempDir, String) {
    signed_caller_with_status(kind, task_type, "active")
  }

  fn signed_caller_with_status(
    kind: &str,
    task_type: Option<&str>,
    status: &str,
  ) -> (tempfile::TempDir, String) {
    let home = tempfile::tempdir().expect("temporary directory is available");
    std::fs::write(
      home.path().join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-key\n",
    )
    .expect("the credentials file is written");
    let session_dir = sessions_dir_in(home.path()).join("synthetic-session");
    let run_dir = layout::runs_dir(&session_dir).join("synthetic-run");
    std::fs::create_dir_all(&run_dir).expect("the run directory is created");
    std::fs::write(
      layout::metadata_path(&session_dir),
      json!({
        "id": "synthetic-session",
        "name": "synthetic",
        "status": status,
        "profile": "worker",
        "schema_version": 2,
        "task": {"goal": "a synthetic goal", "task_type": task_type},
      })
      .to_string(),
    )
    .expect("the session metadata is written");
    std::fs::write(
      run_dir.join(run_records::RUN_METADATA_NAME),
      json!({
        "id": "synthetic-run",
        "session_id": "synthetic-session",
        "kind": kind,
        "review_of_run_id": "work-run",
        "repo_path": "/repo",
        "work_commits": 2,
        "review_start_sha": "a".repeat(40),
      })
      .to_string(),
    )
    .expect("the run record is written");
    let claims = RunTokenClaims {
      session_id: "synthetic-session".to_string(),
      run_id: "synthetic-run".to_string(),
      agent: "worker".to_string(),
    };
    let token = run_token::sign_run_token(&claims, "synthetic-key").expect("the token signs");
    (home, token)
  }

  #[test]
  fn charliebot_land_admits_only_a_review_caller_of_any_task_type() {
    for task_type in [Some("implement"), Some("quick-edit"), Some("script-run"), None] {
      for kind in RunKind::ALL {
        let (home, token) = signed_caller(kind.as_str(), task_type);
        let verified = verify_land_caller(home.path(), Some(&token), Some("synthetic-session"));
        let refused = refuse_land_caller(home.path(), Some(&token), Some("synthetic-session"));
        if kind == RunKind::Review {
          assert!(verified.expect("a review run verifies").is_some(), "{task_type:?}");
          let start =
            refused.expect("a review run with its start passes").expect("the start is named");
          assert_eq!(start.sha, "a".repeat(40));
        } else {
          let Err(error) = verified else {
            panic!("a {kind:?} run is refused, but it verified");
          };
          let error = format!("{error:#}");
          let expected =
            format!("run synthetic-run refuses to land: its kind is {}", kind.as_str());
          assert!(error.contains(&expected), "{task_type:?}: {error}");
          assert!(
            refused.is_err(),
            "{task_type:?}: the refusal reaches the branch delivery and queue runs too"
          );
        }
      }
    }
  }

  #[test]
  fn an_archived_review_session_is_refused_by_both_landing_gates() {
    let (home, token) = signed_caller_with_status("review", Some("implement"), "archived");
    let verified = match verify_land_caller(home.path(), Some(&token), Some("synthetic-session")) {
      Err(error) => error,
      Ok(_) => panic!("an archived review session cannot pass the landing gate"),
    };
    let refused = match refuse_land_caller(home.path(), Some(&token), Some("synthetic-session")) {
      Err(error) => error,
      Ok(_) => panic!("an archived review session cannot pass branch delivery or queue landing"),
    };
    for error in [verified, refused] {
      let message = format!("{error:#}");
      assert!(message.contains("synthetic-session"), "{message}");
      assert!(message.contains("archived") && message.contains("cannot land"), "{message}");
    }
  }

  #[test]
  fn completed_review_session_with_active_session_status_passes_both_landing_gates() {
    let (home, token) = signed_caller_with_status("review", Some("implement"), "active");
    let session_dir = sessions_dir_in(home.path()).join("synthetic-session");
    let closed =
      charliebot_store::control_events::close_event(charliebot_store::control_events::CloseFact {
        session_id: "synthetic-session",
        request_id: "completed-task",
        outcome: "completed",
        summary: "completed",
        result_refs: &[],
        run_ids: &[],
        report_to: None,
        sequence_outcome: None,
        archived_with: None,
        archived_by: None,
        actor: charliebot_store::control_events::ACTOR_AGENT,
      });
    std::fs::write(
      layout::chat_events_path(&session_dir),
      format!("{}\n", serde_json::to_string(&closed).expect("the close event serializes")),
    )
    .expect("the completed task event is written");

    assert!(verify_land_caller(home.path(), Some(&token), Some("synthetic-session")).is_ok());
    assert!(refuse_land_caller(home.path(), Some(&token), Some("synthetic-session")).is_ok());
  }

  #[test]
  fn a_call_without_a_token_passes_every_gate() {
    let home = tempfile::tempdir().expect("temporary directory is available");
    assert!(verify_land_caller(home.path(), None, None).expect("no token passes").is_none());
    assert!(refuse_land_caller(home.path(), None, None).expect("no token passes").is_none());
    assert!(refuse_caller(home.path(), None, None).expect("no token passes").is_none());
  }

  #[test]
  fn pr_merge_refuses_only_an_implement_work_run_and_admits_the_other_callers() {
    let cases = [
      ("work", Some("implement"), false),
      ("work", Some("quick-edit"), true),
      ("work", Some("script-run"), true),
      ("work", None, true),
      ("manager_turn", Some("implement"), true),
      ("review", Some("implement"), true),
    ];
    for (kind, task_type, admitted) in cases {
      let (home, token) = signed_caller(kind, task_type);
      let result = refuse_caller(home.path(), Some(&token), Some("synthetic-session"));
      assert_eq!(
        result.is_ok(),
        admitted,
        "{kind} of {task_type:?}: {:?}",
        result.err().map(|e| format!("{e:#}"))
      );
    }
  }

  #[test]
  fn a_token_for_another_session_is_refused_by_both_gates() {
    let (home, token) = signed_caller("review", Some("implement"));
    assert!(verify_land_caller(home.path(), Some(&token), Some("other-session")).is_err());
    assert!(refuse_caller(home.path(), Some(&token), Some("other-session")).is_err());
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
    assert_eq!(
      review_start_of(&review),
      Some(ReviewStart { run_id: "review-run".to_string(), sha: "c".repeat(40) }),
    );

    let mut no_repo: RunRecord = review.clone();
    no_repo.repo_path = None;
    assert_eq!(review_start_of(&no_repo), None);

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
    assert_eq!(review_start_of(&work), None, "only a review run carries a start");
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
    assert!(
      refusal.ends_with("The session holds no landing record, so none is changed."),
      "{refusal}"
    );

    review.review_start_sha = Some("a".repeat(40));
    ReviewGuard::of_run(Some(&review))
      .refuse_landing(session.path())
      .expect("a review run with its review start passes");
    assert_eq!(ReviewGuard::of_run(None), ReviewGuard::default());
  }
}
