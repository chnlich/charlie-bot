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
    let tasks =
      test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
    let features = &tasks.features;
    let meta = test_fixtures::manager_session(
      features,
      "continued-review-count",
      "fable",
      None,
      "claude-cont",
    )
    .await;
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
      .append_chat_event(
        &meta.id,
        json!({"type":"run_finished","run_id":first_id,"outcome":"success"}),
      )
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

  for (reported_at, continues) in [("2026-12-03T10:30:00Z", true), ("2026-12-03T11:30:00Z", false)]
  {
    let home = tempfile::tempdir().unwrap();
    let tasks =
      test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
    let features = &tasks.features;
    let parent = test_fixtures::manager_session(
      features,
      "blocked-since-parent",
      "fable",
      None,
      "claude-parent",
    )
    .await;
    let meta = test_fixtures::child_manager_session(
      features,
      &parent.id,
      "blocked-since-child",
      "claude-child",
    )
    .await;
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
      .append_chat_event(
        &meta.id,
        json!({"type":"run_finished","run_id":review_id,"outcome":"success"}),
      )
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

/// A run record without a start time, and a blocked report without a timestamp, do not fail the check that decides
/// whether a successful review continues: neither is later than the review, so neither keeps it from continuing. A
/// report stamped after the review started still does, and a run without a start time has no start for a report to be
/// at or after.
#[tokio::test]
async fn a_record_without_its_time_does_not_stop_the_blocked_report_check() {
  use charliebot_core::event_types;
  use charliebot_store::run_records::{RunKind, RunRecord};
  use serde_json::json;

  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  use super::UtcDateTime;

  let home = tempfile::tempdir().unwrap();
  let tasks =
    test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
  let features = &tasks.features;
  let parent =
    test_fixtures::manager_session(features, "untimed-parent", "fable", None, "claude-parent")
      .await;
  let meta =
    test_fixtures::child_manager_session(features, &parent.id, "untimed-child", "claude-child")
      .await;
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
    repo_path: repo_path.clone(),
    work_commits: Some(1),
    review_start_sha: Some("a".repeat(40)),
    started_at: Some(UtcDateTime::parse("2026-12-03T11:00:00Z").unwrap()),
    ..super::worker_run_record(&meta.id, &review_id, "fable", None)
  };
  let earlier_untimed = super::worker_run_record(&meta.id, "run-earlier", "fable", None);
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, earlier_untimed, None).await.unwrap();
  features.store.register_run_locked(&guard, &meta.id, work, None).await.unwrap();
  features.store.register_run_locked(&guard, &meta.id, review, None).await.unwrap();
  drop(guard);
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"type":"run_finished","run_id":review_id,"outcome":"success"}),
    )
    .await
    .unwrap();
  // The append stamps a missing timestamp with the current time, so the report carries a null one: the reader sees no
  // timestamp either way.
  features
    .store
    .append_chat_event(
      &parent.id,
      json!({
        "type": event_types::CHILD_REPORT,
        (event_types::CHILD_SESSION_ID): meta.id,
        "outcome": "blocked",
        "timestamp": null,
      }),
    )
    .await
    .unwrap();

  let mut continued = super::worker_run_record(&meta.id, "run-continued", "fable", None);
  tasks.adapter.inherit_worker_continuation(&meta, &mut continued).await.unwrap();
  assert_eq!(
    continued.kind,
    RunKind::Review,
    "a report without a timestamp does not stop the continuation"
  );

  features
    .store
    .append_chat_event(
      &parent.id,
      json!({
        "type": event_types::CHILD_REPORT,
        (event_types::CHILD_SESSION_ID): meta.id,
        "outcome": "blocked",
        "timestamp": "2026-12-03T11:30:00Z",
      }),
    )
    .await
    .unwrap();
  let review_run = features.store.read_run_sync(&meta.id, &review_id).unwrap().unwrap();
  assert!(
    tasks.adapter.blocked_report_since_run(&meta, &review_run).unwrap(),
    "a report stamped after the review started still counts"
  );

  let untimed_run = super::worker_run_record(&meta.id, "run-untimed", "fable", None);
  assert!(
    !tasks.adapter.blocked_report_since_run(&meta, &untimed_run).unwrap(),
    "a run without a start time has no start that a report is at or after"
  );
}

