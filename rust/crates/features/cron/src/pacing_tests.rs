//! Tests of the optional mark's pacing through the real scheduler, the retry and the tasks router.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::event_types;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::lost_turn::LostTurn;
use charliebot_store::CompactValue;
use charliebot_store::control_events::{ACTOR_SYSTEM, ACTOR_USER};
use charliebot_store::metadata::{LAST_SCHEDULED_RUN, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_tasks::task_runtime::TaskRuntime;
use chrono::{DateTime, Duration, SubsecRound, Timelike, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use crate::fire_runs::FireRuns;
use crate::fire_timing::TickTiming;
use crate::scheduler::CronScheduler;
use crate::task_slots::update_task_slot;
use crate::test_support::{
  DiskFloor, bound_delegate, child_manager, feature_context_on_home, install_execution, manager,
  pending_inputs, write_prompted_task,
};
use crate::trigger_retry;

const TASK: &str = "paced";

/// A marked manager, and under it the manager that the paced task binds, which the mark covers.
struct Line {
  _home: TempDir,
  tasks: Arc<TaskRuntime>,
  parent: String,
  child: String,
}

impl Line {
  async fn new() -> Self {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("config.yaml"),
      "accounts:\n  claude:\n    - label: one\n      config_dir: /synthetic/one\n",
    )
    .unwrap();
    let (home, tasks) = feature_context_on_home(home, &DiskFloor::new(0));
    install_execution(&tasks).await;
    let parent = manager(&tasks.features, "paced-parent").await.unwrap().id;
    let child = child_manager(&tasks.features, &parent, "paced-child").await.unwrap().id;
    let line = Self { _home: home, tasks, parent, child };
    line.task(TASK, &line.child);
    line.mark(true);
    line
  }

  fn features(&self) -> &Arc<FeatureContext> {
    &self.tasks.features
  }

  fn home(&self) -> std::path::PathBuf {
    self.features().config.get().unwrap().charliebot_home.clone()
  }

  fn task(&self, name: &str, session_id: &str) {
    write_prompted_task(
      &self.home(),
      name,
      &json!({"cron": "7 * * * *", "timezone": "UTC", "enabled": true, "mode": "worker",
        "session_id": session_id}),
    );
  }

  /// Gives the paced task the schedule `cron`.
  fn cron(&self, cron: &str) {
    write_prompted_task(
      &self.home(),
      TASK,
      &json!({"cron": cron, "timezone": "UTC", "enabled": true, "mode": "worker",
        "session_id": self.child}),
    );
  }

  fn mark(&self, optional: bool) {
    let path = self.features().store.metadata_path(&self.parent);
    let mut meta: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    meta["web_status"] = json!({"optional": optional, "waiting": []});
    std::fs::write(path, meta.to_string()).unwrap();
  }

  /// Stores one reading sampled at `at`: `gone` percent of the week behind it and `used` percent used.
  fn reading(&self, at: DateTime<Utc>, gone: i64, used: f64) {
    let reset = at + Duration::seconds(7 * 86_400 * (100 - gone) / 100);
    let readings = json!({"claude:one": {"fetched_at": at.to_rfc3339(), "windows": [
      {"window_minutes": 10080, "utilization": used, "resets_at": reset.to_rfc3339()},
    ]}});
    std::fs::write(self.home().join("state/quota_readings.json"), readings.to_string()).unwrap();
  }

  fn tight(&self, at: DateTime<Utc>) {
    self.reading(at, 20, 90.0);
  }

  fn ample(&self, at: DateTime<Utc>) {
    self.reading(at, 60, 10.0);
  }

  async fn tick(&self, at: DateTime<Utc>) {
    let scheduler = CronScheduler::new(Arc::clone(&self.tasks), FireRuns::default());
    scheduler.tick_at(at).await.unwrap();
  }

  /// The ids of the pending inputs of `session_id`, acknowledged so that the next fire finds no round in flight.
  async fn take_inputs(&self, session_id: &str) -> Vec<String> {
    let ids: Vec<String> =
      pending_inputs(&self.tasks, session_id).iter().map(|event| text(event, "id")).collect();
    if !ids.is_empty() {
      self
        .tasks
        .completion
        .acknowledge_inputs(session_id, &ids.join(","), &ids, "", &CallerIdentity::Operator)
        .await
        .unwrap();
    }
    ids
  }

  fn events(&self, session_id: &str, kind: &str) -> Vec<CompactValue> {
    let mut events = self.features().store.load_all_facts(session_id).unwrap();
    events.retain(|event| event.get("type").and_then(CompactValue::as_str) == Some(kind));
    events
  }

  fn skip_reasons(&self) -> Vec<String> {
    let skips = self.events(&self.child, event_types::SCHEDULED_RUN_SKIPPED);
    skips.iter().map(|skip| text(skip, "reason")).collect()
  }

  /// The minutes of the hour at which the ticks of `minutes` minutes from `start` fire, with the reading `set` stores
  /// before each tick.
  async fn fired_minutes(
    &self,
    start: DateTime<Utc>,
    minutes: i64,
    set: impl Fn(&Self, DateTime<Utc>),
  ) -> Vec<(u32, u32)> {
    let mut fired = Vec::new();
    for minute in 0..minutes {
      let at = start + Duration::minutes(minute);
      set(self, at);
      self.tick(at).await;
      if !self.take_inputs(&self.child).await.is_empty() {
        fired.push((at.hour() - start.hour(), at.minute()));
      }
    }
    fired
  }
}

fn text(event: &CompactValue, field: &str) -> String {
  event.get(field).and_then(CompactValue::as_str).unwrap_or_default().to_string()
}

/// The first tick second of an hour that starts after now: `HH:00:01`.
fn coming_hour() -> DateTime<Utc> {
  let now = Utc::now().trunc_subsecs(0);
  let hour = now.with_minute(0).unwrap().with_second(1).unwrap() + Duration::hours(2);
  // The tests count hours from the start, so the start stays clear of the day's end.
  if hour.hour() > 18 { hour + Duration::hours(6) } else { hour }
}

#[tokio::test]
async fn a_tight_quota_skips_a_covered_fire_alone_until_the_mark_is_cleared() {
  let line = Line::new().await;
  let other = manager(line.features(), "paced-uncovered").await.unwrap().id;
  line.task("unpaced", &other);
  let first = coming_hour() + Duration::minutes(7);
  line.tight(first);

  line.tick(first).await;

  assert_eq!(
    line.skip_reasons(),
    ["optional work waits: Claude quota is tight (weekly pace -70.0 points, five-hour left no \
      limit)"]
  );
  assert!(pending_inputs(&line.tasks, &line.child).is_empty(), "no input wakes the session");
  assert_eq!(pending_inputs(&line.tasks, &other).len(), 1, "the uncovered task fires");

  line.mark(false);
  let next = first + Duration::hours(1);
  line.tight(next);
  line.tick(next).await;
  assert_eq!(line.take_inputs(&line.child).await.len(), 1);
}

#[tokio::test]
#[ignore = "integration"]
async fn an_ample_quota_adds_one_fire_at_each_midpoint() {
  let line = Line::new().await;
  let start = coming_hour();

  let fired = line.fired_minutes(start, 180, Line::ample).await;
  assert_eq!(fired, [(0, 7), (0, 37), (1, 7), (1, 37), (2, 7), (2, 37)]);

  // A run-now between two fires moves neither: the slot holds its time, as the run-now's clock would.
  let run_now = start + Duration::hours(3) + Duration::minutes(20);
  update_task_slot(
    line.features(),
    &line.child,
    TASK,
    json!({LAST_SCHEDULED_RUN: run_now.to_rfc3339()}),
  )
  .await
  .unwrap();
  let after = line.fired_minutes(run_now, 60, Line::ample).await;
  assert_eq!(after, [(0, 37), (1, 7)]);

  // A scheduler that starts right after an admitted midpoint adds no second input.
  let midpoint = start + Duration::hours(4) + Duration::minutes(37);
  line.ample(midpoint);
  line.tick(midpoint).await;
  assert_eq!(line.take_inputs(&line.child).await.len(), 1);
  line.tick(midpoint + Duration::seconds(5)).await;
  assert!(line.take_inputs(&line.child).await.is_empty());
  assert_eq!(line.events(&line.child, event_types::SCHEDULED_TRIGGER).len(), 9);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_midpoint_that_passed_before_the_quota_turned_ample_does_not_fire() {
  let line = Line::new().await;
  let start = coming_hour();
  let turns = start + Duration::minutes(38);

  let fired =
    line
      .fired_minutes(start, 100, |line, at| {
        if at < turns { line.reading(at, 50, 50.0) } else { line.ample(at) }
      })
      .await;

  assert_eq!(fired, [(0, 7), (1, 7), (1, 37)]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_normal_quota_and_no_usable_reading_leave_the_fires_as_they_are() {
  type Set = fn(&Line, DateTime<Utc>);
  let cases: [(&str, Set); 4] = [
    ("normal", |line, at| line.reading(at, 50, 50.0)),
    ("no readings file", |_, _| {}),
    ("unparsable file", |line, _| {
      std::fs::write(line.home().join("state/quota_readings.json"), "{").unwrap()
    }),
    ("stale reading", |line, at| line.tight(at - Duration::hours(2))),
  ];
  for (case, set) in cases {
    let line = Line::new().await;
    let fired = line.fired_minutes(coming_hour(), 90, set).await;
    assert_eq!(fired, [(0, 7), (1, 7)], "{case}");
  }
}

#[tokio::test]
async fn a_tight_quota_skips_the_retry_of_a_scheduled_fire_and_admits_that_of_a_run_now() {
  let line = Line::new().await;
  let fire = coming_hour() + Duration::minutes(7);
  line.tick(fire).await;
  let scheduler = CronScheduler::new(Arc::clone(&line.tasks), FireRuns::default());
  for (round, retries) in [("scheduled", 0), ("run-now", 1)] {
    if round == "run-now" {
      scheduler.run_now(TASK).await.ok().expect("the run-now is admitted");
      let slot = json!({LAST_SCHEDULED_RUN: fire.to_rfc3339()});
      update_task_slot(line.features(), &line.child, TASK, slot).await.unwrap();
    }
    let trigger = pending_inputs(&line.tasks, &line.child).remove(0);
    line.take_inputs(&line.child).await;
    let lost = LostTurn {
      session_id: line.child.clone(),
      run_id: format!("lost-{round}"),
      triggers: vec![trigger],
      resets_at: Some(UtcDateTime::now()),
      reason: "quota".to_string(),
    };
    trigger_retry::on_lost_turn(line.features(), lost).await.unwrap();
    let due = fire + Duration::minutes(10);
    line.tight(due);
    line.tick(due).await;
    assert_eq!(line.take_inputs(&line.child).await.len(), retries, "{round}");
  }
  assert_eq!(line.skip_reasons().len(), 1, "{:?}", line.skip_reasons());
}

/// The status and body of a delegation from a turn of the covered session whose one input is of `input_type` with the
/// id `input_id`. It is a bound delegation of `task`, or an ordinary one when `task` is `None`.
async fn delegate_from_turn(
  line: &Line,
  task: Option<&str>,
  input_type: &str,
  input_id: &str,
) -> (StatusCode, Value) {
  let store = &line.features().store;
  let actor = if input_type == event_types::USER { ACTOR_USER } else { ACTOR_SYSTEM };
  let input = line
    .tasks
    .dispatch
    .admit_input(&line.child, input_type, "Go.", actor, json!({"input_id": input_id}))
    .await
    .unwrap();
  let input_id = input["id"].as_str().expect("an input has an id");
  let run_id = format!("turn-{}", task.unwrap_or("ordinary"));
  let record: RunRecord = serde_json::from_value(json!({
    "id": run_id, "session_id": line.child, "kind": RunKind::ManagerTurn,
    "input_event_ids": [input_id],
  }))
  .unwrap();
  {
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &line.child, record, Some("turn")).await.unwrap();
  }
  store.record_launch(&line.child, &run_id, 424242, "12345").await.unwrap();
  let claims =
    RunTokenClaims { session_id: line.child.clone(), run_id, agent: "synthetic-agent".to_string() };
  let token = run_token::sign_run_token(&claims, "synthetic-access-key").unwrap();
  let body = match task {
    Some(task) => json!({"session_id": line.child, "description": "", "bound_task": task}),
    None => {
      json!({"session_id": line.child, "description": "Check it.\n\n## Expected Outputs\n- (none)", "task_type": "verify"})
    }
  };
  let request = Request::builder()
    .method(Method::POST)
    .uri(charliebot_tasks::routes::DELEGATE_PATH)
    .header(header::AUTHORIZATION, format!("Bearer {token}"))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()))
    .unwrap();
  let response = charliebot_tasks::routes::routes(&line.tasks).oneshot(request).await.unwrap();
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_tight_quota_refuses_a_bound_round_that_the_user_did_not_ask_for() {
  let line = Line::new().await;
  line.task("asked", &line.child);
  line.task("run-now", &line.child);
  line.tight(Utc::now());

  let scheduled = "cron:paced:2026-11-18T03:07:00+00:00";
  let (status, body) =
    delegate_from_turn(&line, Some(TASK), event_types::SCHEDULED_TRIGGER, scheduled).await;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert!(body["detail"].as_str().unwrap().contains("weekly pace -70.0 points"), "{body}");

  // An ordinary delegation from a scheduled turn is not paced.
  let (status, body) = delegate_from_turn(
    &line,
    None,
    event_types::SCHEDULED_TRIGGER,
    "cron:ordinary:2026-11-18T03:07:00+00:00",
  )
  .await;
  assert_eq!(status, StatusCode::OK, "{body}");

  let (status, body) =
    delegate_from_turn(&line, Some("asked"), event_types::USER, "user-ask").await;
  assert_eq!(status, StatusCode::OK, "{body}");
  let run_now = "cron:run-now:2026-11-18T03:12:04.123456+00:00";
  let (status, body) =
    delegate_from_turn(&line, Some("run-now"), event_types::SCHEDULED_TRIGGER, run_now).await;
  assert_eq!(status, StatusCode::OK, "{body}");

  // The user's own command starts it too.
  line.task("operator", &line.child);
  let (status, body) = bound_delegate(&line.tasks, &line.child, "operator", "").await;
  assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn an_odd_interval_fires_its_half_minute_midpoint_at_the_next_tick() {
  let line = Line::new().await;
  line.cron("*/3 * * * *");

  let fired = line.fired_minutes(coming_hour(), 6, Line::ample).await;

  // The midpoints 01:30 and 04:30 fire at the ticks of minutes 2 and 5.
  assert_eq!(fired, [(0, 0), (0, 2), (0, 3), (0, 5)]);
}

#[tokio::test]
async fn an_every_minute_task_gets_no_extra_fire_even_from_a_late_tick() {
  let line = Line::new().await;
  line.cron("* * * * *");
  let start = coming_hour();
  line.ample(start);
  line.tick(start).await;
  assert_eq!(line.take_inputs(&line.child).await.len(), 1);

  // The next tick wakes after the midpoint of the minute it woke in.
  let wake = start + Duration::minutes(1);
  let scheduler = CronScheduler::new(Arc::clone(&line.tasks), FireRuns::default());
  let late = TickTiming::new(wake, wake + Duration::seconds(40), Some(start));
  scheduler.tick_woken(late).await.unwrap();
  scheduler.wait_for_ticks().await;
  assert_eq!(line.take_inputs(&line.child).await.len(), 1);
  line.tick(wake + Duration::minutes(1)).await;
  assert_eq!(line.take_inputs(&line.child).await.len(), 1);
  assert_eq!(line.events(&line.child, event_types::SCHEDULED_TRIGGER).len(), 3);
}
