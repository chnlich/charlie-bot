use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request};
use charliebot_agents::model_pool::POOL_MEMBER_FIELD;
use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_store::{ChatEvent, CreateTask, Subscription, TaskCaller, write_faults};
use serde_json::json;
use tokio::task::JoinHandle;

use super::confirmation::SUBTREE_NOTICE_TYPE;
use super::*;
use crate::sidebar::WebReplySidebar;
use crate::test_support::{Home, set_derived_waiting};
use charliebot_core::text_repr::sha256_bytes_hex;
use charliebot_services::hooks::{FeatureContext, OpenWaitingRow};
use charliebot_services::sidebar::SidebarContribution;
use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec};
use charliebot_store::sidebar_state::HAS_WAITING_ITEMS;

#[tokio::test]
async fn old_status_accepts_the_mark_and_partial_sets_preserve_it() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let mut meta = home.meta(&sid).await;
  meta.set_extra(WEB_STATUS, json!({"waiting": [], "goal": "Ship"}));
  std::fs::write(
    home.features.store.metadata_path(&sid),
    meta.to_json_string(&home.features.hooks.metadata_slots(), true),
  )
  .unwrap();
  assert!(!stored_status(&meta).unwrap().unwrap().keep_improving);
  for (patch, expected) in [
    (r#"{"keep_improving":true}"#, true),
    (VALID_SET, true),
    (r#"{"keep_improving":false}"#, false),
  ] {
    set_status(&home.features, &sid, patch).await.unwrap();
    let status = stored(&home, &sid).await;
    assert_eq!(status[KEEP_IMPROVING], expected);
    assert_eq!(status["goal"], "Ship");
  }
  assert!(parse_patch(r#"{"keep_improving":1}"#).is_err());
}

const VALID_SET: &str = r#"{"now": "Running"}"#;

/// Write one archived close fact, as the completion owner's operator archive writes a root's fact.
async fn archive_task(features: &FeatureContext, session_id: &str) {
  let guard = features.store.control_lock().await;
  let event = charliebot_store::control_events::archived_close_event(
    session_id,
    "synthetic-status-archive",
    "archived by the user",
    None,
    None,
    None,
    charliebot_store::control_events::ACTOR_USER,
    &[],
    &[],
  );
  features
    .store
    .append_control_fact(&guard, session_id, event)
    .await
    .expect("the archive fact appends");
  drop(guard);
  features.store.invalidate_tree_index();
}

/// The status the session's metadata stores, as the session's slot holds it.
async fn stored(home: &Home, session_id: &str) -> Value {
  home.meta(session_id).await.extra.get(STATUS_FIELD).cloned().unwrap_or(Value::Null)
}

/// The `web_status` events of the session's log, in log order.
fn status_events(home: &Home, session_id: &str) -> Vec<Value> {
  home.events(session_id).into_iter().filter(|event| event["type"] == WEB_STATUS).collect()
}

/// The refusal detail of a status write or patch.
fn detail(error: WebReplyError) -> String {
  match error {
    WebReplyError::Refused { detail, .. } => detail,
    other => panic!("expected a refusal, got {other:?}"),
  }
}

/// A waiting item whose current state can pass the status set's cold-read gate, its kind check and its link check.
/// It links the home's decision page.
fn waiting_item(home: &Home, text: &str) -> Value {
  json!({"text": text, "kind": "takeoff", "link": home.decision_link(),
    "context": "The decision is active now. Options are continue or stop; continue is recommended."})
}

/// Records the ask cold read of `item`, whose `answer` ends with the `KIND:` line that names the judged kind.
async fn record_ask(home: &Home, session_id: &str, item: &Value, answer: &str) {
  record_item_check(&home.features, session_id, cold_read::ASK, item, "synthetic-haiku", answer)
    .await
    .expect("the item cold read records");
}

/// Records a cold read for the waiting item used by a status set.
async fn check_waiting_item(home: &Home, session_id: &str, text: &str) {
  record_ask(
    home,
    session_id,
    &waiting_item(home, text),
    "The options are continue or stop.\nKIND: takeoff\nCODES: none",
  )
  .await;
}

/// Records the settle cold read of the kept waiting item a second status set names.
async fn check_kept_item(home: &Home, session_id: &str, text: &str) {
  record_item_check(
    &home.features,
    session_id,
    cold_read::SETTLE,
    &waiting_item(home, text),
    "synthetic-haiku",
    "The record leaves the item open.",
  )
  .await
  .expect("the kept item settle read records");
}

/// The ask cold-read records of the session's log.
fn ask_checks(home: &Home, session_id: &str) -> Vec<Value> {
  home
    .events(session_id)
    .into_iter()
    .filter(|event| event["type"] == COLD_READ_CHECK && event["name"] == cold_read::ASK)
    .collect()
}

/// The settle cold-read records of the session's log.
fn settle_checks(home: &Home, session_id: &str) -> Vec<Value> {
  home
    .events(session_id)
    .into_iter()
    .filter(|event| event["type"] == COLD_READ_CHECK && event["name"] == cold_read::SETTLE)
    .collect()
}

fn waiting_click(session_id: &str, item_id: &str, since: &str) -> Value {
  waiting_click_as(session_id, item_id, since, "Done")
}

/// A status click on the item whose first answer line is `label`, the button the user pressed.
fn waiting_click_as(session_id: &str, item_id: &str, since: &str, label: &str) -> Value {
  json!({
    "type": "user",
    "content": format!(
      "[Status · Waiting on you]\n1. ▸ Waiting on you · session {session_id} · item {item_id} · since {since}\n   ↳ {label}"
    )
  })
}

/// The status response without its transient echo fields, which no status stores.
fn without_echoes(status: &Value) -> Value {
  let mut result = status.as_object().expect("a status response is an object").clone();
  result.remove("now_chars");
  result.remove("now_over_budget");
  result.remove("remaining_missing");
  Value::Object(result)
}

/// The link form the file server accepts for `path`.
fn file_link(path: &Path) -> String {
  format!("https://synthetic.invalid{}{}", file_urls::FILE_SERVER_MOUNT, path.display())
}

/// The bare file-server path an agent writes as an item link.
fn host_link(path: &Path) -> String {
  format!("{}{}", file_urls::FILE_SERVER_MOUNT, path.display())
}

/// The frames a page has received, read until the page goes quiet.
async fn drain(page: &mut Subscription) -> Vec<Value> {
  drain_with_timeout(page, Duration::from_millis(20)).await
}

async fn drain_with_timeout(page: &mut Subscription, quiet_period: Duration) -> Vec<Value> {
  let mut frames = Vec::new();
  while let Ok(Some(text)) = tokio::time::timeout(quiet_period, page.recv()).await {
    frames.push(serde_json::from_str::<Value>(&text).expect("a frame is JSON"));
  }
  frames
}

#[tokio::test]
async fn a_status_set_of_now_alone_keeps_the_other_items_and_records_one_event() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;

  let first = set_status(
    &home.features,
    &sid,
    &json!({"goal": "Ship the panel", "waiting": [waiting_item(&home, "Pick a layout")]})
      .to_string(),
  )
  .await
  .expect("the first set stores");
  let second = set_status(&home.features, &sid, VALID_SET).await.expect("the second set stores");

  assert_eq!(second["goal"], json!("Ship the panel"));
  assert_eq!(second["now"], json!("Running"));
  assert_eq!(
    without_item_times(&second["waiting"]),
    json!([{
      "text": "Pick a layout",
      "context": "The decision is active now. Options are continue or stop; continue is recommended.",
      "link": home.decision_link(), "kind": "takeoff"
    }])
  );
  assert_eq!(
    second["waiting"][0]["since_exact"],
    json!(true),
    "a new item starts at the set's time"
  );
  assert_eq!(second["now_chars"], json!(7));
  assert_eq!(second["now_over_budget"], json!(false));
  assert_ne!(second["updated_at"], first["updated_at"]);
  assert_eq!(stored(&home, &sid).await, without_echoes(&second));
  let events = status_events(&home, &sid);
  assert_eq!(
    events.iter().map(|event| event["web_status_changed"].clone()).collect::<Vec<_>>(),
    vec![json!(["goal", "waiting"]), json!(["now"]),]
  );
  assert_eq!(events[1]["content"], json!("Status updated: Now"));
  assert_eq!(events[1][WEB_STATUS], without_echoes(&second));
  assert!(events[1][WEB_STATUS].get("now_chars").is_none());
}

#[tokio::test]
async fn concurrent_sets_merge_under_the_control_lock() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;

  // Three sets touch disjoint items at once; each merges onto the status the previous write left, so no item's
  // write drops another's.
  let waiting_set_text = json!({"waiting": [waiting_item(&home, "Pick a layout")]}).to_string();
  let (goal_set, now_set, waiting_set) = tokio::join!(
    set_status(&home.features, &sid, r#"{"goal": "Ship the panel"}"#),
    set_status(&home.features, &sid, VALID_SET),
    set_status(&home.features, &sid, &waiting_set_text),
  );
  goal_set.expect("the goal set stores");
  now_set.expect("the now set stores");
  waiting_set.expect("the waiting set stores");

  let stored = stored(&home, &sid).await;
  assert_eq!(stored[GOAL_FIELD], json!("Ship the panel"), "the goal of one set is not dropped");
  assert_eq!(stored[NOW_FIELD], json!("Running"), "the now of one set is not dropped");
  assert_eq!(
    stored[WAITING_FIELD].as_array().expect("a waiting list").len(),
    1,
    "the waiting item is not dropped"
  );
}

#[tokio::test]
async fn a_divergent_or_missing_stored_readback_fails_the_set_check() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let response = set_status(&home.features, &sid, VALID_SET).await.expect("the set stores");
  let payload = without_echoes(&response);
  let meta = home.meta(&sid).await;
  require_stored_readback(&meta, &payload, &sid).expect("the stored table matches the write");

  let mut diverged = meta.clone();
  diverged.extra.insert(STATUS_FIELD.to_string(), json!({"now": "Other"}));
  let error =
    require_stored_readback(&diverged, &payload, &sid).expect_err("a divergent read-back fails");
  assert!(matches!(error, WebReplyError::Failed(_)), "{error:?}");

  let mut missing = meta.clone();
  missing.extra.insert(STATUS_FIELD.to_string(), json!(null));
  assert!(require_stored_readback(&missing, &payload, &sid).is_err(), "a missing status fails");
}

#[tokio::test]
async fn a_null_goal_is_refused_and_the_stored_goal_stays() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  set_status(&home.features, &sid, r#"{"goal": "Ship the panel", "now": "Running"}"#)
    .await
    .expect("the set stores");

  let error = set_status(&home.features, &sid, r#"{"goal": null}"#)
    .await
    .expect_err("a null Goal refuses the set");

  assert!(matches!(error, WebReplyError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, .. }));
  let stored = stored(&home, &sid).await;
  assert_eq!(stored["goal"], json!("Ship the panel"));
  assert_eq!(stored["now"], json!("Running"));
  assert_eq!(status_events(&home, &sid).len(), 1, "the refused set records no event");
}

/// A `goal` value that fails the Goal form refuses the set and names each failed condition; the stored Goal stays.
/// A set without a `goal` key succeeds on a session whose stored Goal is longer than the form allows.
#[tokio::test]
async fn a_goal_that_fails_the_form_is_refused_and_a_set_without_goal_stores() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  set_status(&home.features, &sid, r#"{"goal": "Ship the panel", "now": "Running"}"#)
    .await
    .expect("the set stores");

  for (goal, condition) in [
    ("", "no text"),
    ("  ", "no text"),
    ("Ship it.\nKeep it.", "line break"),
    ("Ship it.\rKeep it.", "line break"),
    ("# Ship it", "a Markdown heading"),
    (&"x".repeat(201), "201 characters"),
  ] {
    let error = set_status(&home.features, &sid, &json!({"goal": goal}).to_string())
      .await
      .expect_err("a Goal that fails the form refuses the set");
    let refusal = detail(error);
    assert!(refusal.contains(condition), "{condition}: {refusal}");
    assert!(refusal.contains("one line of at most 200 characters"), "{refusal}");
  }
  let kept = stored(&home, &sid).await;
  assert_eq!(kept["goal"], json!("Ship the panel"));
  assert_eq!(status_events(&home, &sid).len(), 1, "the refused sets record no event");

  let long_goal = "x".repeat(425);
  write_stored_status(
    &home,
    &sid,
    json!({"goal": long_goal, "now": null, "waiting": [], "updated_at": UtcDateTime::now().to_str()}),
  )
  .await;
  let response = set_status(&home.features, &sid, r#"{"now": "Still running"}"#)
    .await
    .expect("a set without a goal key stores over a longer stored Goal");
  assert_eq!(
    response["goal"],
    json!(long_goal),
    "the stored Goal stays until its manager changes it"
  );
  assert_eq!(stored(&home, &sid).await["now"], json!("Still running"));
}

#[tokio::test]
async fn a_status_set_reports_the_unicode_now_length_and_keeps_budget_fields_out_of_storage() {
  for (chars, over_budget) in [(200, false), (201, true)] {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let now = "界".repeat(chars);

    let response = set_status(&home.features, &sid, &json!({"now": now}).to_string())
      .await
      .expect("the Now stores even when over budget");

    assert_eq!(response["now_chars"], json!(chars));
    assert_eq!(response["now_over_budget"], json!(over_budget));
    assert_eq!(stored(&home, &sid).await, without_echoes(&response));
    assert!(status_events(&home, &sid)[0][WEB_STATUS].get("now_chars").is_none());
    assert!(status_events(&home, &sid)[0][WEB_STATUS].get("now_over_budget").is_none());
  }
}

#[tokio::test]
async fn a_status_set_without_now_reports_zero_chars() {
  let home = Home::new();
  let sid = home.manager("session", None).await;

  let response =
    set_status(&home.features, &sid, r#"{"goal": "Ship"}"#).await.expect("the set stores");

  assert_eq!(response["now_chars"], json!(0));
  assert_eq!(response["now_over_budget"], json!(false));
}

/// The `remaining_missing` echo of a set of `text` to the session.
async fn set_echo(home: &Home, session_id: &str, text: &str) -> bool {
  set_status(&home.features, session_id, text).await.expect("the set stores")["remaining_missing"]
    .as_bool()
    .expect("the echo is a boolean")
}

#[tokio::test]
async fn a_remaining_list_replaces_on_set_and_survives_a_set_that_leaves_it_out() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  // A set that changes Remaining reads its list first; the read of that list's content lets the retry store it.
  let changed =
    set_status(&home.features, &sid, r#"{"goal": "Ship", "remaining": ["Build", "Read back"]}"#)
      .await
      .expect_err("the first list needs its cold read");
  let refusal = detail(changed);
  assert!(refusal.contains("Remaining needs a cold read of this turn's record"), "{refusal}");
  pass_read(&home, &sid, &["Build", "Read back"], Some(&[])).await;
  set_status(&home.features, &sid, r#"{"goal": "Ship", "remaining": ["Build", "Read back"]}"#)
    .await
    .expect("the read list stores");

  let goal_only =
    set_status(&home.features, &sid, r#"{"goal": "Ship it"}"#).await.expect("the goal stores");
  assert_eq!(
    goal_only["remaining"],
    json!(["Build", "Read back"]),
    "a set that leaves the list out keeps it"
  );

  pass_read(&home, &sid, &["Read back"], Some(&["Build", "Read back"])).await;
  set_status(&home.features, &sid, r#"{"remaining": ["Read back"]}"#)
    .await
    .expect("the list replaces");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(["Read back"]));
  assert_eq!(
    status_events(&home, &sid).last().expect("an event")["web_status_changed"],
    json!(["remaining"])
  );

  // A re-submitted unchanged list is still named in the set's changed fields, which status-reread reads.
  set_status(&home.features, &sid, r#"{"remaining": ["Read back"]}"#)
    .await
    .expect("the unchanged list stores");
  assert_eq!(
    status_events(&home, &sid).last().expect("an event")["web_status_changed"],
    json!(["remaining"])
  );

  pass_read(&home, &sid, &[], Some(&["Read back"])).await;
  set_status(&home.features, &sid, r#"{"remaining": []}"#).await.expect("the empty list stores");
  assert_eq!(stored(&home, &sid).await["remaining"], json!([]));
}

#[tokio::test]
async fn emptying_remaining_waits_until_a_covered_plan_closes() {
  const LIST: &str = r#"{"remaining": ["Build the panel"]}"#;
  const EMPTY: &str = r#"{"remaining": []}"#;
  let plans = |takeoff_at: &str, closed: Value| {
    json!([{"id": 1, "title": "Replace the valves",
      "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
      "takeoff": {"v": 1, "at": takeoff_at}, "closed": closed}])
  };
  let covered = "2026-12-26T00:00:00Z";
  // Each registry, and whether its plan holds the list. The second plan predates the coverage constant.
  for (registry, holds) in [
    (Some(plans(covered, Value::Null)), true),
    (Some(plans("2026-07-20T01:00:00Z", Value::Null)), false),
    (None, false),
  ] {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    if let Some(registry) = registry {
      write_plans(&home, &sid, registry);
    }
    set_status(&home.features, &sid, EMPTY).await.expect("a list that is already empty stores");
    pass_read(&home, &sid, &["Build the panel"], Some(&[])).await;
    set_status(&home.features, &sid, LIST).await.expect("the read list stores");
    if holds {
      let events = status_events(&home, &sid).len();
      for call in [
        set_status(&home.features, &sid, EMPTY).await,
        unread_waiting(&home.features, &sid, EMPTY).await,
      ] {
        let refusal = detail(call.expect_err("emptying Remaining is refused"));
        assert!(refusal.contains("plan 1 \"Replace the valves\""), "{refusal}");
        assert!(refusal.contains("--as completed --report"), "{refusal}");
      }
      assert_eq!(stored(&home, &sid).await["remaining"], json!(["Build the panel"]));
      assert_eq!(status_events(&home, &sid).len(), events, "a refusal stores no event");
      write_plans(&home, &sid, plans(covered, json!({"as": "completed", "at": covered})));
    }
    pass_read(&home, &sid, &[], Some(&["Build the panel"])).await;
    set_status(&home.features, &sid, EMPTY).await.expect("no covered plan is open");
    assert_eq!(stored(&home, &sid).await["remaining"], json!([]));
  }
}

#[tokio::test]
async fn a_goal_web_session_without_remaining_echoes_missing_on_set_and_on_confirm() {
  let home = Home::new();
  let sid = home.manager("session", None).await;

  assert!(set_echo(&home, &sid, r#"{"goal": "Ship"}"#).await, "a set stores and echoes missing");
  assert_eq!(stored(&home, &sid).await["goal"], json!("Ship"), "the set stores as usual");
  assert!(stored(&home, &sid).await.get("remaining_missing").is_none(), "the echo is not stored");

  let confirmed = confirm_status(&home.features, &sid).await.expect("the confirm records");
  assert_eq!(confirmed["remaining_missing"], json!(true));
  assert_eq!(
    home.events(&sid).iter().filter(|event| event["type"] == "web_status_confirmed").count(),
    1
  );
  assert_eq!(stored(&home, &sid).await["goal"], json!("Ship"), "a confirm stores nothing");
}

#[tokio::test]
async fn remaining_missing_echoes_false_without_a_goal_with_remaining_after_a_close_or_when_archived()
 {
  let home = Home::new();
  let no_goal = home.manager("no goal", None).await;
  assert!(!set_echo(&home, &no_goal, r#"{"now": "Running"}"#).await, "no Goal");

  let filled = home.manager("filled", None).await;
  pass_read(&home, &filled, &["Build"], Some(&[])).await;
  assert!(
    !set_echo(&home, &filled, r#"{"goal": "Ship", "remaining": ["Build"]}"#).await,
    "a non-empty Remaining"
  );
  let confirmed = confirm_status(&home.features, &filled).await.expect("the confirm records");
  assert_eq!(confirmed["remaining_missing"], json!(false), "confirm echoes the same rule");

  let closing = home.manager("closing", None).await;
  home.launch_run(&closing, "run-1", &[], "2026-01-01T00:00:00Z");
  home
    .append(
      &closing,
      json!({
        "type": charliebot_core::event_types::TASK_CLOSE_REQUESTED,
        "request_id": "close-1",
        "owner_run_id": "run-1",
        "summary": "delivered",
        "result_refs": [],
        "run_ids": [],
      }),
    )
    .await;
  assert!(!set_echo(&home, &closing, r#"{"goal": "Ship"}"#).await, "a pending close request");

  let archived = home.manager("archived", None).await;
  home.features.store.archive_session(&archived).await.expect("the session archives");
  assert!(!set_echo(&home, &archived, r#"{"goal": "Ship"}"#).await, "an archived session");
}

#[tokio::test]
async fn an_operator_thread_stores_all_four_status_fields_without_a_refusal() {
  let home = Home::new();
  let thread = home
    .manager(
      "thread",
      Some((
        "slack_origin",
        json!({"team_id": "T1", "channel_id": "C1", "thread_ts": "1700000000.000100"}),
      )),
    )
    .await;
  check_waiting_item(&home, &thread, "Pick a layout").await;
  pass_read(&home, &thread, &["Build"], Some(&[])).await;
  let text = json!({
    "goal": "Ship",
    "remaining": ["Build"],
    "now": "Running",
    "waiting": [waiting_item(&home, "Pick a layout")],
  })
  .to_string();

  assert!(!set_echo(&home, &thread, &text).await, "a Goal with Remaining holds no reminder");
  let stored = stored_status(&home.meta(&thread).await)
    .expect("the status reads")
    .expect("a status is stored");
  assert_eq!(stored.goal.as_deref(), Some("Ship"));
  assert_eq!(stored.remaining, ["Build"]);
  assert_eq!(stored.now.as_deref(), Some("Running"));
  assert_eq!(stored.waiting.len(), 1);
}

#[tokio::test]
async fn a_thread_with_a_goal_and_no_remaining_echoes_the_reminder() {
  let home = Home::new();
  let thread = home
    .manager(
      "thread",
      Some((
        "slack_origin",
        json!({"team_id": "T1", "channel_id": "C1", "thread_ts": "1700000000.000100"}),
      )),
    )
    .await;
  assert!(set_echo(&home, &thread, r#"{"goal": "Ship"}"#).await, "a thread manager is a manager");
}

#[tokio::test]
async fn a_refused_status_set_stores_nothing_and_records_no_event() {
  let home = Home::new();
  let own = home.manager("own", None).await;
  let worker = home.worker(&own, "worker").await;
  let cases = [("unknown", VALID_SET, 404), ("worker", VALID_SET, 409), ("own", "not json", 422)];
  for (case, text, status) in cases {
    let sid = match case {
      "worker" => worker.as_str(),
      _ => own.as_str(),
    };
    let target = if case == "unknown" { "no-such-session" } else { sid };

    let error = set_status(&home.features, target, text).await.expect_err("the set is refused");

    match error {
      WebReplyError::Refused { status: code, .. } => {
        assert_eq!(code.as_u16(), status, "case {case} {text}")
      }
      other => panic!("case {case} {text}: expected a refusal, got {other:?}"),
    }
    assert_eq!(stored(&home, sid).await, Value::Null, "case {case} {text}");
    assert!(status_events(&home, sid).is_empty(), "case {case} {text}");
  }
}

#[test]
fn each_422_detail_reads_as_pydantic_and_the_status_module_words_it() {
  let cases = [
    ("not json", "Status file is not JSON: expected ident at line 1 column 2"),
    (r#"{"now": "a""#, "Status file is not JSON: EOF while parsing an object at line 1 column 11"),
    ("[1, 2]", "Status file is not a JSON object"),
    (
      "{}",
      "Status file names no item: give goal, now, waiting, remaining, keep_improving or quota_paced",
    ),
    (r#"{"colour": "red"}"#, "Status file is invalid: colour: Extra inputs are not permitted"),
    (r#"{"now": true}"#, "Status file is invalid: now: Input should be a valid string"),
    (r#"{"waiting": "x"}"#, "Status file is invalid: waiting: Input should be a valid list"),
    (r#"{"remaining": "x"}"#, "Status file is invalid: remaining: Input should be a valid list"),
    (
      r#"{"remaining": [" "]}"#,
      "Status file is invalid: remaining.0: Value error, must not be blank",
    ),
    (
      r#"{"remaining": [{"text": "Build", "done": true}]}"#,
      "Status file is invalid: remaining.0: Input should be a valid string",
    ),
    (
      r#"{"waiting": [5]}"#,
      "Status file is invalid: waiting.0: Input should be a valid dictionary or instance of WaitingItem",
    ),
    (r#"{"waiting": [{}]}"#, "Status file is invalid: waiting.0.text: Field required"),
    (
      r#"{"waiting": [{"text": "a", "link": 5}]}"#,
      "Status file is invalid: waiting.0.link: Input should be a valid string",
    ),
    (
      r#"{"waiting": [{"text": "Decide", "due": "today"}]}"#,
      "Status file is invalid: waiting.0.due: Extra inputs are not permitted",
    ),
    (
      r#"{"colour": 1, "goal": 5, "waiting": [{"text": 5, "zzz": 1}]}"#,
      "Status file is invalid: goal: Input should be a valid string; waiting.0.text: Input should be a valid string; waiting.0.zzz: Extra inputs are not permitted; colour: Extra inputs are not permitted",
    ),
    (
      r#"{"goal": 123456789012345678901234567890}"#,
      "Status file is invalid: goal: Input should be a valid string",
    ),
  ];
  for (text, expected) in cases {
    let error = parse_patch(text).expect_err("the status file is refused");
    assert_eq!(detail(error), expected, "text {text}");
  }
  assert_eq!(
    parse_patch(r#"{"goal": " "}"#)
      .expect("the shared Goal-form check receives the blank Goal")
      .goal,
    Some(Some(" ".to_string()))
  );
}

#[tokio::test]
async fn a_child_status_set_notifies_its_parent_and_grandparent_pages() {
  let home = Home::status_only();
  home.seed_manager("root", None);
  home.seed_manager("child", Some("root"));
  let grandchild = "grandchild";
  home.seed_manager(grandchild, Some("child"));
  let mut root_page = home.subscribe("root");
  let mut child_page = home.subscribe("child");

  set_status(&home.features, grandchild, VALID_SET).await.expect("the grandchild sets");

  // Each page also receives its own status message; the ancestor notices are the frames this test compares.
  let notice = json!({"type": SUBTREE_NOTICE_TYPE, "source_session_id": grandchild});
  let notices = |frames: Vec<Value>| -> Vec<Value> {
    frames.into_iter().filter(|frame| frame["type"] == SUBTREE_NOTICE_TYPE).collect()
  };
  assert_eq!(
    notices(drain_with_timeout(&mut child_page, Duration::from_millis(1)).await),
    vec![notice.clone()]
  );
  assert_eq!(
    notices(drain_with_timeout(&mut root_page, Duration::from_millis(1)).await),
    vec![notice]
  );
}

#[tokio::test]
async fn a_root_status_set_notifies_no_ancestor_page() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let mut root_page = home.subscribe(&root);

  set_status(&home.features, &root, VALID_SET).await.expect("the root sets");

  let notices: Vec<Value> = drain(&mut root_page)
    .await
    .into_iter()
    .filter(|frame| frame["type"] == SUBTREE_NOTICE_TYPE)
    .collect();
  assert!(notices.is_empty(), "the root has no ancestor page to notify");
}

#[tokio::test]
async fn the_status_read_lists_open_waiting_descendants_newest_first() {
  let home = Home::status_only();
  let (root, old, new, deep) = ("root", "old", "new", "deep");
  home.seed_manager(root, None);
  home.seed_manager(old, Some(root));
  home.seed_manager(new, Some(root));
  home.seed_manager(deep, Some(old));
  for (session_id, updated_at) in
    [(old, "2026-11-07T00:00:01Z"), (new, "2026-11-07T00:00:02Z"), (deep, "2026-11-07T00:00:03Z")]
  {
    let updated_at = UtcDateTime::parse(updated_at).unwrap();
    let status = WebStatus {
      keep_improving: false,
      quota_paced: false,
      goal: None,
      now: None,
      waiting: vec![WaitingItem {
        text: "decision".to_string(),
        context: Some(
          "The decision is active now. Options are continue or stop; continue is recommended."
            .to_string(),
        ),
        link: Some(home.decision_link()),
        kind: None,
        since: None,
        since_exact: None,
      }],
      remaining: Vec::new(),
      updated_at,
      confirmed_at: None,
    };
    home
      .features
      .store
      .update_slot_fields_at(
        session_id,
        OWNER,
        Map::from_iter([(STATUS_FIELD.to_string(), payload_of(&status))]),
        updated_at,
      )
      .await
      .unwrap()
      .unwrap();
  }

  let body = read_status(&home.features, root).await.expect("the read answers");

  assert_eq!(body["web_status"], Value::Null);
  let ids: Vec<&str> = body["descendants"]
    .as_array()
    .expect("a list")
    .iter()
    .map(|row| row["session_id"].as_str().unwrap())
    .collect();
  assert_eq!(ids, [deep, new, old]);
  let decision = WaitingItem {
    text: "decision".to_string(),
    context: Some(
      "The decision is active now. Options are continue or stop; continue is recommended."
        .to_string(),
    ),
    link: Some(home.decision_link()),
    kind: None,
    since: None,
    since_exact: None,
  };
  assert_eq!(
    without_item_times(&body["descendants"][0]["waiting"]),
    json!([{
      "text": "decision",
      "context": "The decision is active now. Options are continue or stop; continue is recommended.",
      "link": home.decision_link(),
      "item_id": waiting_id::item_id(&decision),
      "answered": false
    }])
  );
}

mod archived;
mod decision_links;
mod item_ids;
mod login_waits;
mod question_pages;
mod seed;
mod waiting_kind;

#[tokio::test]
async fn the_status_read_omits_empty_waiting_closed_and_archived_descendants() {
  let home = Home::status_only();
  let root = home.manager("root", None).await;
  let empty = home.child(&root, "empty").await;
  let closed = home.child(&root, "closed").await;
  let archived = home.child(&root, "archived").await;
  let empty_status = json!({
    "goal": null,
    "now": null,
    "waiting": [],
    "updated_at": UtcDateTime::now().to_str(),
  });
  let waiting_status = json!({
    "goal": null,
    "now": null,
    "waiting": [{
      "text": "hidden decision",
      "context": "The decision is active now. Options are continue or stop; continue is recommended.",
      "link": home.decision_link(),
    }],
    "updated_at": UtcDateTime::now().to_str(),
  });
  write_stored_status(&home, &empty, empty_status).await;
  write_stored_status(&home, &closed, waiting_status.clone()).await;
  write_stored_status(&home, &archived, waiting_status).await;
  archive_task(&home.features, &closed).await;
  home.features.store.archive_session(&archived).await.expect("the session archives");

  let body = read_status(&home.features, &root).await.expect("the read answers");

  assert!(body["descendants"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn the_status_read_carries_a_descendant_s_remaining_and_lists_a_remaining_only_one() {
  let home = Home::status_only();
  let root = home.manager("root", None).await;
  let both = home.child(&root, "both").await;
  let milestones_only = home.child(&root, "milestones").await;
  write_stored_status(
    &home,
    &both,
    json!({
      "goal": null,
      "now": null,
      "waiting": [{
        "text": "child decision",
        "context": "The decision is active now. Options are continue or stop; continue is recommended.",
        "link": home.decision_link(),
      }],
      "remaining": ["child milestone"],
      "updated_at": UtcDateTime::now().to_str(),
    }),
  )
  .await;
  write_stored_status(
    &home,
    &milestones_only,
    json!({
      "goal": null,
      "now": null,
      "waiting": [],
      "remaining": ["only a milestone"],
      "updated_at": UtcDateTime::now().to_str(),
    }),
  )
  .await;

  let body = read_status(&home.features, &root).await.expect("the read answers");

  let rows = body["descendants"].as_array().expect("a list");
  assert_eq!(rows.len(), 2);
  let by_id: HashMap<&str, &Value> =
    rows.iter().map(|row| (row["session_id"].as_str().unwrap(), row)).collect();
  assert_eq!(by_id[both.as_str()]["remaining"], json!(["child milestone"]));
  assert_eq!(by_id[both.as_str()]["waiting"].as_array().unwrap().len(), 1);
  assert_eq!(by_id[milestones_only.as_str()]["remaining"], json!(["only a milestone"]));
  assert_eq!(by_id[milestones_only.as_str()]["waiting"], json!([]));
}

#[tokio::test]
async fn the_status_read_names_the_session_s_own_task_state() {
  let home = Home::status_only();
  let root = home.manager("root", None).await;

  let body = read_status(&home.features, &root).await.expect("the read answers");
  assert_eq!(body["own_task_state"], json!("open"));

  // A closed task's stored items are left out of the status read.
  archive_task(&home.features, &root).await;
  let body = read_status(&home.features, &root).await.expect("the read answers");
  assert_eq!(body["own_task_state"], json!("archived"));
}

#[tokio::test]
async fn the_status_read_lists_open_direct_children_with_a_now_newest_first() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let old = home.child(&root, "old").await;
  let new = home.child(&root, "new").await;
  let deep = home.child(&old, "deep").await;
  set_status(&home.features, &old, r#"{"now": "Old step"}"#).await.expect("the old child sets");
  tokio::time::sleep(Duration::from_millis(2)).await;
  set_status(&home.features, &new, r#"{"now": "New step"}"#).await.expect("the new child sets");
  set_status(&home.features, &deep, r#"{"now": "Deep step"}"#).await.expect("the deep child sets");

  let body = read_status(&home.features, &root).await.expect("the read answers");

  assert_eq!(body["children"].as_array().unwrap().len(), 2);
  assert_eq!(
    body["children"]
      .as_array()
      .unwrap()
      .iter()
      .map(|row| row["session_id"].as_str().unwrap())
      .collect::<Vec<_>>(),
    [new.as_str(), old.as_str()]
  );
  assert_eq!(
    body["children"]
      .as_array()
      .unwrap()
      .iter()
      .map(|row| row["now"].as_str().unwrap())
      .collect::<Vec<_>>(),
    ["New step", "Old step"]
  );
  // A child on one option carries no backend label: the row's own name already stands for it.
  assert!(
    body["children"].as_array().unwrap().iter().all(|row| row.get("backend_label").is_none())
  );
  assert!(body["children"].as_array().unwrap().iter().all(|row| row.get("backend").is_none()));
  assert!(body["children"].as_array().unwrap().iter().all(|row| row.get("pool_member").is_none()));
}

#[tokio::test]
async fn the_status_read_shows_no_member_for_a_recorded_member_off_a_pool() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  set_status(&home.features, &child, r#"{"now": "Child step"}"#).await.expect("the child sets");
  // The child's backend is one option, not a pool, so the member recorded on it is not shown.
  let mut metadata = home
    .features
    .store
    .read_metadata_fresh(&child)
    .expect("the metadata reads")
    .expect("the child exists");
  metadata.set_extra(POOL_MEMBER_FIELD, json!("retired"));
  fs::write(
    home.features.store.metadata_path(&child),
    metadata.to_json_string(&home.features.hooks.metadata_slots(), true),
  )
  .expect("the member is recorded");

  let body = read_status(&home.features, &root).await.expect("the read answers");

  assert_eq!(body["children"].as_array().unwrap().len(), 1);
  assert!(body["children"][0].get("backend_label").is_none());
}

/// Record a session's backend and the member it ran on, as the store's metadata file carries them.
fn record_backend(home: &Home, session_id: &str, backend: &str, member: Option<&str>) {
  let mut metadata = home
    .features
    .store
    .read_metadata_fresh(session_id)
    .expect("the metadata reads")
    .expect("the session exists");
  metadata.backend = backend.to_string();
  metadata.set_extra(POOL_MEMBER_FIELD, member.map_or(Value::Null, |member| json!(member)));
  fs::write(
    home.features.store.metadata_path(session_id),
    metadata.to_json_string(&home.features.hooks.metadata_slots(), true),
  )
  .expect("the backend is recorded");
}

#[tokio::test]
async fn the_status_read_names_a_pool_child_with_its_compact_label() {
  let home = Home::with_pool("pool-a", "Pool A", "member-a", "CC · Member A");
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  record_backend(&home, &child, "pool-a", Some("member-a"));
  write_stored_status(
    &home,
    &child,
    json!({
      "goal": null,
      "now": "Child step",
      "waiting": [{"text": "Pick a layout", "context": "The layout is open now.", "link": home.decision_link()}],
      "updated_at": UtcDateTime::now().to_str(),
    }),
  )
  .await;

  let body = read_status(&home.features, &root).await.expect("the read answers");
  assert_eq!(body["children"][0]["backend_label"], "Pool A → Member A");
  assert_eq!(body["descendants"][0]["backend_label"], "Pool A → Member A");
}

#[tokio::test]
async fn the_status_read_reads_the_pool_label_for_a_member_the_pool_does_not_list() {
  let home = Home::with_pool("pool-a", "Pool A", "member-a", "CC · Member A");
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  record_backend(&home, &child, "pool-a", Some("member-b"));
  set_status(&home.features, &child, r#"{"now": "Child step"}"#).await.expect("the child sets");

  let body = read_status(&home.features, &root).await.expect("the read answers");

  assert_eq!(body["children"][0]["backend_label"], "Pool A");
}

#[tokio::test]
async fn the_status_read_omits_direct_children_without_an_open_now() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let empty = home.child(&root, "empty").await;
  let closed = home.child(&root, "closed").await;
  let archived = home.child(&root, "archived").await;
  set_status(&home.features, &empty, r#"{"goal": "No Now"}"#).await.expect("the empty child sets");
  set_status(&home.features, &closed, r#"{"now": "Closed step"}"#)
    .await
    .expect("the closed child sets");
  set_status(&home.features, &archived, r#"{"now": "Archived step"}"#)
    .await
    .expect("the archived child sets");
  archive_task(&home.features, &closed).await;
  home.features.store.archive_session(&archived).await.expect("the session archives");

  let body = read_status(&home.features, &root).await.expect("the read answers");

  assert!(body["children"].as_array().unwrap().is_empty());
}

#[test]
fn an_item_digest_names_its_fields_and_linked_file_bytes() {
  let directory = tempfile::tempdir().expect("the digest directory exists");
  let page = directory.path().join("waiting_page.html");
  fs::write(&page, "first").expect("the linked page writes");
  let item = parse_item(&json!({
    "text": "Pick a layout",
    "context": "Why now: the panel ships today.",
    "link": file_link(&page),
  }))
  .expect("the waiting item validates");

  let digest = item_sha256(&item).expect("the linked page reads");
  let changed = [
    parse_item(&json!({"text": "Pick a colour", "context": item.context, "link": item.link})).unwrap(),
    parse_item(&json!({"text": item.text, "context": "Why now: the panel ships tomorrow.", "link": item.link}))
      .unwrap(),
    parse_item(&json!({"text": item.text, "context": item.context, "link": null})).unwrap(),
  ];
  let mut changed_digests =
    changed.iter().map(item_sha256).collect::<Result<HashSet<_>, _>>().unwrap();
  fs::write(&page, "second").expect("the linked page changes");
  changed_digests.insert(item_sha256(&item).expect("the changed linked page reads"));

  assert_eq!(digest.len(), 64);
  assert!(!changed_digests.contains(&digest));
  assert_eq!(changed_digests.len(), 4);
}

#[test]
fn an_item_digest_matches_the_payload_for_an_item_without_a_link() {
  let item = parse_item(&json!({
    "text": "Pick a layout",
    "context": "Options: grid or list. Grid fits the panel; ships today é界.",
    "link": null,
  }))
  .expect("the waiting item validates");

  assert_eq!(
    item_sha256(&item).expect("an item without a link digests"),
    "c534de57a0d3cc97bf8ef2de09dfe0365098f087ad13f381715ab9bb43c6e737"
  );
}

#[test]
fn a_link_names_a_host_file_as_it_splits() {
  let names = |link: &str| file_urls::host_file(Some(link)).expect("the link splits");

  assert_eq!(names("/tmp/page.html"), Some(PathBuf::from("/tmp/page.html")));
  assert_eq!(names(" /tmp/page.html"), Some(PathBuf::from("/tmp/page.html")));
  assert_eq!(names("/tmp/page.html?"), Some(PathBuf::from("/tmp/page.html")));
  assert_eq!(names("/tmp/page.html#"), Some(PathBuf::from("/tmp/page.html")));
  assert_eq!(names("///tmp/page.html"), Some(PathBuf::from("/tmp/page.html")));
  assert_eq!(names(&file_link(Path::new("/tmp/page.html"))), Some(PathBuf::from("/tmp/page.html")));
  assert_eq!(names("/?session=synthetic"), None);
  assert_eq!(names("https://github.com/org/repo/pull/1"), None);
  assert_eq!(names("relative/page.html"), None);
  assert_eq!(file_urls::host_file(None).expect("an absent link splits"), None);
  assert_eq!(file_urls::host_file(Some("")).expect("an empty link splits"), None);
}

#[test]
fn an_item_digest_reads_bare_files_and_ignores_remote_links() {
  let directory = tempfile::tempdir().expect("the digest directory exists");
  let page = directory.path().join("waiting_page.html");
  fs::write(&page, "page bytes").expect("the linked page writes");
  let bare = parse_item(&json!({"text": "Pick a layout", "link": page.to_string_lossy()})).unwrap();
  let served = parse_item(&json!({"text": "Pick a layout", "link": file_link(&page)})).unwrap();
  let remote =
    parse_item(&json!({"text": "Pick a layout", "link": "https://github.com/org/repo/pull/1"}))
      .unwrap();
  let route = parse_item(&json!({"text": "Pick a layout", "link": "/?session=synthetic"})).unwrap();

  assert_eq!(item_sha256(&bare).unwrap().len(), 64);
  assert_ne!(item_sha256(&bare).unwrap(), item_sha256(&served).unwrap());
  assert_eq!(item_sha256(&remote).unwrap().len(), 64);
  assert_eq!(item_sha256(&route).unwrap().len(), 64);
}

#[test]
fn an_item_digest_adds_no_bytes_for_a_missing_file_or_a_directory() {
  let directory = tempfile::tempdir().expect("the digest directory exists");
  let page_directory = directory.path().join("page-directory");
  fs::create_dir(&page_directory).expect("the linked directory is created");
  let missing = parse_item(&json!({
    "text": "Pick a layout",
    "link": file_link(&directory.path().join("missing.html")),
  }))
  .expect("the waiting item validates");
  let linked_directory =
    parse_item(&json!({"text": "Pick a layout", "link": file_link(&page_directory)}))
      .expect("the waiting item validates");

  let digests = [item_sha256(&missing), item_sha256(&linked_directory)];

  assert!(
    digests.iter().all(Result::is_ok),
    "a missing file and a directory add no bytes: {digests:?}"
  );
  for digest in digests {
    assert_eq!(digest.expect("checked above").len(), 64);
  }
}

#[tokio::test]
async fn a_waiting_link_to_a_directory_can_be_cold_read_and_stored() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let directory = home.root().join("waiting_linked-directory");
  fs::create_dir(&directory).unwrap();
  let item = json!({
    "text": "Review the directory",
    "context": "The directory lists the generated pages. Options are browse or wait; browse is recommended.",
    "link": file_link(&directory), "kind": "takeoff",
  });
  let (status, _) = home
    .send(
      Method::POST,
      "/api/internal/web/cold-read-check",
      Some(json!({
        "session_id": sid,
        "name": "ask",
        "item": item.clone(),
        "backend": "synthetic-haiku",
        "answer": "(1) Browse. (2) Wait.\nKIND: takeoff\nCODES: none",
      })),
    )
    .await;
  assert_eq!(status, StatusCode::OK);

  let text = json!({"waiting": [item.clone()]}).to_string();
  let (status, response) = home
    .send(Method::POST, "/api/internal/web/status", Some(json!({"session_id": sid, "text": text})))
    .await;

  assert_eq!(status, StatusCode::OK);
  let expected = item.clone();
  assert_eq!(without_item_times(&response["waiting"]), json!([expected.clone()]));
  assert_eq!(without_item_times(&stored(&home, &sid).await["waiting"]), json!([expected]));
}

#[tokio::test]
async fn dead_links_in_every_status_field_refuse_before_any_cold_read_or_write() {
  for (endpoint, uri) in
    [("set", "/api/internal/web/status"), ("unread", "/api/internal/web/status/unread")]
  {
    for field in ["goal", "now", "remaining", "waiting_text", "waiting_context", "waiting_link"] {
      let home = Home::new();
      let sid = home.manager("session", None).await;
      let port = home.features.config.get().expect("the config loads").server.port;
      let session_dir = home.features.store.session_dir(&sid);
      let missing = home.root().join("waiting_missing-status-page.html");
      let canonical =
        format!("http://localhost:{port}{}{}", file_urls::FILE_SERVER_MOUNT, missing.display());
      let local_target = "artifacts/missing-status-page.html";
      let local_link = format!("[the page]({local_target})");
      let local_correct =
        format!("{}{}", file_urls::FILE_SERVER_MOUNT, session_dir.join(local_target).display());
      let local_detail = format!(
        "{}Dead file links; nothing was recorded.\n- {local_target}: a local path opens nothing on the web page. \
         Correct link: {local_correct}",
        crate::reply_holds::BOUNDARY_REFUSAL
      );
      let mut item = json!({
        "text": "Decide",
        "context": "The choice is ready. Options are keep or change; keep is recommended.",
        "link": home.decision_link(), "kind": "takeoff",
      });
      let (patch, expected_detail) = match field {
        "goal" => (json!({"goal": format!("Review {local_link}")}), Some(local_detail)),
        "now" => (json!({"now": format!("Review {local_link}")}), Some(local_detail)),
        "remaining" => (json!({"remaining": [format!("Review {local_link}")]}), Some(local_detail)),
        "waiting_text" => {
          item["text"] = json!(format!("Review {local_link}"));
          (json!({"waiting": [item]}), Some(local_detail))
        }
        "waiting_context" => {
          item["context"] = json!(format!("Review {local_link}"));
          (json!({"waiting": [item]}), Some(local_detail))
        }
        _ => {
          item["link"] = json!(canonical);
          (json!({"waiting": [item]}), None)
        }
      };
      let events_before = home.events(&sid).len();

      let (status, response) = home
        .send(Method::POST, uri, Some(json!({"session_id": sid, "text": patch.to_string()})))
        .await;

      assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{endpoint} {field}");
      let detail = response["detail"].as_str().expect("a refusal detail");
      if let Some(expected_detail) = expected_detail {
        assert_eq!(detail, expected_detail, "{endpoint} {field}");
      } else {
        assert!(
          detail.contains(&canonical) && detail.contains(&missing.display().to_string()),
          "{detail}"
        );
        assert!(
          detail.contains("mapped link") && detail.contains("No such file or directory"),
          "{detail}"
        );
        if endpoint == "set" {
          assert!(detail.contains("needs a cold read"), "{detail}");
        }
      }
      assert_eq!(stored(&home, &sid).await, Value::Null, "{endpoint} {field}");
      assert_eq!(home.events(&sid).len(), events_before, "{endpoint} {field}");
    }
  }
}

#[tokio::test]
async fn an_ask_check_records_the_item_digest_and_stays_out_of_the_for_you_layer() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = json!({"text": "Pick a layout", "context": "The panel folds context.", "link": home.decision_link()});
  let answer = "(1) Pick a layout.\n(2) NOT STATED.\nKIND: takeoff\nCODES: none";

  let response = record_item_check(&home.features, &sid, cold_read::ASK, &item, "haiku", answer)
    .await
    .expect("the ask check records");

  let digest = item_sha256(&parse_item(&item).unwrap()).unwrap();
  assert_eq!(response, json!({"item_sha256": digest}));
  let checks = ask_checks(&home, &sid);
  assert_eq!(checks.len(), 1);
  assert_eq!(
    json!({
      "type": checks[0]["type"],
      "name": checks[0]["name"],
      "content": checks[0]["content"],
      "item_sha256": checks[0]["item_sha256"],
      "backend": checks[0]["backend"],
      "answer": checks[0]["answer"],
    }),
    json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::ASK,
      "content": "Cold read of a Waiting on you item",
      "item_sha256": digest,
      "backend": "haiku",
      "answer": answer,
    })
  );
  let events = home.events(&sid);
  assert!(reply::for_you_entries(&home.features.store, &events).unwrap().is_empty());
  let compact = events.iter().map(ChatEvent::from_value).collect::<Vec<_>>();
  let messages =
    home.features.store.events_to_messages(&compact).expect("the ask cold-read record renders");
  assert!(
    messages
      .iter()
      .any(|message| message["role"] == COLD_READ_CHECK && message["name"] == cold_read::ASK)
  );
}

#[tokio::test]
async fn refused_ask_checks_record_nothing() {
  for (case, item, expected) in [
    ("blank", json!({"text": " "}), 422),
    ("extra", json!({"text": "Decide", "due": "today"}), 422),
    ("missing", json!({}), 422),
  ] {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let before = home.events(&sid);

    let error = record_item_check(&home.features, &sid, cold_read::ASK, &item, "haiku", "answer")
      .await
      .expect_err("the item is refused");

    assert!(
      matches!(error, WebReplyError::Refused { status, .. } if status.as_u16() == expected),
      "{case}"
    );
    assert_eq!(home.events(&sid), before, "{case}");
  }
  for case in ["unknown", "worker"] {
    let home = Home::new();
    let root = home.manager("session", None).await;
    let sid = if case == "worker" { home.worker(&root, "worker").await } else { root };
    let target = if case == "unknown" { "no-such-session" } else { sid.as_str() };
    let before = home.events(&sid);

    let error = record_item_check(
      &home.features,
      target,
      cold_read::ASK,
      &json!({"text": "Decide"}),
      "haiku",
      "answer",
    )
    .await
    .expect_err("the session is refused");

    let expected = if case == "unknown" { 404 } else { 409 };
    assert!(
      matches!(error, WebReplyError::Refused { status, .. } if status.as_u16() == expected),
      "{case}"
    );
    assert_eq!(home.events(&sid), before, "{case}");
  }
}

#[tokio::test]
async fn a_blank_cold_read_answer_records_nothing() {
  for answer in ["", "  \n"] {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let before = home.events(&sid);

    let error = record_item_check(
      &home.features,
      &sid,
      cold_read::ASK,
      &waiting_item(&home, "Decide"),
      "haiku",
      answer,
    )
    .await
    .expect_err("the blank answer is refused");

    assert!(
      matches!(error, WebReplyError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, .. }),
      "{answer:?}"
    );
    assert_eq!(home.events(&sid), before, "{answer:?}");

    let remaining_error =
      record_remaining_check(&home.features, &sid, r#"{"remaining": []}"#, "haiku", answer)
        .await
        .expect_err("the blank remaining answer is refused");
    assert!(
      matches!(
        remaining_error,
        WebReplyError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, .. }
      ),
      "{answer:?}"
    );
    assert_eq!(home.events(&sid), before, "{answer:?}");
  }
}

#[tokio::test]
async fn set_status_returns_all_refusals() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  set_status(&home.features, &sid, r#"{"now": "Running"}"#)
    .await
    .expect("the baseline status stores");
  let uncold_read = waiting_item(&home, "Run the covered release");
  let directory = tempfile::tempdir().expect("the page directory exists");
  let markdown = directory.path().join("waiting_source.md");
  fs::write(&markdown, "source text").expect("the mapped source writes");
  let bad_link = json!({
    "text": "Open the markdown source",
    "context": "The source is available now.",
    "link": file_link(&markdown), "kind": "takeoff",
  });
  record_ask(&home, &sid, &bad_link, "The page is available.\nKIND: takeoff\nCODES: none").await;
  let before = stored(&home, &sid).await;
  let status_event_count = status_events(&home, &sid).len();

  let error =
    set_status(&home.features, &sid, &json!({"waiting": [uncold_read, bad_link]}).to_string())
      .await
      .expect_err("the set has cold-read and page-link refusals");

  let detail = match error {
    WebReplyError::Refused { status, detail } => {
      assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
      detail
    }
    other => panic!("expected a refusal, got {other:?}"),
  };
  assert!(
    detail.contains("Run the covered release") && detail.contains("needs a cold read"),
    "{detail}"
  );
  assert!(
    detail.contains("waiting.1 item \"Open the markdown source\"")
      && detail.contains("non-page file"),
    "{detail}"
  );
  assert_eq!(stored(&home, &sid).await, before);
  assert_eq!(status_events(&home, &sid).len(), status_event_count);
}

#[tokio::test]
async fn set_status_full_list_keeps_s3() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let a = waiting_item(&home, "Keep the first action");
  let b = waiting_item(&home, "Repair the page link");
  for item in [&a, &b] {
    record_ask(&home, &sid, item, "The step is approved.\nKIND: takeoff\nCODES: none").await;
  }
  set_status(&home.features, &sid, &json!({"now": "Running", "waiting": [&a, &b]}).to_string())
    .await
    .expect("the original complete list stores");
  let original = stored(&home, &sid).await;
  let status_event_count = status_events(&home, &sid).len();
  let bad_b = json!({
    "text": b["text"],
    "context": b["context"],
    "link": "relative/missing.html", "kind": "takeoff",
  });

  let error = set_status(&home.features, &sid, &json!({"waiting": [&a, bad_b]}).to_string())
    .await
    .expect_err("the bad link refuses the complete list");

  assert!(
    matches!(&error, WebReplyError::Refused { status, .. } if *status == StatusCode::UNPROCESSABLE_ENTITY)
  );
  let detail = detail(error);
  assert!(
    detail.contains("Repair the page link") && detail.contains("not a decision page"),
    "{detail}"
  );
  assert_eq!(stored(&home, &sid).await, original);
  assert_eq!(status_events(&home, &sid).len(), status_event_count);

  let fixed_b = json!({
    "text": b["text"],
    "context": b["context"],
    "link": home.decision_link(), "kind": "takeoff",
  });
  record_ask(&home, &sid, &fixed_b, "The step is approved.\nKIND: takeoff\nCODES: none").await;
  check_kept_item(&home, &sid, "Keep the first action").await;
  check_kept_item(&home, &sid, "Repair the page link").await;
  let updated = set_status(&home.features, &sid, &json!({"waiting": [&a, &fixed_b]}).to_string())
    .await
    .expect("the corrected complete list stores");
  assert_eq!(
    updated["waiting"]
      .as_array()
      .unwrap()
      .iter()
      .map(|item| item["text"].as_str().unwrap())
      .collect::<Vec<_>>(),
    ["Keep the first action", "Repair the page link"]
  );
}

#[tokio::test]
async fn link_single_renderability_owner() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  set_status(&home.features, &sid, r#"{"now": "Running"}"#)
    .await
    .expect("the baseline status stores");
  let directory = tempfile::tempdir().expect("the source directory exists");
  let source = directory.path().join("waiting_changes.diff");
  fs::write(&source, "diff --git a/a b/a").expect("the source writes");
  let item = json!({
    "text": "Review the patch",
    "context": "The patch is ready.",
    "link": file_link(&source), "kind": "takeoff",
  });
  let request = json!({"session_id": sid, "text": json!({"waiting": [item]}).to_string()});
  let before = stored(&home, &sid).await;
  let status_event_count = status_events(&home, &sid).len();

  let (unread_status, unread) =
    home.send(Method::POST, "/api/internal/web/status/unread", Some(request.clone())).await;
  let (set_status_code, set) =
    home.send(Method::POST, "/api/internal/web/status", Some(request)).await;

  assert_eq!(unread_status, StatusCode::UNPROCESSABLE_ENTITY, "{unread}");
  assert_eq!(set_status_code, StatusCode::UNPROCESSABLE_ENTITY, "{set}");
  let unread_detail = unread["detail"].as_str().expect("the unread refusal has a detail");
  let set_detail = set["detail"].as_str().expect("the set refusal has a detail");
  assert!(unread_detail.contains("non-page file") && unread_detail.contains("waiting.0"));
  assert!(set_detail.contains("non-page file") && set_detail.contains("waiting.0"));
  assert!(set_detail.contains("needs a cold read"));
  assert_eq!(stored(&home, &sid).await, before);
  assert_eq!(status_events(&home, &sid).len(), status_event_count);
}

#[tokio::test]
async fn the_unread_query_tracks_ask_check_and_linked_file_changes_without_storing_status() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let directory = tempfile::tempdir().expect("the status page directory exists");
  let page = directory.path().join("waiting_page.html");
  fs::write(&page, "first").expect("the status page writes");
  let item = json!({
    "text": "Decide the sample size",
    "context": "The sweep costs $5 an hour. Options: 1k or 10k; 1k is recommended.",
    "link": file_link(&page), "kind": "takeoff",
  });
  let text = json!({"waiting": [item]}).to_string();

  let without_waiting = unread_waiting(&home.features, &sid, r#"{"now": "Checking"}"#)
    .await
    .expect("a status file without waiting items lists nothing");
  assert_eq!(
    without_waiting,
    json!({"unread": [], "now_round": {"held_reads": 0, "replay": null}})
  );
  let before = unread_waiting(&home.features, &sid, &text).await.expect("the unread query answers");
  assert_eq!(before, json!({"unread": [item]}));
  let digest = record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &item,
    "haiku",
    "1k is recommended.\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the ask check records");
  assert_eq!(digest["item_sha256"], item_sha256(&parse_item(&item).unwrap()).unwrap());
  assert_eq!(
    unread_waiting(&home.features, &sid, &text).await.expect("the read item is not unread"),
    json!({"unread": []})
  );
  fs::write(&page, "second").expect("the status page changes");
  assert_eq!(
    unread_waiting(&home.features, &sid, &text).await.expect("the changed item is unread"),
    json!({"unread": [item]})
  );
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
  assert_eq!(ask_checks(&home, &sid).len(), 1);
}

#[tokio::test]
async fn the_unread_query_reports_each_links_held_opening_reads() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let directory = tempfile::tempdir().expect("the status page directory exists");
  let page = directory.path().join("waiting_page.html");
  fs::write(&page, "first").expect("the status page writes");
  let item = json!({
    "text": "Decide the sample size",
    "context": "The sweep costs $5 an hour. Options: 1k or 10k; 1k is recommended.",
    "link": file_link(&page), "kind": "takeoff",
  });
  let text = json!({"waiting": [item]}).to_string();
  let link = item["link"].as_str().unwrap().to_string();

  let before = unread_waiting(&home.features, &sid, &text).await.expect("the unread query answers");
  assert_eq!(before, json!({"unread": [item]}), "no held reads yet");

  let findings = vec!["FROBNICATOR".to_string()];
  for _ in 0..2 {
    crate::opening_rounds::record_check(
      &home.features,
      &sid,
      &item,
      "synthetic-haiku",
      Some("judge answer"),
      &findings,
    )
    .await
    .expect("the opening read records");
  }

  let after = unread_waiting(&home.features, &sid, &text).await.expect("the unread query answers");
  assert_eq!(after["unread"], json!([item]));
  assert_eq!(after["opening_held_reads"][link.as_str()], json!(2));
  assert_eq!(after["opening_held_reads"].as_object().map(Map::len), Some(1));
  let opens: Vec<Value> = home
    .events(&sid)
    .into_iter()
    .filter(|event| event["type"] == COLD_READ_CHECK && event["name"] == cold_read::OPENING)
    .collect();
  assert_eq!(opens.len(), 2);
  assert_eq!(opens[0]["link"], json!(link));
  assert_eq!(opens[0]["findings"], json!(["FROBNICATOR"]));
}

#[tokio::test]
async fn an_unread_query_refuses_an_item_without_context_and_records_nothing() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let before = home.events(&sid);

  let error =
    unread_waiting(&home.features, &sid, r#"{"waiting": [{"text": "Decide", "kind": "takeoff"}]}"#)
      .await
      .expect_err("an item without context is refused");

  assert!(matches!(error, WebReplyError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, .. }));
  assert_eq!(home.events(&sid), before);
}

#[tokio::test]
async fn a_status_set_requires_nonblank_context_and_a_matching_current_digest() {
  let without_context = [
    json!({"text": "Approve the deploy", "kind": "takeoff"}),
    json!({"text": "Approve the deploy", "context": null, "kind": "takeoff"}),
    json!({"text": "Approve the deploy", "context": " ", "kind": "takeoff"}),
  ];
  for raw in without_context {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let error = set_status(&home.features, &sid, &json!({"waiting": [raw]}).to_string())
      .await
      .expect_err("a waiting item without context is refused");
    assert!(matches!(
      error,
      WebReplyError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, .. }
    ));
    assert_eq!(stored(&home, &sid).await, Value::Null);
    assert!(status_events(&home, &sid).is_empty());
    assert!(ask_checks(&home, &sid).is_empty());
  }

  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = json!({
    "text": "Approve the deploy",
    "context": "The release is ready now. Options are deploy or wait; deploy is recommended.",
    "link": home.decision_link(), "kind": "takeoff",
  });
  let text = json!({"waiting": [item]}).to_string();
  let error = set_status(&home.features, &sid, &text).await.expect_err("an unread item is refused");
  assert!(matches!(error, WebReplyError::Refused { status: StatusCode::CONFLICT, .. }));
  assert!(status_events(&home, &sid).is_empty());

  record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &item,
    "haiku",
    "deploy is recommended\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the cold read records");
  let response = set_status(&home.features, &sid, &text).await.expect("the read item stores");
  assert_eq!(
    without_item_times(&response["waiting"]),
    json!([{
      "text": "Approve the deploy",
      "context": "The release is ready now. Options are deploy or wait; deploy is recommended.",
      "link": home.decision_link(), "kind": "takeoff",
    }])
  );
  assert_eq!(stored(&home, &sid).await, without_echoes(&response));
  assert_eq!(status_events(&home, &sid).len(), 1);
}

#[tokio::test]
async fn a_changed_linked_page_makes_a_status_item_unread_again() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let directory = tempfile::tempdir().expect("the status page directory exists");
  let page = directory.path().join("waiting_page.html");
  fs::write(&page, "first page").expect("the status page writes");
  let item = json!({
    "text": "Approve the deploy",
    "context": "The release is ready now. Options are deploy or wait; deploy is recommended.",
    "link": file_link(&page), "kind": "takeoff",
  });
  record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &item,
    "haiku",
    "deploy is recommended\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the cold read records");
  fs::write(&page, "changed page").expect("the status page changes");

  let error = set_status(&home.features, &sid, &json!({"waiting": [item]}).to_string())
    .await
    .expect_err("the changed page invalidates the read");

  assert!(matches!(error, WebReplyError::Refused { status: StatusCode::CONFLICT, .. }));
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
  assert_eq!(ask_checks(&home, &sid).len(), 1);
}

#[tokio::test]
async fn the_status_read_refuses_an_unknown_or_worker_session() {
  for (case, status) in [("unknown", 404), ("worker", 409)] {
    let home = Home::new();
    let root = home.manager("session", None).await;
    let sid = if case == "worker" { home.worker(&root, "worker").await } else { root };
    let target = if case == "unknown" { "no-such-session" } else { sid.as_str() };

    let error = read_status(&home.features, target).await.expect_err("the read is refused");

    match error {
      WebReplyError::Refused { status: code, .. } => {
        assert_eq!(code.as_u16(), status, "case {case}")
      }
      other => panic!("case {case}: expected a refusal, got {other:?}"),
    }
  }
}

#[tokio::test]
async fn the_status_read_serves_a_thread_manager() {
  let home = Home::new();
  let thread = home
    .manager(
      "thread",
      Some((
        "slack_origin",
        json!({"team_id": "T1", "channel_id": "C1", "thread_ts": "1700000000.000100"}),
      )),
    )
    .await;

  read_status(&home.features, &thread).await.expect("a thread manager reads its status");
}

#[tokio::test]
async fn a_status_event_leaves_the_unread_mark_unchanged() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  assert!(!home.meta(&sid).await.has_unread);

  set_status(&home.features, &sid, VALID_SET).await.expect("the set stores");
  assert!(!home.meta(&sid).await.has_unread);

  home.features.store.mark_unread(&sid).await.expect("the session is marked");
  set_status(&home.features, &sid, r#"{"now": "Done"}"#).await.expect("the set stores");
  assert!(home.meta(&sid).await.has_unread);
}

// -------------------------------------------------------------------------
// Stale plan links: an old version or a closed lineage is refused in set and confirm
// -------------------------------------------------------------------------

/// The waiting items without the start-time fields that the server writes.
fn without_item_times(items: &Value) -> Value {
  Value::Array(
    items
      .as_array()
      .expect("a waiting list")
      .iter()
      .map(|item| {
        let mut item = item.as_object().expect("a waiting item object").clone();
        item.remove("since");
        item.remove("since_exact");
        item.remove("shown_since");
        Value::Object(item)
      })
      .collect(),
  )
}

/// The sessions directory the plan-link lookup reads the plan registries from.
fn sessions_dir(home: &Home) -> PathBuf {
  home.root().join("sessions")
}

/// A session artifact page whose bytes are the file name.
fn session_artifact(home: &Home, session_id: &str, name: &str) -> PathBuf {
  let path = sessions_dir(home).join(session_id).join("artifacts").join(name);
  fs::create_dir_all(path.parent().expect("the artifact directory"))
    .expect("the artifact directory writes");
  fs::write(&path, name).expect("the artifact page writes");
  path
}

/// One plan-registry version row.
fn plan_version(v: i64, relative: &str) -> Value {
  json!({
    "v": v,
    "file": relative,
    "created_at": "2026-10-24T00:00:00+00:00",
    "trigger": "initial",
    "base": null,
    "note": null,
  })
}

/// One plan-registry plan row.
fn plan(plan_id: i64, versions: Value, closed: Value) -> Value {
  json!({"id": plan_id, "title": format!("Plan {plan_id}"), "versions": versions, "takeoff": null, "closed": closed})
}

/// Writes `plans` as the session's plan registry.
fn write_plans(home: &Home, session_id: &str, plans: Value) {
  let path = sessions_dir(home).join(session_id).join("plans.json");
  fs::create_dir_all(path.parent().expect("the session directory"))
    .expect("the session directory writes");
  fs::write(&path, json!({"plans": plans}).to_string()).expect("the plan registry writes");
}

/// Writes `web_status` as the session's stored status field, as a prior set left it.
async fn write_stored_status(home: &Home, session_id: &str, web_status: Value) {
  let guard = home.features.store.control_lock().await;
  let mut values = Map::new();
  values.insert(STATUS_FIELD.to_string(), web_status);
  home
    .features
    .store
    .update_task_slot_fields_locked(&guard, session_id, OWNER, values)
    .await
    .expect("the stored status writes");
}

/// A status file whose one waiting item names `text`, `context` and `link`.
fn waiting_with_link(text: &str, link: Value) -> String {
  json!({"waiting": [{
    "text": text,
    "context": "The line is active now. Options are continue or stop; continue is recommended.",
    "link": link, "kind": "takeoff",
  }]})
  .to_string()
}

#[tokio::test]
async fn a_status_set_refuses_an_old_plan_link_before_the_cold_read() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let plan_sid = home.manager("plan-session", None).await;
  let v9 = session_artifact(&home, &plan_sid, "plan_01_v9.html");
  let v11 = session_artifact(&home, &plan_sid, "plan_01_v11.html");
  write_plans(
    &home,
    &plan_sid,
    json!([plan(
      1,
      json!([
        plan_version(9, "artifacts/plan_01_v9.html"),
        plan_version(11, "artifacts/plan_01_v11.html")
      ]),
      Value::Null,
    )]),
  );

  for (endpoint, uri) in
    [("set", "/api/internal/web/status"), ("unread", "/api/internal/web/status/unread")]
  {
    for field in ["text", "context", "link"] {
      let mut item = json!({
        "text": "Decide plan 1",
        "context": "The plan waits. Options are approve or revise; approve is recommended.",
        "link": home.decision_link(), "kind": "takeoff",
      });
      let plan_link = if field == "link" { file_link(&v9) } else { host_link(&v9) };
      item[field] = json!(plan_link);
      let text = json!({"waiting": [item]}).to_string();

      let (status, response) =
        home.send(Method::POST, uri, Some(json!({"session_id": sid, "text": text}))).await;

      assert_eq!(status, StatusCode::CONFLICT, "{endpoint} {field}");
      let detail = response["detail"].as_str().expect("a refusal detail");
      assert!(detail.contains("Stale plan links"), "{endpoint} {field}: {detail}");
      assert!(detail.contains(plan_link.as_str()), "{endpoint} {field}: {detail}");
      assert!(detail.contains(&v11.display().to_string()), "{endpoint} {field}: {detail}");
      if endpoint == "set" {
        assert!(detail.contains("needs a cold read"), "{endpoint} {field}: {detail}");
      }
      assert_eq!(stored(&home, &sid).await, Value::Null, "{endpoint} {field}");
      assert!(status_events(&home, &sid).is_empty(), "{endpoint} {field}");
      assert!(ask_checks(&home, &sid).is_empty(), "{endpoint} {field}");
    }
  }
}

#[tokio::test]
async fn status_confirm_refuses_a_stale_stored_plan_link() {
  for local_path in [false, true] {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let v9 = session_artifact(&home, &sid, "plan_01_v9.html");
    let v11 = session_artifact(&home, &sid, "plan_01_v11.html");
    write_plans(
      &home,
      &sid,
      json!([plan(
        1,
        json!([
          plan_version(9, "artifacts/plan_01_v9.html"),
          plan_version(11, "artifacts/plan_01_v11.html")
        ]),
        Value::Null,
      )]),
    );
    let link = if local_path { v9.display().to_string() } else { file_link(&v9) };
    write_stored_status(
      &home,
      &sid,
      json!({"waiting": [{
        "text": "Decide plan 1",
        "context": "The plan waits. Options are approve or revise; approve is recommended.",
        "link": link,
      }]}),
    )
    .await;

    let (status, response) = home
      .send(Method::POST, "/api/internal/web/status/confirm", Some(json!({"session_id": sid})))
      .await;

    assert_eq!(status, StatusCode::CONFLICT, "local path {local_path}");
    let detail = response["detail"].as_str().expect("a refusal detail");
    assert!(detail.contains(link.as_str()), "local path {local_path}: {detail}");
    assert!(detail.contains(&v11.display().to_string()), "local path {local_path}: {detail}");
    assert!(home.events(&sid).iter().all(|event| event["type"] != "web_status_confirmed"));
  }
}

#[tokio::test]
async fn status_refuses_a_link_to_a_closed_lineage() {
  for (endpoint, uri) in [
    ("set", "/api/internal/web/status"),
    ("unread", "/api/internal/web/status/unread"),
    ("confirm", "/api/internal/web/status/confirm"),
  ] {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let page = session_artifact(&home, &sid, "plan_02_v1.html");
    write_plans(
      &home,
      &sid,
      json!([plan(
        2,
        json!([plan_version(1, "artifacts/plan_02_v1.html")]),
        json!({"as": "completed"})
      )]),
    );
    write_stored_status(
      &home,
      &sid,
      json!({"waiting": [{
        "text": "Decide plan 2",
        "context": "The plan is closed. Options are reopen or stop; reopen is recommended.",
        "link": file_link(&page),
      }]}),
    )
    .await;
    let payload = if endpoint == "confirm" {
      json!({"session_id": sid})
    } else {
      json!({"session_id": sid, "text": waiting_with_link("Decide plan 2", json!(file_link(&page)))})
    };

    let (status, response) = home.send(Method::POST, uri, Some(payload)).await;

    assert_eq!(status, StatusCode::CONFLICT, "{endpoint}");
    assert!(
      response["detail"].as_str().expect("a refusal detail").contains("closed"),
      "{endpoint}"
    );
    assert!(
      home.events(&sid).iter().all(|event| event["type"] != "web_status_confirmed"),
      "{endpoint}"
    );
  }
}

#[tokio::test]
async fn status_confirmation_surfaces_an_unreadable_plan_registry() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let page = session_artifact(&home, &sid, "plan.html");
  fs::create_dir_all(sessions_dir(&home).join(&sid)).expect("the session directory writes");
  fs::write(sessions_dir(&home).join(&sid).join("plans.json"), "invalid JSON")
    .expect("the broken registry writes");
  write_stored_status(
    &home,
    &sid,
    json!({"waiting": [{"text": "Decide", "context": "The line is active now. Options are continue or stop; continue is recommended.", "link": file_link(&page)}]}),
  )
  .await;

  let (status, _response) = home
    .send(Method::POST, "/api/internal/web/status/confirm", Some(json!({"session_id": sid})))
    .await;

  assert_eq!(
    status,
    StatusCode::INTERNAL_SERVER_ERROR,
    "the unreadable registry fails the confirmation"
  );
  assert!(home.events(&sid).iter().all(|event| event["type"] != "web_status_confirmed"));
}

#[tokio::test]
async fn status_confirm_returns_the_stored_status_with_start_times_and_records_one_event() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let stored_at = "2026-10-24T00:00:00Z";
  write_stored_status(
    &home,
    &sid,
    json!({
      "waiting": [{
        "text": "Decide the deploy",
        "context": "The release is ready. Options are deploy or wait; deploy is recommended.",
      }],
      "updated_at": stored_at,
    }),
  )
  .await;

  let (status, response) = home
    .send(Method::POST, "/api/internal/web/status/confirm", Some(json!({"session_id": sid})))
    .await;

  assert_eq!(status, StatusCode::OK);
  let waited = &response["waiting"][0];
  assert_eq!(waited["since"], json!(stored_at), "the status time is the item's lower bound");
  assert_eq!(waited["since_exact"], json!(false));
  assert_eq!(response["updated_at"], json!(stored_at));
  let confirmed = home
    .events(&sid)
    .into_iter()
    .filter(|event| event["type"] == "web_status_confirmed")
    .collect::<Vec<_>>();
  assert_eq!(confirmed.len(), 1);
}

/// The `shown_since` of each waiting item a status read lists for the session.
fn shown_times(read: &Value) -> Vec<Value> {
  read["web_status"]["waiting"]
    .as_array()
    .expect("a waiting list")
    .iter()
    .map(|item| item["shown_since"].clone())
    .collect()
}

#[tokio::test]
async fn a_confirmation_and_a_kept_set_restart_the_shown_time_of_every_kept_item_and_keep_its_start()
 {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let listed = "2026-12-01T00:00:00Z";
  let context = "The line is active now. Options are continue or stop; continue is recommended.";
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": "Ship the panel",
      "now": null,
      "waiting": [
        {"text": "Decide A", "context": context, "link": home.decision_link(), "since": listed, "since_exact": true},
        {"text": "Decide B", "context": context, "link": home.decision_link(), "since": listed, "since_exact": false},
      ],
      "updated_at": listed,
    }),
  )
  .await;
  let before =
    read_status(&home.features, &sid).await.expect("the status reads before the confirm");
  assert_eq!(
    shown_times(&before),
    vec![json!(listed), json!(listed)],
    "an item shows its start until a confirm"
  );

  let confirmed = confirm_status(&home.features, &sid).await.expect("the status confirms");
  let confirmed_at = confirmed["confirmed_at"].clone();
  assert!(
    UtcDateTime::parse(confirmed_at.as_str().unwrap()).unwrap()
      > UtcDateTime::parse(listed).unwrap()
  );
  let after_confirm =
    read_status(&home.features, &sid).await.expect("the status reads after the confirm");
  assert_eq!(shown_times(&after_confirm), vec![confirmed_at.clone(), confirmed_at.clone()]);
  for item in after_confirm["web_status"]["waiting"].as_array().unwrap() {
    assert_eq!(item["since"], json!(listed), "the start a click carries does not move");
  }

  let set =
    set_status(&home.features, &sid, VALID_SET).await.expect("the Now-only set keeps both items");
  let after_set =
    read_status(&home.features, &sid).await.expect("the status reads after the kept set");
  assert_eq!(
    shown_times(&after_set),
    vec![set["confirmed_at"].clone(), set["confirmed_at"].clone()]
  );
  assert_eq!(after_set["web_status"]["waiting"][1]["since"], json!(listed));
  assert_eq!(after_set["web_status"]["waiting"][1]["since_exact"], json!(false));
}

#[tokio::test]
async fn a_confirmation_notifies_the_session_page_and_each_ancestor_page() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  let mut root_page = home.subscribe(&root);
  let mut child_page = home.subscribe(&child);

  confirm_status(&home.features, &child).await.expect("the child confirms");

  let notice = json!({"type": SUBTREE_NOTICE_TYPE, "source_session_id": child});
  let notices = |frames: Vec<Value>| -> Vec<Value> {
    frames.into_iter().filter(|frame| frame["type"] == SUBTREE_NOTICE_TYPE).collect()
  };
  assert_eq!(
    notices(drain_with_timeout(&mut child_page, Duration::from_millis(1)).await),
    vec![notice.clone()]
  );
  assert_eq!(
    notices(drain_with_timeout(&mut root_page, Duration::from_millis(1)).await),
    vec![notice]
  );
}

// -------------------------------------------------------------------------
// since: a stored item keeps its start time across a rewording or a plan version
// -------------------------------------------------------------------------

/// A waiting item whose text is `text` and whose link is `link`, as a status file names it.
fn planned_item(text: &str, link: Value) -> Value {
  json!({
    "text": text,
    "context": "The line is active now. Options are continue or stop; continue is recommended.",
    "link": link, "kind": "takeoff",
  })
}

/// Records a cold read of `item`, then stores the one-item status file that names it.
/// Answers the stored status.
async fn set_after_reads(home: &Home, session_id: &str, item: Value) -> Value {
  record_ask(home, session_id, &item, "continue is recommended.\nKIND: takeoff\nCODES: none").await;
  record_item_check(
    &home.features,
    session_id,
    cold_read::SETTLE,
    &item,
    "synthetic-haiku",
    "The record leaves the item open.",
  )
  .await
  .expect("the settle cold read records");
  set_status(&home.features, session_id, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the set stores")
}

#[tokio::test]
async fn since_keeps_the_start_time_of_the_same_text_and_a_reworded_item() {
  let home = Home::new();
  let sid = home.manager("session", None).await;

  let first =
    set_after_reads(&home, &sid, planned_item("Decide A", json!(home.decision_link()))).await;
  let since = first["waiting"][0]["since"].as_str().expect("a start time").to_string();
  assert_eq!(first["waiting"][0]["since_exact"], json!(true));
  let second =
    set_after_reads(&home, &sid, planned_item("Decide A", json!(home.decision_link()))).await;
  let third =
    set_after_reads(&home, &sid, planned_item("Decide B", json!(home.decision_link()))).await;

  assert_eq!(second["waiting"][0]["since"], json!(since), "the same text keeps its start time");
  assert_eq!(third["waiting"][0]["since"], json!(since), "a reworded item keeps its start time");
  assert_eq!(third["waiting"][0]["since_exact"], json!(true));
}

#[tokio::test]
async fn since_keeps_the_start_time_of_a_reworded_item_with_the_same_link() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let page = home.root().join("waiting_linked-page.html");
  fs::write(&page, "page").expect("the linked page writes");
  let link = file_link(&page);

  let first = set_after_reads(&home, &sid, planned_item("Review A", json!(link))).await;
  let second = set_after_reads(&home, &sid, planned_item("Review B", json!(link))).await;

  assert_eq!(
    second["waiting"][0]["since"], first["waiting"][0]["since"],
    "the same link pairs the reworded item with its stored item"
  );
}

#[tokio::test]
async fn since_keeps_the_start_time_when_a_plan_link_moves_to_its_new_version() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let v2 = session_artifact(&home, &sid, "plan_03_v2.html");
  let v3 = session_artifact(&home, &sid, "plan_03_v3.html");
  write_plans(
    &home,
    &sid,
    json!([plan(3, json!([plan_version(2, "artifacts/plan_03_v2.html")]), Value::Null)]),
  );

  let first =
    set_after_reads(&home, &sid, planned_item("Decide plan A", json!(file_link(&v2)))).await;
  let since = first["waiting"][0]["since"].as_str().expect("a start time").to_string();
  write_plans(
    &home,
    &sid,
    json!([plan(
      3,
      json!([
        plan_version(2, "artifacts/plan_03_v2.html"),
        plan_version(3, "artifacts/plan_03_v3.html")
      ]),
      Value::Null,
    )]),
  );
  let second =
    set_after_reads(&home, &sid, planned_item("Decide plan B", json!(file_link(&v3)))).await;

  assert_eq!(second["waiting"][0]["since"], json!(since), "one plan lineage pairs its versions");
}

#[tokio::test]
async fn legacy_items_read_with_a_lower_bound_and_keep_it_after_a_set() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let stored_at = "2026-10-24T00:00:00Z";
  write_stored_status(
    &home,
    &sid,
    json!({
      "waiting": [{
        "text": "Legacy decision",
        "context": "The line is active now. Options are continue or stop; continue is recommended.",
      }],
      "updated_at": stored_at,
    }),
  )
  .await;

  let (read_status, read) =
    home.send(Method::GET, &format!("/api/internal/web/status?session_id={sid}"), None).await;
  assert_eq!(read_status, StatusCode::OK);
  assert_eq!(read["web_status"]["waiting"][0]["since"], json!(stored_at));
  assert_eq!(read["web_status"]["waiting"][0]["since_exact"], json!(false));

  let written =
    set_after_reads(&home, &sid, planned_item("Legacy decision", json!(home.decision_link())))
      .await;

  assert_eq!(written["waiting"][0]["since"], json!(stored_at));
  assert_eq!(written["waiting"][0]["since_exact"], json!(false));
}

#[tokio::test]
async fn a_set_file_that_carries_a_start_time_field_is_refused() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = json!({
    "text": "Decide",
    "context": "The line is active. Options are continue or stop; continue is recommended.",
    "since": "2026-10-24T00:00:00Z",
    "since_exact": true,
  });

  let (status, response) = home
    .send(
      Method::POST,
      "/api/internal/web/status",
      Some(json!({"session_id": sid, "text": json!({"waiting": [item]}).to_string()})),
    )
    .await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(
    response["detail"].as_str().expect("a refusal detail").contains("are written by the server")
  );
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn repeated_status_reads_reuse_the_archive_verdict_and_task_state_folds() {
  let home = Home::new();
  let root = home.manager("status-root", None).await;
  let child = home.child(&root, "status-child").await;
  home.append(&child, json!({"type": "user", "content": "a pending question"})).await;
  write_stored_status(
    &home,
    &child,
    json!({
      "goal": null,
      "now": null,
      "waiting": [{
        "text": "Answer the pending question",
        "context": "The question is open.",
        "link": home.decision_link(),
        "since": "2026-11-01T12:00:00Z",
        "since_exact": true,
      }],
      "updated_at": "2026-11-01T12:00:00Z",
    }),
  )
  .await;
  let index_before = home.features.store.task_tree_index_build_count();

  read_status(&home.features, &root).await.expect("the status reads");

  let index_after_first = home.features.store.task_tree_index_build_count();
  let state_after_first = home.features.store.history_work().full_folds;
  assert_eq!(
    index_after_first, index_before,
    "the status write moves no index field, so the read builds nothing"
  );
  read_status(&home.features, &root).await.expect("the status reads again");
  assert_eq!(home.features.store.task_tree_index_build_count(), index_after_first);
  assert_eq!(home.features.store.history_work().full_folds, state_after_first);
}

/// The derived item one holder carries, as the host gate's reader gives it.
fn derived_row(session_id: &str) -> OpenWaitingRow {
  OpenWaitingRow {
    session_id: session_id.to_string(),
    text: "Approve the ssh login to synthetic-login-host on /host-auth".to_string(),
    context: Some("Synthetic login check".to_string()),
    link: Some("/host-auth".to_string()),
    since: UtcDateTime::parse("2026-11-01T21:43:00-07:00").expect("the fixture time parses"),
    task: None,
  }
}

#[tokio::test]
async fn a_derived_item_rides_the_status_of_its_open_holders_and_no_set_stores_it() {
  let home = Home::status_only();
  let (root, child, unrelated) = ("root", "child", "unrelated");
  home.seed_manager(root, None);
  home.seed_manager(child, Some(root));
  home.seed_manager(unrelated, None);
  set_derived_waiting(
    &home.root(),
    vec![derived_row(root), derived_row(child), derived_row(unrelated)],
  );

  let read = read_status(&home.features, root).await.expect("the status reads");
  let held = |read: &Value| -> Vec<String> {
    read["derived_waiting"]
      .as_array()
      .expect("the status lists its derived items")
      .iter()
      .map(|item| item["session_id"].as_str().expect("an item names its holder").to_string())
      .collect()
  };
  assert_eq!(
    held(&read),
    [root.to_string(), child.to_string()],
    "the holder and its open descendants, not the other session"
  );
  assert_eq!(
    held(&read_status(&home.features, child).await.expect("the child reads")),
    [child.to_string()]
  );

  // A set stores its own items and leaves the derived ones where the reader gives them.
  set_status(&home.features, root, VALID_SET).await.expect("the set stores");
  assert_eq!(stored(&home, root).await["waiting"], json!([]));
  let after = read_status(&home.features, root).await.expect("the status reads after the set");
  assert_eq!(held(&after), [root.to_string(), child.to_string()]);
  assert_eq!(after[WEB_STATUS]["waiting"], json!([]));
}

/// Creates a manager child under `parent` with an explicit `approver` on its task spec.
async fn child_with_approver(
  home: &Home,
  parent: &str,
  name: &str,
  approver: TaskApprover,
) -> String {
  let request = CreateTask {
    request_id: format!("child-{name}"),
    task_parent_id: Some(parent.to_string()),
    profile: TaskProfile::Manager,
    task: Some(TaskSpec { approver, ..Default::default() }),
    name: Some(name.to_string()),
    backend: None,
    group: None,
    session_id: None,
  };
  home
    .features
    .store
    .create_task(request, TaskCaller::Operator, Map::new())
    .await
    .expect("the child task is created")
    .id
}

#[tokio::test]
async fn parent_approved_session_refuses_non_empty_waiting_with_409_and_stores_nothing() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = child_with_approver(&home, &root, "parent-approved", TaskApprover::Parent).await;
  let expected_detail = concat!(
    "Status set refused; nothing was stored: this session's approver is its parent node, so it cannot add ",
    "Waiting on you items. Send blockers or approval requests to your parent via `charliebot session send`, ",
    "or pass `\"waiting\": []` to clear legacy items."
  );
  let unread_patch = json!({"waiting": [waiting_item(&home, "Approve merge")]}).to_string();
  let dead_link_patch = json!({
    "now": "Waiting",
    "waiting": [{"text": "Review [missing](artifacts/missing.html)", "context": "Ready now.", "kind": "takeoff"}],
  })
  .to_string();

  for (endpoint, uri) in
    [("unread", "/api/internal/web/status/unread"), ("set", "/api/internal/web/status")]
  {
    for (case, patch) in [("unread_item", &unread_patch), ("dead_link", &dead_link_patch)] {
      let (status, response) =
        home.send(Method::POST, uri, Some(json!({"session_id": child, "text": patch}))).await;

      assert_eq!(status, StatusCode::CONFLICT, "{endpoint} {case}");
      assert_eq!(response["detail"], json!(expected_detail), "{endpoint} {case}");
      assert_eq!(stored(&home, &child).await, Value::Null, "{endpoint} {case}");
      assert!(status_events(&home, &child).is_empty(), "{endpoint} {case}");
    }
  }
}

#[tokio::test]
async fn parent_approved_session_allows_clearing_legacy_waiting_with_empty_list() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = child_with_approver(&home, &root, "parent-approved", TaskApprover::Parent).await;
  write_stored_status(
    &home,
    &child,
    json!({
      "now": "Legacy",
      "waiting": [waiting_item(&home, "Legacy item")],
      "updated_at": "2026-11-01T00:00:00Z",
    }),
  )
  .await;

  let unread = unread_waiting(&home.features, &child, r#"{"waiting": []}"#)
    .await
    .expect("clearing waiting passes unread check");
  assert_eq!(unread, json!({"unread": []}));

  let cleared = set_status(&home.features, &child, r#"{"waiting": []}"#)
    .await
    .expect("clearing legacy waiting stores");
  assert_eq!(cleared["waiting"], json!([]));
  assert_eq!(stored(&home, &child).await["waiting"], json!([]));
  assert_eq!(stored(&home, &child).await["now"], json!("Legacy"));
  assert_eq!(status_events(&home, &child).len(), 1);
}

#[tokio::test]
async fn parent_approved_session_allows_updating_now_alone() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = child_with_approver(&home, &root, "parent-approved", TaskApprover::Parent).await;

  let unread = unread_waiting(&home.features, &child, VALID_SET)
    .await
    .expect("updating now passes unread check");
  assert_eq!(unread, json!({"unread": [], "now_round": {"held_reads": 0, "replay": null}}));

  let saved = set_status(&home.features, &child, VALID_SET).await.expect("updating now stores");
  assert_eq!(saved["now"], json!("Running"));
  assert_eq!(stored(&home, &child).await["now"], json!("Running"));
  assert_eq!(stored(&home, &child).await["waiting"], json!([]));
  assert_eq!(status_events(&home, &child).len(), 1);
}

#[tokio::test]
async fn user_approved_and_default_sessions_keep_allowing_waiting_items() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let default_child = home.child(&root, "default-child").await;
  let user_child = child_with_approver(&home, &root, "user-child", TaskApprover::User).await;

  for sid in [&root, &default_child, &user_child] {
    let item = planned_item("Approve deploy", json!(home.decision_link()));
    let payload = json!({"waiting": [item.clone()]}).to_string();

    assert_eq!(
      unread_waiting(&home.features, sid, &payload).await.expect("unread checks"),
      json!({"unread": [item]})
    );
    record_ask(&home, sid, &item, "continue is recommended.\nKIND: takeoff\nCODES: none").await;
    let saved = set_status(&home.features, sid, &payload).await.expect("waiting stores");

    assert_eq!(without_item_times(&saved["waiting"]), json!([item]));
    assert_eq!(without_item_times(&stored(&home, sid).await["waiting"]), json!([item]));
  }
}

// -------------------------------------------------------------------------
// settle: the kept items are read against the turn's record
// -------------------------------------------------------------------------

/// A `settle` record for `item` at `timestamp`, as the cold-read route writes it.
async fn append_settle_record(home: &Home, session_id: &str, item: &Value, timestamp: &str) {
  let digest =
    item_sha256(&parse_item(item).expect("the item validates")).expect("the item digests");
  home
    .append(
      session_id,
      json!({
        "type": COLD_READ_CHECK,
        "name": cold_read::SETTLE,
        "content": "Cold read of the kept Waiting on you items",
        ITEM_SHA256: digest,
        "backend": "synthetic-haiku",
        "answer": "The record leaves the item open.",
        "timestamp": timestamp,
      }),
    )
    .await;
}

/// Stores the one waiting item under test with its ask record, then answers the status the session stores.
async fn store_one_item(home: &Home, session_id: &str, item: &Value) {
  record_ask(home, session_id, item, "The item is ready.\nKIND: takeoff\nCODES: none").await;
  set_status(&home.features, session_id, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the item stores");
}

#[tokio::test]
async fn the_unread_query_names_each_kept_item_and_carries_the_bounded_turn_record() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = waiting_item(&home, "Decide the layout");
  store_one_item(&home, &sid, &item).await;
  home
    .append(
      &sid,
      json!({"type": "assistant", "timestamp": "2026-01-01T00:00:01Z",
        "message": {"content": [{"type": "text", "text": "The layout is chosen."}]}}),
    )
    .await;

  let unread =
    unread_waiting(&home.features, &sid, &json!({"waiting": [item.clone()]}).to_string())
      .await
      .expect("the unread query answers");

  assert_eq!(unread["unread"], json!([]));
  let settle = unread["settle"].as_array().expect("the answer names the kept items");
  assert_eq!(settle.len(), 1);
  assert_eq!(settle[0]["text"], json!("Decide the layout"));
  let turn_text = unread["turn_text"].as_str().expect("the answer carries the turn record");
  assert!(turn_text.contains("agent: The layout is chosen."), "{turn_text}");
  assert!(
    !turn_text.contains("cold_read_check"),
    "the record excludes the cold-read records: {turn_text}"
  );
  assert!(
    !turn_text.contains("Status updated"),
    "the record carries the status payload, not its line: {turn_text}"
  );
}

#[tokio::test]
async fn a_settle_record_after_the_last_input_clears_the_kept_item() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = waiting_item(&home, "Decide the layout");
  store_one_item(&home, &sid, &item).await;
  append_settle_record(&home, &sid, &item, "2026-01-01T00:00:05Z").await;

  let unread = unread_waiting(&home.features, &sid, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the unread query answers");

  assert_eq!(unread, json!({"unread": []}), "a read kept item is neither unread nor a settle item");
}

#[tokio::test]
async fn a_settle_record_before_the_turns_last_input_leaves_the_item_kept() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = waiting_item(&home, "Decide the layout");
  store_one_item(&home, &sid, &item).await;
  home.launch_run(&sid, "run-1", &["u1"], "2026-01-01T00:00:10Z");
  home
    .append(&sid, json!({"type": "user", "id": "u1", "content": "What now?", "timestamp": "2026-01-01T00:00:09Z"}))
    .await;
  append_settle_record(&home, &sid, &item, "2026-01-01T00:00:05Z").await;

  let before =
    unread_waiting(&home.features, &sid, &json!({"waiting": [item.clone()]}).to_string())
      .await
      .expect("the unread query answers");
  assert_eq!(
    before["settle"].as_array().map(Vec::len),
    Some(1),
    "a read from before the input does not settle it"
  );

  append_settle_record(&home, &sid, &item, "2026-01-01T00:00:11Z").await;
  let after = unread_waiting(&home.features, &sid, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the unread query answers");
  assert_eq!(after, json!({"unread": []}));
}

#[tokio::test]
async fn a_set_that_names_a_kept_item_refuses_until_its_settle_record_exists() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = waiting_item(&home, "Decide the layout");
  store_one_item(&home, &sid, &item).await;
  let events = status_events(&home, &sid).len();

  let error = set_status(&home.features, &sid, &json!({"waiting": [item.clone()]}).to_string())
    .await
    .expect_err("a kept item needs its settle read");
  let detail = detail(error);
  assert!(detail.contains("was kept, so it needs a cold read of this turn's record"), "{detail}");
  assert_eq!(status_events(&home, &sid).len(), events, "the refusal stores nothing");

  append_settle_record(&home, &sid, &item, "2026-01-01T00:00:05Z").await;
  assert_eq!(settle_checks(&home, &sid).len(), 1, "the settle record exists before the second set");
  set_status(&home.features, &sid, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the read item stores");
}

/// The session-api router's answer to one GET request.
async fn session_api_get(home: &Home, uri: &str) -> Value {
  use tower::ServiceExt as _;
  let request = Request::builder().uri(uri).body(Body::empty()).expect("the request builds");
  let response = charliebot_session_api::routes(&home.handles)
    .oneshot(request)
    .await
    .expect("the session-api router is infallible");
  assert_eq!(response.status(), StatusCode::OK, "{uri}");
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  serde_json::from_slice(&bytes).expect("the body is JSON")
}

#[tokio::test]
async fn the_turn_record_and_the_settle_list_stay_out_of_every_browser_route() {
  let home = Home::new();
  // The status poll's body memo is process-global, so this test's session name must differ from every other
  // test's: a shared deterministic session id would let one home's answer serve the other's request.
  let sid = home.manager("cold-read-isolation", None).await;
  let item = waiting_item(&home, "Decide the layout");
  store_one_item(&home, &sid, &item).await;
  let secret = "the-unstated-settling-fact";
  home
    .append(
      &sid,
      json!({"type": "assistant", "timestamp": "2026-01-01T00:00:01Z",
        "message": {"content": [{"type": "text", "text": secret}]}}),
    )
    .await;

  let (status, unread) = home
    .send(
      Method::POST,
      "/api/internal/web/status/unread",
      Some(json!({"session_id": sid, "text": json!({"waiting": [item]}).to_string()})),
    )
    .await;
  assert_eq!(status, StatusCode::OK);
  assert!(unread["settle"].is_array(), "{unread}");
  assert!(unread["turn_text"].as_str().is_some_and(|text| text.contains(secret)), "{unread}");

  let (status, internal) =
    home.send(Method::GET, &format!("/api/internal/web/status?session_id={sid}"), None).await;
  assert_eq!(status, StatusCode::OK);
  let bodies = vec![
    internal,
    session_api_get(&home, &format!("/api/sessions/{sid}/bootstrap")).await,
    session_api_get(&home, &format!("/api/sessions/{sid}/events?before=100&limit=40")).await,
    session_api_get(&home, &format!("/api/sessions/{sid}")).await,
    session_api_get(&home, "/api/sessions/").await,
    session_api_get(&home, &format!("/api/sessions/status?ids={sid}")).await,
    session_api_get(&home, "/api/sessions/search?q=layout").await,
  ];
  for body in bodies {
    // The conversation itself is public to the page; the assembled turn record and the settle list are not.
    let text = body.to_string();
    assert!(!text.contains("turn_text"), "{text}");
    assert!(!text.contains("\"settle\""), "{text}");
  }
  // The live frames the socket sends for each stored event carry neither either.
  let session_events = home.events(&sid);
  let numbered_events = session_events.iter().enumerate();
  for (index, event) in numbered_events {
    let frames = charliebot_store::streaming::socket_frames(event, index, Vec::new())
      .expect("the frames build");
    let text = Value::Array(frames).to_string();
    assert!(!text.contains("turn_text"), "{text}");
    assert!(!text.contains("\"settle\""), "{text}");
  }
}

/// The answer of a passing Remaining read: its milestone answer, and an ownership line that names no item.
const PASSING_READ: &str = "Yes.\nOWNERSHIP: none";

/// The text a Remaining read records for `list` against `previous`, as the CLI sends it.
fn read_text(list: &[&str], previous: Option<&[&str]>) -> String {
  let values = |items: &[&str]| -> Vec<Value> { items.iter().map(|item| json!(item)).collect() };
  cold_read_record::remaining_read_text(&values(list), previous.map(values).as_deref())
}

/// The text that the CLI records for the read the unread answer asks for.
fn read_text_of(unread: &Value) -> String {
  let list: Vec<Value> = unread["remaining"].as_array().cloned().unwrap_or_default();
  let previous: Option<Vec<Value>> =
    unread.get("previous_remaining").and_then(Value::as_array).cloned();
  cold_read_record::remaining_read_text(&list, previous.as_deref())
}

/// Records a passing Remaining read of `list` against `previous`.
async fn pass_read(home: &Home, session_id: &str, list: &[&str], previous: Option<&[&str]>) {
  record_remaining_check(
    &home.features,
    session_id,
    &read_text(list, previous),
    "synthetic-haiku",
    PASSING_READ,
  )
  .await
  .expect("the remaining read records");
}

/// Appends one `remaining` cold-read record of `list` against `previous` with `timestamp`, as the CLI's cold-read-check
/// call writes one.
async fn append_remaining_record(
  home: &Home,
  session_id: &str,
  list: &[&str],
  previous: Option<&[&str]>,
  timestamp: &str,
) {
  home
    .append(
      session_id,
      json!({
        "type": COLD_READ_CHECK,
        "name": cold_read::REMAINING,
        "content": "Cold read of the Remaining list",
        REMAINING_SHA256: sha256_bytes_hex(read_text(list, previous).as_bytes()),
        "backend": "synthetic-haiku",
        "answer": PASSING_READ,
        "findings": [],
        "timestamp": timestamp,
      }),
    )
    .await;
}

/// The remaining cold-read records of the session's log.
fn remaining_checks(home: &Home, session_id: &str) -> Vec<Value> {
  home
    .events(session_id)
    .into_iter()
    .filter(|event| event["type"] == COLD_READ_CHECK && event["name"] == cold_read::REMAINING)
    .collect()
}

/// The stored status with a Remaining list, the running turn whose input woke it, and the user event the run
/// received.
async fn a_manager_with_remaining_and_an_input(home: &Home, session_id: &str, run_id: &str) {
  write_stored_status(
    home,
    session_id,
    json!({
      "goal": "Ship",
      "now": "Running",
      "remaining": ["Land the list"],
      "waiting": [],
      "updated_at": "2026-01-01T00:00:00Z",
    }),
  )
  .await;
  home.launch_run(session_id, run_id, &["u1"], "2026-01-01T00:00:10Z");
  home
    .append(
      session_id,
      json!({"type": "user", "id": "u1", "content": "How is it going?", "timestamp": "2026-01-01T00:00:09Z"}),
    )
    .await;
}

#[tokio::test]
async fn a_partial_set_on_an_input_turn_with_stored_remaining_reads_remaining_until_it_records() {
  let home = Home::new();
  let sid = home.manager("remaining-gate", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;

  let unread = unread_waiting(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect("the unread query answers");
  assert_eq!(unread["unread"], json!([]));
  assert_eq!(
    unread["remaining"],
    json!(["Land the list"]),
    "the prospective list rides the answer"
  );
  assert!(unread.get("previous_remaining").is_none(), "an unchanged list names no previous list");
  assert!(
    unread["turn_text"].as_str().is_some_and(|text| text.contains("How is it going?")),
    "{unread}"
  );

  let error = set_status(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect_err("the set refuses until the read records");
  assert!(detail(error).contains("Remaining needs a cold read of this turn's record"));
  assert!(status_events(&home, &sid).is_empty(), "the refusal stores nothing");

  append_remaining_record(&home, &sid, &["Land the list"], None, "2026-01-01T00:00:11Z").await;
  let stored_status = set_status(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect("the recorded read stores");
  assert_eq!(without_echoes(&stored_status)["remaining"], json!(["Land the list"]));
}

#[tokio::test]
async fn a_remaining_read_answer_carries_the_submitted_goal_else_the_stored_one() {
  let home = Home::new();
  let sid = home.manager("remaining-goal", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;

  let unread = unread_waiting(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect("the unread query answers");
  assert_eq!(unread["goal"], json!("Ship"), "the stored Goal rides the read's answer");

  let unread = unread_waiting(
    &home.features,
    &sid,
    &json!({"goal": "Land it differently", "remaining": ["Land the list"]}).to_string(),
  )
  .await
  .expect("the unread query answers");
  assert_eq!(
    unread["goal"],
    json!("Land it differently"),
    "the submitted Goal wins over the stored one"
  );

  write_stored_status(&home, &sid, json!({"now": "Running", "remaining": [], "waiting": []})).await;
  let unread = unread_waiting(&home.features, &sid, &json!({"waiting": []}).to_string())
    .await
    .expect("the unread query answers");
  assert!(unread.get("goal").is_none(), "no remaining read, no Goal: {unread}");
}

#[tokio::test]
async fn a_revised_remaining_list_reads_its_own_content_before_it_stores() {
  let home = Home::new();
  let sid = home.manager("remaining-change", None).await;

  let unread =
    unread_waiting(&home.features, &sid, &json!({"remaining": ["Land the list"]}).to_string())
      .await
      .expect("the unread query answers");
  assert_eq!(unread["remaining"], json!(["Land the list"]));
  assert_eq!(unread["previous_remaining"], json!([]), "a first list replaces the empty stored one");

  let error =
    set_status(&home.features, &sid, &json!({"remaining": ["Land the list"]}).to_string())
      .await
      .expect_err("the changed list refuses until the read records");
  assert!(detail(error).contains("Remaining needs a cold read of this turn's record"));

  append_remaining_record(&home, &sid, &["Land the list"], Some(&[]), "2026-01-01T00:00:01Z").await;
  set_status(&home.features, &sid, &json!({"remaining": ["Land the list"]}).to_string())
    .await
    .expect("the recorded read stores its list");

  let revised = json!({"remaining": ["Revised milestone"]}).to_string();
  let unread =
    unread_waiting(&home.features, &sid, &revised).await.expect("the revised list is read");
  assert_eq!(unread["remaining"], json!(["Revised milestone"]));
  assert_eq!(unread["previous_remaining"], json!(["Land the list"]));
  let error = set_status(&home.features, &sid, &revised)
    .await
    .expect_err("the revised list refuses until it is read");
  assert!(detail(error).contains("Remaining needs a cold read of this turn's record"));

  append_remaining_record(
    &home,
    &sid,
    &["Revised milestone"],
    Some(&["Land the list"]),
    "2026-01-01T00:00:02Z",
  )
  .await;
  set_status(&home.features, &sid, &revised)
    .await
    .expect("the recorded read stores the revised list");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(["Revised milestone"]));
  assert_eq!(remaining_checks(&home, &sid).len(), 2, "each list content runs its own read");
}

#[tokio::test]
async fn clearing_a_non_empty_remaining_reads_it_once_before_it_stores() {
  let home = Home::new();
  let sid = home.manager("remaining-clear", None).await;
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": "Ship",
      "now": "Running",
      "remaining": ["Land the list"],
      "waiting": [],
      "updated_at": "2026-01-01T00:00:00Z",
    }),
  )
  .await;

  let unread = unread_waiting(&home.features, &sid, &json!({"remaining": []}).to_string())
    .await
    .expect("the unread query answers");
  assert_eq!(unread["remaining"], json!([]));
  assert_eq!(
    unread["previous_remaining"],
    json!(["Land the list"]),
    "a clear names the list it clears"
  );

  let error = set_status(&home.features, &sid, &json!({"remaining": []}).to_string())
    .await
    .expect_err("the clear refuses until the read records");
  assert!(detail(error).contains("Remaining needs a cold read of this turn's record"));

  append_remaining_record(&home, &sid, &[], Some(&["Land the list"]), "2026-01-01T00:00:01Z").await;
  set_status(&home.features, &sid, &json!({"remaining": []}).to_string())
    .await
    .expect("the clear stores");
  assert_eq!(stored(&home, &sid).await["remaining"], json!([]));
}

#[tokio::test]
async fn an_item_handed_to_another_session_is_held_twice_then_stored_on_the_third_submission() {
  let home = Home::new();
  let sid = home.manager("handed", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  let list = ["Hand the review to the parent", "Land the list"];
  let text = json!({"remaining": list}).to_string();
  let finding = "item 1: the next step after its wait belongs to the parent session.";
  let hold = format!("No.\nOWNERSHIP: {finding}");
  let judged: Vec<String> = list.iter().map(|item| item.to_string()).collect();

  for _ in 0..2 {
    let unread = unread_waiting(&home.features, &sid, &text).await.expect("the query answers");
    assert_eq!(unread["remaining"], json!(list), "the submission reads the list");
    record_remaining_check(&home.features, &sid, &read_text_of(&unread), "synthetic-haiku", &hold)
      .await
      .expect("the held read records");
    let lines = remaining_rounds::hold_lines(
      &remaining_rounds::findings(&hold, &judged, &sid).expect("the answer parses"),
    );
    assert_eq!(lines[0], format!("FAIL Remaining: {finding}"));
  }

  let unread =
    unread_waiting(&home.features, &sid, &text).await.expect("the third submission answers");
  assert!(unread.get("remaining").is_none(), "the third submission reads nothing: {unread}");
  set_status(&home.features, &sid, &text).await.expect("the third submission stores the list");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
  let findings: Vec<Value> =
    remaining_checks(&home, &sid).iter().map(|check| check["findings"].clone()).collect();
  assert_eq!(findings, [json!([finding]), json!([finding])], "both held reads keep their findings");
}

#[tokio::test]
async fn a_read_that_heads_its_lines_with_the_question_names_stores_on_the_first_read() {
  let home = Home::new();
  let sid = home.manager("headed", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  let list = ["Land the list", "Ship the release"];
  let text = json!({"remaining": list}).to_string();

  let unread = unread_waiting(&home.features, &sid, &text).await.expect("the query answers");
  record_remaining_check(
    &home.features,
    &sid,
    &read_text_of(&unread),
    "synthetic-haiku",
    "**Remaining：** 是。\n**Ownership：** OWNERSHIP: none",
  )
  .await
  .expect("the read records");

  set_status(&home.features, &sid, &text).await.expect("the list stores");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
}

/// The `ITEM` lines of a Remaining read answer over `items`: item `named` reads OWN yes, ALONE yes, ASKS 2, and every
/// other item passes.
fn split_lines(items: usize, named: usize) -> String {
  (1..=items)
    .map(|number| {
      let named = number == named;
      format!(
        "ITEM {number} | OWN: {} | ALONE: {} | ASKS: {}",
        if named { "yes" } else { "no" },
        if named { "yes" } else { "no" },
        if named { "2" } else { "0" }
      )
    })
    .collect::<Vec<_>>()
    .join("\n")
}

#[tokio::test]
async fn an_item_named_as_a_line_of_work_is_held_twice_then_stored_on_the_third_submission() {
  let home = Home::new();
  let sid = home.manager("split-held", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  let list = ["Build the parser", "Land the list", "Ship the release"];
  let text = json!({"remaining": list}).to_string();
  let hold = format!("Yes.\nOWNERSHIP: none\n{}", split_lines(list.len(), 2));
  let judged: Vec<String> = list.iter().map(|item| item.to_string()).collect();

  for _ in 0..2 {
    let unread = unread_waiting(&home.features, &sid, &text).await.expect("the query answers");
    assert_eq!(unread["remaining"], json!(list), "the submission reads the list");
    record_remaining_check(&home.features, &sid, &read_text_of(&unread), "synthetic-haiku", &hold)
      .await
      .expect("the held read records");
    let lines = remaining_rounds::hold_lines(
      &remaining_rounds::findings(&hold, &judged, &sid).expect("the answer parses"),
    );
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("item 2 \"Land the list\""), "{lines:?}");
    assert!(lines[0].contains("prompts/task_manager.md"), "{lines:?}");
    assert!(lines[0].contains("manager child"), "{lines:?}");
  }

  let unread =
    unread_waiting(&home.features, &sid, &text).await.expect("the third submission answers");
  assert!(unread.get("remaining").is_none(), "the third submission reads nothing: {unread}");
  set_status(&home.features, &sid, &text).await.expect("the third submission stores the list");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
  let findings: Vec<Value> =
    remaining_checks(&home, &sid).iter().map(|check| check["findings"].clone()).collect();
  assert_eq!(findings.len(), 2, "both held reads keep their findings: {findings:?}");
  assert!(
    findings.iter().all(|findings| findings.as_array().is_some_and(|items| {
      items.iter().any(|item| item.as_str().is_some_and(|text| text.contains("item 2")))
    })),
    "{findings:?}"
  );
}

#[tokio::test]
async fn ownership_and_split_findings_share_one_round_count() {
  let home = Home::new();
  let sid = home.manager("shared-rounds", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  let list = ["Hand the review to the parent", "Land the list", "Ship the release"];
  let text = json!({"remaining": list}).to_string();
  let ownership = format!(
    "No.\nOWNERSHIP: item 1: the next step belongs to the parent session.\n{}",
    split_lines(list.len(), 0)
  );
  let split = format!("Yes.\nOWNERSHIP: none\n{}", split_lines(list.len(), 2));

  for hold in [&ownership, &split] {
    let unread = unread_waiting(&home.features, &sid, &text).await.expect("the query answers");
    assert_eq!(unread["remaining"], json!(list), "each held submission reads the list");
    record_remaining_check(&home.features, &sid, &read_text_of(&unread), "synthetic-haiku", hold)
      .await
      .expect("the held read records");
  }

  let unread =
    unread_waiting(&home.features, &sid, &text).await.expect("the third submission answers");
  assert!(unread.get("remaining").is_none(), "the third submission reads nothing: {unread}");
  set_status(&home.features, &sid, &text).await.expect("the third submission stores the list");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
}

#[tokio::test]
async fn an_item_that_waits_on_ci_with_this_session_acting_next_stores() {
  let home = Home::new();
  let sid = home.manager("ci-wait", None).await;
  let list = ["Wait for the landing's CI run, then read the trial back"];
  let text = json!({"remaining": list}).to_string();
  let unread = unread_waiting(&home.features, &sid, &text).await.expect("the query answers");
  record_remaining_check(
    &home.features,
    &sid,
    &read_text_of(&unread),
    "synthetic-haiku",
    PASSING_READ,
  )
  .await
  .expect("the read records");

  set_status(&home.features, &sid, &text)
    .await
    .expect("an item whose next step is this session's stores");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
}

#[tokio::test]
async fn the_last_item_that_waits_on_the_users_review_stores() {
  let home = Home::new();
  let sid = home.manager("user-review", None).await;
  let list = ["Land the list", "Review the delivered landing with the user"];
  pass_read(&home, &sid, &list, Some(&[])).await;

  set_status(&home.features, &sid, &json!({"remaining": list}).to_string())
    .await
    .expect("the last item stores");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
}

#[tokio::test]
async fn a_remaining_item_of_401_characters_is_refused_before_any_read() {
  let home = Home::new();
  let sid = home.manager("long-item", None).await;
  let text = json!({"remaining": ["Land the list", "x".repeat(401)]}).to_string();

  let refusal = detail(
    unread_waiting(&home.features, &sid, &text).await.expect_err("the length check refuses"),
  );
  assert!(refusal.contains("Remaining item 2 has 401 characters; the limit is 400"), "{refusal}");
  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set refuses too"));
  assert!(refusal.contains("Remaining item 2 has 401 characters"), "{refusal}");
  assert!(remaining_checks(&home, &sid).is_empty(), "no read runs before the refusal");
}

#[tokio::test]
async fn a_later_set_in_the_turn_that_keeps_a_list_stored_this_turn_needs_no_second_read() {
  let home = Home::new();
  let sid = home.manager("stored-this-turn", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  let list = ["Land the list", "Second"];
  let text = json!({"remaining": list}).to_string();
  let unread = unread_waiting(&home.features, &sid, &text).await.expect("the query answers");
  record_remaining_check(
    &home.features,
    &sid,
    &read_text_of(&unread),
    "synthetic-haiku",
    PASSING_READ,
  )
  .await
  .expect("the read records");
  set_status(&home.features, &sid, &text).await.expect("the read list stores");

  set_status(&home.features, &sid, &json!({"now": "Reading back"}).to_string())
    .await
    .expect("a set that leaves the stored list unchanged stores in the same turn");
  assert_eq!(
    remaining_checks(&home, &sid).len(),
    1,
    "the list stored this turn runs no second read"
  );
  assert_eq!(stored(&home, &sid).await["remaining"], json!(list));
}

#[tokio::test]
async fn a_mid_turn_input_re_arms_the_remaining_read() {
  let home = Home::new();
  let sid = home.manager("remaining-rearm", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  append_remaining_record(&home, &sid, &["Land the list"], None, "2026-01-01T00:00:11Z").await;
  set_status(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect("the read set stores");

  // A further input mid-turn re-arms the read: the recorded read of the first input no longer covers the turn.
  home.end_run(&sid, "run-1", "2026-01-01T00:00:15Z");
  home.launch_run(&sid, "run-2", &["u2"], "2026-01-01T00:00:20Z");
  home
    .append(
      &sid,
      json!({"type": "user", "id": "u2", "content": "A milestone landed", "timestamp": "2026-01-01T00:00:19Z"}),
    )
    .await;

  let unread = unread_waiting(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect("the unread query answers");
  assert_eq!(unread["remaining"], json!(["Land the list"]), "the new input re-arms the read");
  let error = set_status(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect_err("the set refuses until the turn's own read records");
  assert!(detail(error).contains("Remaining needs a cold read of this turn's record"));
}

#[tokio::test]
async fn confirm_records_no_remaining_read() {
  let home = Home::new();
  let sid = home.manager("remaining-confirm", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;

  let confirmed = confirm_status(&home.features, &sid).await.expect("the confirm records");

  assert_eq!(confirmed["remaining"], json!(["Land the list"]));
  assert!(remaining_checks(&home, &sid).is_empty(), "a confirm cold reads nothing");
  assert_eq!(
    home.events(&sid).iter().filter(|event| event["type"] == "web_status_confirmed").count(),
    1
  );
}

#[tokio::test]
async fn an_unchanged_remaining_without_an_input_keeps_the_exact_unread_shape() {
  let home = Home::new();
  let sid = home.manager("remaining-shape", None).await;
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": "Ship",
      "now": "Running",
      "remaining": ["Land the list"],
      "waiting": [],
      "updated_at": "2026-01-01T00:00:00Z",
    }),
  )
  .await;

  let unread = unread_waiting(&home.features, &sid, &json!({"now": "Running"}).to_string())
    .await
    .expect("the unread query answers");

  assert_eq!(
    unread,
    json!({"unread": []}),
    "no input turn and no change reads nothing and adds no fields"
  );
}

#[tokio::test]
async fn a_kept_item_and_the_remaining_list_refuse_together_and_store_after_one_round_of_records() {
  let home = Home::new();
  let sid = home.manager("remaining-settle", None).await;
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": "Ship",
      "now": "Running",
      "remaining": ["Land the list"],
      "waiting": [],
      "updated_at": "2026-01-01T00:00:00Z",
    }),
  )
  .await;
  let item = waiting_item(&home, "Decide the layout");
  record_ask(&home, &sid, &item, "The item is ready.\nKIND: takeoff\nCODES: none").await;
  set_status(&home.features, &sid, &json!({"waiting": [item.clone()]}).to_string())
    .await
    .expect("the item stores");
  home.launch_run(&sid, "run-1", &["u1"], "2026-01-01T00:00:10Z");
  home
    .append(&sid, json!({"type": "user", "id": "u1", "content": "What now?", "timestamp": "2026-01-01T00:00:09Z"}))
    .await;

  let unread =
    unread_waiting(&home.features, &sid, &json!({"waiting": [item.clone()]}).to_string())
      .await
      .expect("the unread query answers");
  assert!(unread["settle"].as_array().is_some_and(|settle| settle.len() == 1), "{unread}");
  assert_eq!(unread["remaining"], json!(["Land the list"]), "one answer carries both contexts");

  let error = set_status(&home.features, &sid, &json!({"waiting": [item.clone()]}).to_string())
    .await
    .expect_err("both gates refuse");
  let refusal = detail(error);
  assert!(refusal.contains("was kept, so it needs a cold read of this turn's record"), "{refusal}");
  assert!(refusal.contains("Remaining needs a cold read of this turn's record"), "{refusal}");

  append_settle_record(&home, &sid, &item, "2026-01-01T00:00:11Z").await;
  append_remaining_record(&home, &sid, &["Land the list"], None, "2026-01-01T00:00:12Z").await;
  // The agent removes the settled item and leaves Remaining as it stood: the recorded read stores the set without
  // a second probe.
  set_status(&home.features, &sid, &json!({"waiting": []}).to_string())
    .await
    .expect("the set stores");
  assert_eq!(stored(&home, &sid).await["waiting"], json!([]));
  assert_eq!(stored(&home, &sid).await["remaining"], json!(["Land the list"]));
  assert_eq!(remaining_checks(&home, &sid).len(), 1, "the retry runs no second remaining read");
}

/// One read submission of `list`: the unread query asks for the read, and the server records `answer`. Returns the
/// server's reply and the record it wrote.
async fn read_submission(
  home: &Home,
  session_id: &str,
  list: &[&str],
  answer: &str,
) -> (Value, Value) {
  let text = json!({"remaining": list}).to_string();
  let unread = unread_waiting(&home.features, session_id, &text).await.expect("the query answers");
  assert_eq!(unread["remaining"], json!(list), "the submission reads the list");
  let reply = record_remaining_check(
    &home.features,
    session_id,
    &read_text_of(&unread),
    "synthetic-haiku",
    answer,
  )
  .await
  .expect("the read records");
  (reply, remaining_checks(home, session_id).pop().expect("the read's record"))
}

/// A read answer whose ownership lines fail item `number`.
fn fails_item(number: usize) -> String {
  format!("No.\nOWNERSHIP: item {number}: the parent session takes the next step.")
}

#[tokio::test]
async fn an_item_that_passed_is_not_held_after_another_item_is_revised() {
  let home = Home::new();
  let sid = home.manager("incident", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  let first = ["One", "Two", "Three", "Four", "Five"];
  let revised = ["One", "Two", "Three, revised", "Four", "Five"];

  let (reply, record) = read_submission(&home, &sid, &first, &fails_item(3)).await;
  assert_eq!(record["passed"], json!(["One", "Two", "Four", "Five"]));
  assert_eq!(
    reply["holds"][0],
    json!("FAIL Remaining: item 3: the parent session takes the next step.")
  );

  let (reply, record) = read_submission(&home, &sid, &revised, &fails_item(4)).await;
  assert_eq!(record["findings"], json!([]), "item 4 passed in the first read");
  assert_eq!(record["passed"], json!(revised));
  assert_eq!(reply["holds"], json!([]));

  set_status(&home.features, &sid, &json!({"remaining": revised}).to_string())
    .await
    .expect("the second submission stores");
  assert_eq!(stored(&home, &sid).await["remaining"], json!(revised));
}

#[tokio::test]
async fn two_held_reads_of_revised_lists_end_at_a_store_and_count_again_after_it() {
  let home = Home::new();
  let sid = home.manager("revised-rounds", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;

  for item in ["First wording", "Second wording"] {
    let (_, record) = read_submission(&home, &sid, &[item], &fails_item(1)).await;
    assert_eq!(record["findings"].as_array().map(Vec::len), Some(1), "{item} is held");
  }
  let third = json!({"remaining": ["Third wording"]}).to_string();
  let unread = unread_waiting(&home.features, &sid, &third).await.expect("the query answers");
  assert!(unread.get("remaining").is_none(), "the third submission reads nothing: {unread}");
  set_status(&home.features, &sid, &third).await.expect("the third submission stores");

  let (_, record) = read_submission(&home, &sid, &["A new item"], &fails_item(1)).await;
  assert_eq!(record["findings"].as_array().map(Vec::len), Some(1), "the new list is read and held");
  set_status(&home.features, &sid, &json!({"remaining": ["A new item"]}).to_string())
    .await
    .expect_err("a held list does not store");
}

#[tokio::test]
async fn a_new_input_ends_an_items_pass() {
  let home = Home::new();
  let sid = home.manager("new-input", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  read_submission(&home, &sid, &["Kept", "Other"], &fails_item(2)).await;
  let (reply, _) = read_submission(&home, &sid, &["Other", "Kept"], &fails_item(2)).await;
  assert_eq!(reply["holds"], json!([]), "the pass holds at another position before a new input");

  home.end_run(&sid, "run-1", "2098-01-01T00:00:00Z");
  home.launch_run(&sid, "run-2", &["u2"], "2099-01-01T00:00:00Z");
  home
    .append(
      &sid,
      json!({"type": "user", "id": "u2", "content": "Parent takes it", "timestamp": "2099-01-01T00:00:00Z"}),
    )
    .await;

  let (reply, record) = read_submission(&home, &sid, &["Kept"], &fails_item(1)).await;
  assert_eq!(record["findings"].as_array().map(Vec::len), Some(1));
  assert_eq!(record["passed"], json!([]));
  assert!(
    reply["holds"][0].as_str().is_some_and(|line| line.starts_with("FAIL Remaining: item 1")),
    "{reply}"
  );
}

#[tokio::test]
async fn a_record_without_passed_gives_no_pass() {
  let home = Home::new();
  let sid = home.manager("old-record", None).await;
  a_manager_with_remaining_and_an_input(&home, &sid, "run-1").await;
  append_remaining_record(&home, &sid, &["Land the list"], None, "2026-01-01T00:00:11Z").await;

  let (reply, record) =
    read_submission(&home, &sid, &["Land the list", "Second"], &fails_item(1)).await;
  assert_eq!(record["findings"].as_array().map(Vec::len), Some(1));
  assert!(
    reply["holds"][0].as_str().is_some_and(|line| line.starts_with("FAIL Remaining: item 1")),
    "{reply}"
  );
}

/// A set checks the stored status before the control lock. A status stored in between is what the set merges onto.
#[tokio::test]
#[ignore = "integration"]
async fn a_set_merges_onto_a_status_stored_while_it_waited_for_the_control_lock() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  set_status(&home.features, &sid, r#"{"goal": "Ship the panel"}"#).await.unwrap();

  let guard = home.features.store.control_lock().await;
  let features = Arc::clone(&home.features);
  let session = sid.clone();
  let set = tokio::spawn(async move { set_status(&features, &session, VALID_SET).await });
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert!(!set.is_finished(), "the set waits for the control lock");
  let mut status = stored(&home, &sid).await;
  status["goal"] = json!("Ship the drawer");
  let values = Map::from_iter([(STATUS_FIELD.to_string(), status)]);
  home.features.store.update_task_slot_fields_locked(&guard, &sid, OWNER, values).await.unwrap();
  guard.release().await.unwrap();
  set.await.unwrap().unwrap();

  assert_eq!(stored(&home, &sid).await["goal"], "Ship the drawer");
}

// -------------------------------------------------------------------------
// the checks run before the control lock
// -------------------------------------------------------------------------

/// Whether the control lock was held at each run of the session's status checks.
fn check_runs(session_id: &str) -> Vec<bool> {
  let checks = prepared::CHECKS.lock().unwrap();
  checks.iter().filter(|(id, _)| id == session_id).map(|(_, locked)| *locked).collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_waiting_set_over_a_large_cold_log_runs_no_check_under_the_control_lock() {
  let home = Home::new();
  let sid = home.manager("large-log", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;
  let line = json!({"type": "assistant", "id": "bulk", "message": {"content": "x".repeat(400)}});
  let mut log = OpenOptions::new()
    .append(true)
    .open(home.features.store.chat_events_path(&sid))
    .expect("the log opens");
  Write::write_all(&mut log, format!("{line}\n").repeat(100_000).as_bytes())
    .expect("the log grows");
  home.features.store.clear_chat_events_cache(&sid);
  // Each read of the log during the set: whether the control lock was held then.
  let reads = Arc::new(Mutex::new(Vec::new()));
  charliebot_core::read_tally::watch(home.features.store.chat_events_path(&sid), {
    let (store, reads) = (Arc::downgrade(&home.features.store), Arc::clone(&reads));
    move || {
      reads
        .lock()
        .unwrap()
        .extend(store.upgrade().map(|store| store.control_lock_holder().is_some()))
    }
  });
  let before = check_runs(&sid).len();

  let patch = json!({"waiting": [waiting_item(&home, "Pick a layout")]}).to_string();
  set_status(&home.features, &sid, &patch).await.expect("the set stores");

  assert_eq!(check_runs(&sid)[before..], [false]);
  // Nothing is appended between the checks and the lock here, so the hold has nothing of the log to read.
  let reads = reads.lock().unwrap();
  assert!(!reads.is_empty(), "the watch saw no read of the log");
  let locked = reads.iter().filter(|locked| **locked).count();
  assert_eq!(locked, 0, "reads of the log under the control lock, of {}", reads.len());
}

/// The sets of the session whose checks stood off the control lock.
fn judged(session_id: &str) -> usize {
  prepared::JUDGED.lock().unwrap().iter().filter(|id| *id == session_id).count()
}

/// What lands between a set's checks and its take of the control lock.
#[derive(Clone, Copy, Debug)]
enum Between {
  Input,
  SecondSet,
  OwnOutput,
}

#[tokio::test]
#[ignore = "integration"]
async fn what_lands_between_the_checks_and_the_lock_decides_the_set() {
  for between in [Between::Input, Between::SecondSet, Between::OwnOutput] {
    let home = Home::new();
    let sid = home.manager(&format!("between-{between:?}"), None).await;
    let item = waiting_item(&home, "Decide the layout");
    store_one_item(&home, &sid, &item).await;
    append_settle_record(&home, &sid, &item, "2026-01-01T00:00:05Z").await;
    let (before, events) = (check_runs(&sid).len(), status_events(&home, &sid).len());
    let judged_before = judged(&sid);

    // Another writer's task: the guard's holder here must not also wait for an append's fsync.
    let append = async |event: Value| {
      let (features, sid) = (Arc::clone(&home.features), sid.clone());
      tokio::spawn(async move { features.store.append_chat_event(&sid, event).await.unwrap() })
        .await
        .unwrap();
    };
    let guard = home.features.store.control_lock().await;
    let patch = json!({"waiting": [item]}).to_string();
    let set = tokio::spawn({
      let (features, sid) = (Arc::clone(&home.features), sid.clone());
      async move { set_status(&features, &sid, &patch).await }
    });
    // The set has judged the log off the lock, so each change below lands where only the check under it sees it.
    while judged(&sid) == judged_before {
      assert!(!set.is_finished(), "{between:?}: the set ended with no check");
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    match between {
      // The input makes the settle record stale, so the kept item needs a new cold read.
      Between::Input => {
        home.launch_run(&sid, "run-1", &["u1"], "2026-01-01T00:00:10Z");
        append(json!({"type": "user", "id": "u1", "content": "What now?", "timestamp": "2026-01-01T00:00:09Z"}))
          .await;
      }
      Between::SecondSet => {
        let mut status = stored(&home, &sid).await;
        status["goal"] = json!("Ship the drawer");
        let values = Map::from_iter([(STATUS_FIELD.to_string(), status)]);
        let store = &home.features.store;
        store.update_task_slot_fields_locked(&guard, &sid, OWNER, values).await.unwrap();
      }
      Between::OwnOutput => {
        append(json!({"type": "assistant", "message": {"content": "working"}})).await;
      }
    }
    guard.release().await.unwrap();
    let answer = set.await.unwrap();

    let runs = check_runs(&sid)[before..].to_vec();
    assert!(runs.iter().all(|locked| !locked), "{between:?} {runs:?}");
    match between {
      Between::Input => {
        let detail = detail(answer.expect_err("the input is seen"));
        assert!(detail.contains("was kept"), "{detail}");
        assert_eq!(status_events(&home, &sid).len(), events, "nothing is stored");
      }
      Between::SecondSet => {
        assert_eq!(answer.expect("the set stores")["goal"], "Ship the drawer");
        assert_eq!(runs.len(), 2, "the second set is seen");
      }
      Between::OwnOutput => {
        answer.expect("the set stores");
        assert_eq!(runs.len(), 1, "the turn's own output starts no second round");
      }
    }
  }
}

// -------------------------------------------------------------------------
// the control lock and the session's event lock
// -------------------------------------------------------------------------

/// The writes that append an event under the control lock.
#[derive(Clone, Copy, Debug)]
enum LockedWrite {
  GoalSet,
  Reply,
  Seed,
}

const LOCKED_WRITES: [LockedWrite; 3] =
  [LockedWrite::GoalSet, LockedWrite::Reply, LockedWrite::Seed];

impl LockedWrite {
  fn event_type(self) -> &'static str {
    match self {
      Self::Reply => "web_reply",
      Self::GoalSet | Self::Seed => WEB_STATUS,
    }
  }

  /// A manager session with a live aggregator, as an open page leaves it.
  async fn session(self, home: &Home) -> String {
    let task = TaskSpec { goal: "## Goal\n\nShip the panel.".to_string(), ..TaskSpec::default() };
    let request = CreateTask {
      request_id: format!("locked-{self:?}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: Some(task),
      name: Some(format!("{self:?}")),
      backend: None,
      group: None,
      session_id: None,
    };
    let store = &home.features.store;
    let sid = store.create_task(request, TaskCaller::Operator, Map::new()).await.unwrap().id;
    home.append(&sid, json!({"type": "user", "content": "Start."})).await;
    home.features.store.prime_aggregator(&sid).await.unwrap();
    sid
  }

  fn start(self, home: &Home, sid: &str) -> JoinHandle<Result<(), String>> {
    let (features, sid) = (Arc::clone(&home.features), sid.to_string());
    let store = Arc::clone(&features.store);
    tokio::spawn(async move {
      match self {
        Self::GoalSet => set_status(&features, &sid, r#"{"goal": "Ship the drawer"}"#)
          .await
          .map(drop)
          .map_err(|error| format!("{error:?}")),
        Self::Reply => crate::reply_post::post_web_reply(&features, &sid, "Done.", None)
          .await
          .map(drop)
          .map_err(|error| format!("{error:?}")),
        Self::Seed => {
          let meta = store.get_session(&sid).await.unwrap().unwrap();
          crate::status::seed::seed_goal(&features, &meta)
            .await
            .map_err(|error| format!("{error:#}"))
        }
      }
    })
  }

  fn logged(self, home: &Home, sid: &str) -> Vec<Value> {
    let events = home.features.store.load_all_facts(sid).unwrap();
    events.iter().map(ChatEvent::to_value).filter(|e| e["type"] == self.event_type()).collect()
  }
}

/// Wait until `done` holds. The deadline only ends a test whose code never gets there.
async fn until(what: &str, done: impl Fn() -> bool) {
  tokio::time::timeout(Duration::from_secs(20), async {
    while !done() {
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
  })
  .await
  .unwrap_or_else(|_| panic!("never: {what}"));
}

/// Wait until the write has appended its event and given the control lock up.
async fn appended_and_unlocked(home: &Home, sid: &str, write: LockedWrite) {
  until(&format!("{write:?} appends and frees the control lock"), || {
    !write.logged(home, sid).is_empty() && home.features.store.control_lock_holder().is_none()
  })
  .await;
}

/// Who holds the session's event lock while the write runs.
#[derive(Clone, Copy, Debug)]
enum EventLockHolder {
  /// An ordinary append that waits for its fsync.
  Fsync,
  PageLoad,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_write_frees_the_control_lock_while_another_task_holds_the_event_lock() {
  for holder in [EventLockHolder::Fsync, EventLockHolder::PageLoad] {
    for write in LOCKED_WRITES {
      let home = Home::new();
      let sid = write.session(&home).await;
      let store = Arc::clone(&home.features.store);
      let (finish_load, load_finished) = tokio::sync::oneshot::channel::<()>();
      let (hold, other) = match holder {
        EventLockHolder::Fsync => {
          let hold = write_faults::hold_append_syncs(&store, &store.chat_events_path(&sid));
          let other = tokio::spawn({
            let (store, sid) = (Arc::clone(&store), sid.clone());
            async move {
              let event = json!({"type": "assistant", "content": "working"});
              store.persist_and_broadcast(&sid, event).await.unwrap();
            }
          });
          until("the append waits for its fsync", || hold.reached()).await;
          (Some(hold), other)
        }
        EventLockHolder::PageLoad => {
          let (started, loading) = tokio::sync::oneshot::channel();
          let other = tokio::spawn({
            let (store, sid) = (Arc::clone(&store), sid.clone());
            async move {
              store
                .subscribe_session_before_load(&sid, || async move {
                  started.send(()).unwrap();
                  load_finished.await.unwrap();
                })
                .await;
            }
          });
          loading.await.unwrap();
          (None, other)
        }
      };

      let running = write.start(&home, &sid);
      appended_and_unlocked(&home, &sid, write).await;

      drop(hold);
      let _ = finish_load.send(());
      other.await.unwrap();
      running.await.unwrap().unwrap_or_else(|error| panic!("{write:?}, {holder:?}: {error}"));
    }
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_subscriber_between_the_append_and_the_announce_gets_the_event_once() {
  for write in LOCKED_WRITES {
    let home = Home::new();
    let sid = write.session(&home).await;
    let store = Arc::clone(&home.features.store);
    let hold = write_faults::hold_append_syncs(&store, &store.chat_events_path(&sid));
    let running = write.start(&home, &sid);
    appended_and_unlocked(&home, &sid, write).await;
    let id = write.logged(&home, &sid)[0]["id"].as_str().unwrap().to_string();

    let (mut page, loaded) =
      store.subscribe_session_before_load(&sid, || async { write.logged(&home, &sid).len() }).await;
    assert_eq!(loaded, 1, "{write:?}: the page's load holds the event once");
    assert!(!running.is_finished(), "{write:?}: the caller waits for the fsync");
    drop(hold);
    running.await.unwrap().unwrap();

    let frames = drain(&mut page).await;
    let carries = frames.iter().filter(|frame| frame.to_string().contains(&id)).count();
    assert!(carries > 0, "{write:?}: the announce reaches the page: {frames:?}");
    // The page keys its message list by id, so every message frame of the event names the same message.
    let messages = frames
      .iter()
      .filter_map(|frame| frame["message"]["id"].as_str())
      .filter(|message| *message != id)
      .count();
    assert_eq!(messages, 0, "{write:?}: {frames:?}");
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_write_whose_fsync_fails_answers_an_error_and_announces_nothing() {
  for write in LOCKED_WRITES {
    let home = Home::new();
    let sid = write.session(&home).await;
    let store = Arc::clone(&home.features.store);
    let mut page = home.subscribe(&sid);
    let path = store.chat_events_path(&sid);
    let _fault = write_faults::inject_append_sync_fault(&store, &path, 1, 5 /* EIO */);

    assert!(write.start(&home, &sid).await.unwrap().is_err(), "{write:?}");
    let frames = drain(&mut page).await;
    assert!(frames.is_empty(), "{write:?}: {frames:?}");
  }
}