/// A review that ends without closing words, with an earlier review of its work that never started. An earlier run that
/// ended before its process launched follows nothing, so the end reports the review blocked once, and a replay adds no
/// report. An earlier run still queued is the retry that carries the outcome, so the end reports nothing.
#[tokio::test]
async fn an_unstarted_earlier_review_stands_in_for_the_report_only_while_it_is_queued() {
  use charliebot_core::event_types;
  use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};

  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  use super::UtcDateTime;

  for (earlier_ended, expected) in [(true, 1), (false, 0)] {
    let home = tempfile::tempdir().unwrap();
    let login = home.path().join("login");
    test_fixtures::write_login(&login);
    let tasks = test_fixtures::claude_tasks(
      &home.path().join("home"),
      &test_fixtures::claude_config(Some(login.as_path())),
    );
    tasks.adapter.let_go_launches().await.expect("the launches are held");
    let features = &tasks.features;
    let parent = test_fixtures::manager_session(
      features,
      "empty-review-parent",
      "fable",
      None,
      "claude-empty-parent",
    )
    .await;
    let meta = test_fixtures::child_manager_session(
      features,
      &parent.id,
      "empty-review-child",
      "claude-empty-child",
    )
    .await;
    let store = &features.store;
    let work = RunRecord {
      kind: RunKind::Work,
      repo_path: Some("/synthetic/repo".to_string()),
      base_branch: Some("main".to_string()),
      branch_name: Some("task".to_string()),
      started_at: Some(UtcDateTime::parse("2026-12-03T10:00:00Z").unwrap()),
      ..super::worker_run_record(&meta.id, "run-work", "fable", None)
    };
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &meta.id, work, None).await.unwrap();
    store
      .record_finish_locked(guard, &meta.id, "run-work", RunOutcome::new(RunOutcomeKind::Success))
      .await
      .unwrap();
    let guard = store.control_lock().await;
    // The earlier review is the work's first review, which never started. It ended as a failed launch, or it is queued.
    let earlier = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some("run-work".to_string()),
      review_start_sha: Some("a".repeat(40)),
      ..super::worker_run_record(
        &meta.id,
        &first_review_run_id(&meta.id, "run-work"),
        "fable",
        None,
      )
    };
    let earlier_id = earlier.id.clone();
    store.register_run_locked(&guard, &meta.id, earlier, None).await.unwrap();
    if earlier_ended {
      store
        .record_finish_locked(guard, &meta.id, &earlier_id, RunOutcome::new(RunOutcomeKind::Failed))
        .await
        .unwrap();
    } else {
      drop(guard);
    }
    // The empty review is the retry: it started, ended with no closing words, and so is not the first review.
    let retry = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some("run-work".to_string()),
      review_start_sha: Some("a".repeat(40)),
      started_at: Some(UtcDateTime::parse("2026-12-03T11:00:00Z").unwrap()),
      ..super::worker_run_record(&meta.id, "run-retry", "fable", None)
    };
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &meta.id, retry, None).await.unwrap();
    store
      .record_finish_locked(guard, &meta.id, "run-retry", RunOutcome::new(RunOutcomeKind::Success))
      .await
      .unwrap();
    let work_run = store.read_run_sync(&meta.id, "run-work").unwrap().unwrap();
    let retry_run = store.read_run_sync(&meta.id, "run-retry").unwrap().unwrap();
    let blocked_reports = || {
      store
        .load_all_facts(&parent.id)
        .unwrap()
        .into_iter()
        .map(|event| event.to_value())
        .filter(|event| {
          event["type"] == event_types::CHILD_REPORT
            && event[event_types::CHILD_SESSION_ID] == meta.id
            && event["outcome"] == "blocked"
        })
        .count()
    };
    tasks
      .adapter
      .after_empty_review(
        &meta.id,
        &retry_run,
        &work_run,
        "head",
        crate::later_run::EndSource::Observed,
      )
      .await
      .unwrap();
    assert_eq!(blocked_reports(), expected, "earlier run ended: {earlier_ended}");
    tasks
      .adapter
      .after_empty_review(
        &meta.id,
        &retry_run,
        &work_run,
        "head",
        crate::later_run::EndSource::Observed,
      )
      .await
      .unwrap();
    assert_eq!(
      blocked_reports(),
      expected,
      "a replay adds no report (earlier run ended: {earlier_ended})"
    );
  }
}

