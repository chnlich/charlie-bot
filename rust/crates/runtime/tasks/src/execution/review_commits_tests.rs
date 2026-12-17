/// A trigger or message wake that continues a successful review records the first review attempt's count, so the
/// continued review passes the landing refusal exactly when the first review did.
#[tokio::test]
async fn review_continuation_records_the_first_attempts_count() {
  use std::sync::Arc;

  use charliebot_store::run_records::{RunKind, RunRecord};
  use serde_json::json;

  use crate::landing_caller::landing_refusal;
  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  use super::UtcDateTime;

  for (first_count, refused) in [(Some(1), false), (Some(0), true), (None, true)] {
    let home = tempfile::tempdir().unwrap();
    let tasks = test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
    let features = &tasks.features;
    let meta = test_fixtures::manager_session(features, "continued-review-count", "fable", None, "claude-cont").await;
    let repo_path = Some("/synthetic/repo".to_string());
    let work = RunRecord {
      kind: RunKind::Work,
      repo_path: repo_path.clone(),
      base_branch: Some("main".to_string()),
      branch_name: Some("task".to_string()),
      started_at: Some(UtcDateTime::parse("2026-12-03T10:00:00Z").unwrap()),
      ..super::worker_run_record(&meta.id, "run-work", "fable", None)
    };
    let first_id = first_review_run_id(&meta.id, "run-work");
    let first_review = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some("run-work".to_string()),
      repo_path,
      work_commits: first_count,
      review_start_sha: Some("a".repeat(40)),
      started_at: Some(UtcDateTime::parse("2026-12-03T11:00:00Z").unwrap()),
      ..super::worker_run_record(&meta.id, &first_id, "fable", None)
    };
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, &meta.id, work, None).await.unwrap();
    features.store.register_run_locked(&guard, &meta.id, first_review, None).await.unwrap();
    drop(guard);
    features
      .store
      .append_chat_event(&meta.id, json!({"type":"run_finished","run_id":first_id,"outcome":"success"}))
      .await
      .unwrap();
    let adapter = Arc::clone(&tasks.adapter);

    let mut continued = super::worker_run_record(&meta.id, "run-continued", "fable", None);
    adapter.inherit_worker_continuation(&meta, &mut continued).await.unwrap();

    assert_eq!(continued.kind, RunKind::Review);
    assert_eq!(continued.review_of_run_id.as_deref(), Some("run-work"));
    assert_eq!(continued.work_commits, first_count);
    assert_eq!(continued.review_start_sha.as_deref(), Some("a".repeat(40).as_str()));
    assert_eq!(landing_refusal(&continued).is_some(), refused, "first count {first_count:?}");
  }
}

/// A blocked report that an earlier run delivered to the parent does not stop a later review from continuing the review
/// that ran after it. A blocked report delivered after that review started does stop the continuation.
#[tokio::test]
async fn blocked_report_counts_only_from_the_latest_run_on() {
  use charliebot_core::event_types;
  use charliebot_store::run_records::{RunKind, RunRecord};
  use serde_json::json;

  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  use super::UtcDateTime;

  for (reported_at, continues) in [("2026-12-03T10:30:00Z", true), ("2026-12-03T11:30:00Z", false)] {
    let home = tempfile::tempdir().unwrap();
    let tasks = test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
    let features = &tasks.features;
    let parent = test_fixtures::manager_session(features, "blocked-since-parent", "fable", None, "claude-parent").await;
    let meta = test_fixtures::child_manager_session(features, &parent.id, "blocked-since-child", "claude-child").await;
    let repo_path = Some("/synthetic/repo".to_string());
    let work = RunRecord {
      kind: RunKind::Work,
      repo_path: repo_path.clone(),
      base_branch: Some("main".to_string()),
      branch_name: Some("task".to_string()),
      started_at: Some(UtcDateTime::parse("2026-12-03T10:00:00Z").unwrap()),
      ..super::worker_run_record(&meta.id, "run-work", "fable", None)
    };
    let review_id = first_review_run_id(&meta.id, "run-work");
    let review = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some("run-work".to_string()),
      repo_path,
      work_commits: Some(1),
      review_start_sha: Some("a".repeat(40)),
      started_at: Some(UtcDateTime::parse("2026-12-03T11:00:00Z").unwrap()),
      ..super::worker_run_record(&meta.id, &review_id, "fable", None)
    };
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, &meta.id, work, None).await.unwrap();
    features.store.register_run_locked(&guard, &meta.id, review, None).await.unwrap();
    drop(guard);
    features
      .store
      .append_chat_event(&meta.id, json!({"type":"run_finished","run_id":review_id,"outcome":"success"}))
      .await
      .unwrap();
    features
      .store
      .append_chat_event(
        &parent.id,
        json!({
          "type": event_types::CHILD_REPORT,
          (event_types::CHILD_SESSION_ID): meta.id,
          "outcome": "blocked",
          "timestamp": reported_at,
        }),
      )
      .await
      .unwrap();

    let mut continued = super::worker_run_record(&meta.id, "run-continued", "fable", None);
    tasks.adapter.inherit_worker_continuation(&meta, &mut continued).await.unwrap();

    assert_eq!(continued.kind == RunKind::Review, continues, "a blocked report at {reported_at}");
  }
}

