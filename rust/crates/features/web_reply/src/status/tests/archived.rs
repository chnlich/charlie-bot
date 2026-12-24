//! The archived line of `web status show`, from close and reopen facts in the session log to the printed text.

use charliebot_core::event_types::{TASK_REOPENED, WEB_STATUS};
use charliebot_store::control_events::{ACTOR_USER, archived_close_event, build_control_event};
use serde_json::{Value, json};

use super::super::{read_status, set_status};
use crate::cli::render_status;
use crate::test_support::Home;

/// Append one lifecycle fact with a fixed timestamp.
async fn append_fact(home: &Home, session_id: &str, mut event: Value, at: &str) {
  event["timestamp"] = json!(at);
  let guard = home.features.store.control_lock().await;
  home
    .features
    .store
    .append_control_fact(&guard, session_id, event)
    .await
    .expect("the lifecycle fact appends");
  drop(guard);
  home.features.store.invalidate_tree_index();
}

async fn close(home: &Home, session_id: &str, request: &str, actor: &str, at: &str) {
  let event = archived_close_event(session_id, request, "done", None, None, None, actor, &[], &[]);
  append_fact(home, session_id, event, at).await;
}

async fn reopen(home: &Home, session_id: &str, at: &str) {
  let event = build_control_event(TASK_REOPENED, ACTOR_USER, session_id, None, None, []);
  append_fact(home, session_id, event, at).await;
}

async fn shown(home: &Home, session_id: &str) -> String {
  let body = read_status(&home.features, session_id).await.expect("the status reads");
  render_status(&body).expect("the status renders")
}

#[tokio::test]
async fn a_closed_session_shows_the_close_in_force_and_a_reopened_one_shows_nothing_new() {
  let home = Home::status_only();
  let root = home.manager("root", None).await;
  set_status(&home.features, &root, r#"{"now": "Running"}"#).await.expect("the status sets");
  assert!(home.events(&root).iter().any(|event| event["type"] == WEB_STATUS));
  let open = shown(&home, &root).await;
  assert!(open.starts_with("Goal: "), "{open}");

  close(&home, &root, "first", ACTOR_USER, "2026-11-02T03:10:00+00:00").await;
  assert_eq!(
    shown(&home, &root).await,
    format!(
      "Archived 2026-11-02T03:10:00Z by user. The status below is the last one stored.\n{open}"
    )
  );

  reopen(&home, &root, "2026-11-03T00:00:00+00:00").await;
  assert_eq!(shown(&home, &root).await, open);

  close(&home, &root, "second", "agent", "2026-11-04T05:06:07+00:00").await;
  assert_eq!(
    shown(&home, &root).await,
    format!(
      "Archived 2026-11-04T05:06:07Z by agent. The status below is the last one stored.\n{open}"
    )
  );
}

#[tokio::test]
async fn an_archived_ancestor_is_named_above_an_unstored_status() {
  let home = Home::status_only();
  let root = home.manager("root", None).await;
  let middle = home.child(&root, "middle").await;
  let leaf = home.child(&middle, "leaf").await;

  close(&home, &root, "only", ACTOR_USER, "2026-11-02T03:10:00+00:00").await;

  assert_eq!(
    shown(&home, &leaf).await,
    format!(
      "Archived with ancestor root ({root}), closed 2026-11-02T03:10:00Z by user. The status below is the last one \
       stored.\nNo status yet"
    )
  );
}

#[tokio::test]
async fn an_archived_line_holds_only_what_the_records_hold() {
  let home = Home::status_only();
  let marked = home.manager("marked", None).await;
  home.features.store.archive_session(&marked).await.expect("the session archives");
  assert_eq!(
    shown(&home, &marked).await,
    "Archived. The status below is the last one stored.\nNo status yet"
  );

  let unsigned = home.manager("unsigned", None).await;
  let mut event =
    archived_close_event(&unsigned, "only", "done", None, None, None, ACTOR_USER, &[], &[]);
  event.as_object_mut().expect("the fact is an object").remove("actor");
  append_fact(&home, &unsigned, event, "2026-11-02T03:10:00+00:00").await;
  assert_eq!(
    shown(&home, &unsigned).await,
    "Archived 2026-11-02T03:10:00Z. The status below is the last one stored.\nNo status yet"
  );
}