/// A first empty review whose one retry the launch refused before its process started. The retry's own end carries
/// that outcome, so a boot replay of the empty review registers no second retry and sends no blocked report.
#[tokio::test]
async fn a_replay_of_an_empty_review_with_a_refused_retry_sends_nothing() {
  use charliebot_core::event_types;
  use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};

  use crate::test_fixtures;
  use crate::work_commits::first_review_run_id;

  use super::UtcDateTime;

  let home = tempfile::tempdir().unwrap();
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  // The review call names `opus`, so the retry is selectable there; `fable` ran the work.
  let config = format!(
    concat!(
      "backends:\n",
      "  calls:\n",
      "    review: opus\n",
      "  options:\n",
      "    - id: fable\n",
      "      label: Fable\n",
      "      type: cc-claude\n",
      "      model: claude-fable-5-1\n",
      "      account: acct-a\n",
      "    - id: opus\n",
      "      label: Opus\n",
      "      type: cc-claude\n",
      "      model: claude-opus-5-5\n",
      "      account: acct-a\n",
      "accounts:\n",
      "  claude:\n",
      "    - label: acct-a\n",
      "      config_dir: '{}'\n",
    ),
    login.display()
  );
  let tasks = test_fixtures::claude_tasks(&home.path().join("home"), &config);
  tasks.adapter.let_go_launches().await.expect("the launches are held");
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    "refused-retry-parent",
    "fable",
    None,
    "claude-refused-parent",
  )
  .await;
  let meta = test_fixtures::child_manager_session(
    features,
    &parent.id,
    "refused-retry-child",
    "claude-refused-child",
  )
  .await;
  let store = &features.store;
  let work = RunRecord {
    kind: RunKind::Work,
    repo_path: Some("/synthetic/repo".to_string()),
    base_branch: Some("main".to_string()),
    branch_name: Some("task".to_string()),
    started_at: Some(UtcDateTime::parse("2026-12-03T10:00:00Z").unwrap()),
    ..super::worker_run_record(&meta.id, "run-work", "fable", None)
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &meta.id, work, None).await.unwrap();
  store
    .record_finish_locked(guard, &meta.id, "run-work", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  let first_id = first_review_run_id(&meta.id, "run-work");
  let first = RunRecord {
    kind: RunKind::Review,
    review_of_run_id: Some("run-work".to_string()),
    review_start_sha: Some("a".repeat(40)),
    started_at: Some(UtcDateTime::parse("2026-12-03T11:00:00Z").unwrap()),
    ..super::worker_run_record(&meta.id, &first_id, "fable", None)
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &meta.id, first, None).await.unwrap();
  store
    .record_finish_locked(guard, &meta.id, &first_id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  let work_run = store.read_run_sync(&meta.id, "run-work").unwrap().unwrap();
  let first_run = store.read_run_sync(&meta.id, &first_id).unwrap().unwrap();
  let runs = || store.list_run_records_sync(&meta.id).unwrap();
  let blocked_reports = || {
    store
      .load_all_facts(&parent.id)
      .unwrap()
      .into_iter()
      .map(|event| event.to_value())
      .filter(|event| {
        event["type"] == event_types::CHILD_REPORT
          && event[event_types::CHILD_SESSION_ID] == meta.id
          && event["outcome"] == "blocked"
      })
      .count()
  };
  // The live end of the empty first review registers its one retry, whose launch is held.
  tasks
    .adapter
    .after_empty_review(
      &meta.id,
      &first_run,
      &work_run,
      "head",
      crate::later_run::EndSource::Observed,
    )
    .await
    .unwrap();
  let retry_id = runs()
    .into_iter()
    .find(|run| run.kind == RunKind::Review && run.id != first_id)
    .expect("the empty first review registers its retry")
    .id;
  // The launch refuses the retry before its process starts, so it ends with no start time.
  let guard = store.control_lock().await;
  store
    .record_finish_locked(guard, &meta.id, &retry_id, RunOutcome::new(RunOutcomeKind::Interrupted))
    .await
    .unwrap();
  // The boot replay of the empty first review.
  tasks
    .adapter
    .after_empty_review(
      &meta.id,
      &first_run,
      &work_run,
      "head",
      crate::later_run::EndSource::Observed,
    )
    .await
    .unwrap();
  let reviews = runs().into_iter().filter(|run| run.kind == RunKind::Review).count();
  assert_eq!(reviews, 2, "a replay does not register a second retry after a refused one");
  assert_eq!(
    blocked_reports(),
    0,
    "the refused retry's own end carries the outcome, so no blocked report"
  );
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
    let tasks =
      test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
    let features = &tasks.features;
    let parent = test_fixtures::manager_session(
      features,
      "landing-note-parent",
      "fable",
      None,
      "claude-parent",
    )
    .await;
    let meta = test_fixtures::child_manager_session(
      features,
      &parent.id,
      "landing-note-child",
      "claude-child",
    )
    .await;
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
  let tasks =
    test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
  let features = &tasks.features;
  let meta =
    test_fixtures::manager_session(features, "review-retry-count", "fable", None, "claude-retry")
      .await;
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
    Some("c".repeat(40).as_str()),
    "the retry reads the head that the failed review read, not the first attempt's start"
  );
}