/// A work run continued on a landing wake reads the work-run note before its input; a review run on the same wake does
/// not.
#[tokio::test]
async fn a_landing_wake_continuing_a_work_run_starts_with_the_work_note() {
  use charliebot_core::event_types;
  use charliebot_store::run_records::{RunKind, RunRecord};
  use serde_json::json;

  use crate::landing_result_input::WORK_RESULT_NOTE;
  use crate::test_fixtures;

  for (kind, noted) in [(RunKind::Work, true), (RunKind::Review, false)] {
    let home = tempfile::tempdir().unwrap();
    let tasks = test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
    let features = &tasks.features;
    let parent = test_fixtures::manager_session(features, "landing-note-parent", "fable", None, "claude-parent").await;
    let meta = test_fixtures::child_manager_session(features, &parent.id, "landing-note-child", "claude-child").await;
    let wake = features
      .store
      .append_chat_event(
        &meta.id,
        json!({
          "type": event_types::SCHEDULED_TRIGGER,
          "content": "[Scheduled trigger fired | completed] land queue 0123456789ab (finished: a)",
        }),
      )
      .await
      .unwrap();
    let run = RunRecord {
      kind,
      input_event_ids: vec![wake.to_value()["id"].as_str().unwrap().to_string()],
      ..super::worker_run_record(&meta.id, "run-continued", "fable", None)
    };
    let content = tasks.adapter.batch_only_context(&meta, &run).await.unwrap();
    assert_eq!(content.starts_with(WORK_RESULT_NOTE), noted, "{kind:?} run's input");
  }
}

/// A retry of a failed review (a failover or a manual retry) records the first review attempt's count, not the count
/// on the failed record it retries.
#[tokio::test]
async fn review_retry_records_the_first_attempts_count() {
  use charliebot_store::run_records::{RunKind, RunRecord};

  use super::UtcDateTime;
  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  let home = tempfile::tempdir().unwrap();
  let tasks = test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(features, "review-retry-count", "fable", None, "claude-retry").await;
  let repo_path = Some("/synthetic/repo".to_string());
  let at = |time: &str| Some(UtcDateTime::parse(time).unwrap());
  let work = RunRecord {
    kind: RunKind::Work,
    repo_path: repo_path.clone(),
    base_branch: Some("main".to_string()),
    branch_name: Some("task".to_string()),
    started_at: at("2026-12-03T10:00:00Z"),
    ..super::worker_run_record(&meta.id, "run-work", "fable", None)
  };
  let first_review = RunRecord {
    kind: RunKind::Review,
    review_of_run_id: Some("run-work".to_string()),
    repo_path: repo_path.clone(),
    work_commits: Some(1),
    review_start_sha: Some("b".repeat(40)),
    started_at: at("2026-12-03T11:00:00Z"),
    ..super::worker_run_record(&meta.id, &first_review_run_id(&meta.id, "run-work"), "fable", None)
  };
  let failed_review = RunRecord {
    kind: RunKind::Review,
    review_of_run_id: Some("run-work".to_string()),
    repo_path,
    work_commits: Some(7),
    review_start_sha: Some("c".repeat(40)),
    started_at: at("2026-12-03T12:00:00Z"),
    ..super::worker_run_record(&meta.id, "run-review-failed", "fable", None)
  };
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, work, None).await.unwrap();
  features.store.register_run_locked(&guard, &meta.id, first_review, None).await.unwrap();
  features.store.register_run_locked(&guard, &meta.id, failed_review, None).await.unwrap();
  drop(guard);
  let cfg = features.config.get().unwrap();

  let retry = crate::task_sessions::create_retry(
    &features.store,
    &cfg,
    &meta.id,
    "retry-request",
    "run-review-failed",
    None,
    None,
  )
  .await
  .unwrap();

  assert_eq!(retry.kind, RunKind::Review);
  assert_eq!(retry.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(retry.work_commits, Some(1));
  assert_eq!(
    retry.review_start_sha.as_deref(),
    Some("b".repeat(40).as_str()),
    "the retry keeps the first attempt's review start, not the failed record's"
  );
}
