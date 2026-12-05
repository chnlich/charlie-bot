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
    let features = test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
    features
      .startup
      .insert(charliebot_agents::backend_availability::BackendAvailability::load(&home.path().join("home")).unwrap())
      .unwrap();
    features
      .startup
      .insert(charliebot_agents::backend_pool::BackendPool::new(
        features.startup.require::<charliebot_agents::backend_availability::BackendAvailability>().unwrap(),
        Arc::clone(&features.registry),
        Arc::new(charliebot_agents::model_pool::RotationPositions::default()),
      ))
      .unwrap();
    super::pre_recovery_step(Arc::clone(&features)).await.unwrap();
    let meta = test_fixtures::manager_session(&features, "continued-review-count", "fable", None, "claude-cont").await;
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
    let adapter = features.startup.require::<super::TaskExecutionAdapter>().unwrap();

    let mut continued = super::worker_run_record(&meta.id, "run-continued", "fable", None);
    adapter.inherit_worker_continuation(&meta, &mut continued).await.unwrap();

    assert_eq!(continued.kind, RunKind::Review);
    assert_eq!(continued.review_of_run_id.as_deref(), Some("run-work"));
    assert_eq!(continued.work_commits, first_count);
    assert_eq!(landing_refusal(&continued).is_some(), refused, "first count {first_count:?}");
  }
}

/// A retry of a failed review (a failover or a manual retry) records the first review attempt's count, not the count
/// on the failed record it retries.
#[tokio::test]
async fn review_retry_records_the_first_attempts_count() {
  use std::sync::Arc;

  use charliebot_agents::backend_pool::BackendPool;
  use charliebot_store::run_records::{RunKind, RunRecord};

  use super::UtcDateTime;
  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  let home = tempfile::tempdir().unwrap();
  let features = test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  features
    .startup
    .insert(charliebot_agents::backend_availability::BackendAvailability::load(&home.path().join("home")).unwrap())
    .unwrap();
  features
    .startup
    .insert(BackendPool::new(
      features.startup.require::<charliebot_agents::backend_availability::BackendAvailability>().unwrap(),
      Arc::clone(&features.registry),
      Arc::new(charliebot_agents::model_pool::RotationPositions::default()),
    ))
    .unwrap();
  super::pre_recovery_step(Arc::clone(&features)).await.unwrap();
  let meta = test_fixtures::manager_session(&features, "review-retry-count", "fable", None, "claude-retry").await;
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
    started_at: at("2026-12-03T11:00:00Z"),
    ..super::worker_run_record(&meta.id, &first_review_run_id(&meta.id, "run-work"), "fable", None)
  };
  let failed_review = RunRecord {
    kind: RunKind::Review,
    review_of_run_id: Some("run-work".to_string()),
    repo_path,
    work_commits: Some(7),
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
}
