use super::later_run_pending;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{RunKind, RunOutcomeKind, RunRecord, StoreResult};
use serde_json::Map;

fn record(id: &str, kind: RunKind, started_at: Option<&str>) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: id.to_string(),
    session_id: "synthetic-node".to_string(),
    kind,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: None,
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: started_at.map(|at| UtcDateTime::parse(at).expect("a UTC timestamp")),
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  }
}

fn no_outcome(_: &str) -> StoreResult<Option<RunOutcomeKind>> {
  Ok(None)
}

fn never_stopped(_: &str) -> bool {
  false
}

#[test]
fn a_queued_later_run_holds_the_replay_of_an_ended_run() {
  let ended = record("ended", RunKind::Work, Some("2026-12-17T10:00:00Z"));
  let queued = record("queued", RunKind::Work, None);
  assert!(later_run_pending(&ended, &[ended.clone(), queued], no_outcome, never_stopped).unwrap());
}

#[test]
fn a_held_later_review_waits_to_start_and_holds_the_replay() {
  let ended = record("ended", RunKind::Review, Some("2026-12-17T10:00:00Z"));
  let held = RunRecord {
    held_since: Some(UtcDateTime::parse("2026-12-17T10:01:00Z").expect("a UTC timestamp")),
    ..record("held", RunKind::Review, None)
  };
  assert!(later_run_pending(&ended, &[ended.clone(), held], no_outcome, never_stopped).unwrap());
}

#[test]
fn a_later_run_that_can_never_start_holds_nothing() {
  let ended = record("ended", RunKind::Work, Some("2026-12-17T10:00:00Z"));
  let stopped = record("stopped", RunKind::Work, None);
  let stopped_queued = |id: &str| id == "stopped";
  assert!(
    !later_run_pending(&ended, &[ended.clone(), stopped], no_outcome, stopped_queued).unwrap()
  );
}

#[test]
fn a_live_later_run_holds_even_with_a_stop_requested() {
  let ended = record("ended", RunKind::Work, Some("2026-12-17T10:00:00Z"));
  let live =
    RunRecord { pid: Some(4242), ..record("live", RunKind::Work, Some("2026-12-17T11:00:00Z")) };
  assert!(later_run_pending(&ended, &[ended.clone(), live], no_outcome, |_| true).unwrap());
}

#[test]
fn an_ended_later_run_holds_nothing() {
  let ended = record("ended", RunKind::Work, Some("2026-12-17T10:00:00Z"));
  let later = record("later", RunKind::Work, Some("2026-12-17T11:00:00Z"));
  let failed_later = |id: &str| -> StoreResult<Option<RunOutcomeKind>> {
    Ok((id == "later").then_some(RunOutcomeKind::Failed))
  };
  assert!(
    !later_run_pending(&ended, &[ended.clone(), later], failed_later, never_stopped).unwrap()
  );
}

#[test]
fn an_earlier_run_and_a_manager_turn_hold_nothing() {
  let ended = record("ended", RunKind::Work, Some("2026-12-17T10:00:00Z"));
  let earlier_live =
    RunRecord { pid: Some(4242), ..record("earlier", RunKind::Work, Some("2026-12-17T09:00:00Z")) };
  let queued_turn = record("turn", RunKind::ManagerTurn, None);
  assert!(
    !later_run_pending(&ended, &[ended.clone(), earlier_live], no_outcome, never_stopped).unwrap()
  );
  assert!(
    !later_run_pending(&ended, &[ended.clone(), queued_turn], no_outcome, never_stopped).unwrap()
  );
}

#[test]
fn an_unstarted_ended_run_is_placed_at_its_end() {
  let ended = RunRecord {
    ended_at: Some(UtcDateTime::parse("2026-12-17T10:00:00Z").expect("a UTC timestamp")),
    ..record("ended", RunKind::Work, None)
  };
  let started_before_end =
    RunRecord { pid: Some(4242), ..record("before", RunKind::Work, Some("2026-12-17T09:30:00Z")) };
  let started_after_end =
    RunRecord { pid: Some(4242), ..record("after", RunKind::Work, Some("2026-12-17T10:30:00Z")) };
  assert!(
    !later_run_pending(&ended, &[ended.clone(), started_before_end], no_outcome, never_stopped)
      .unwrap()
  );
  assert!(
    later_run_pending(&ended, &[ended.clone(), started_after_end], no_outcome, never_stopped)
      .unwrap()
  );
}
