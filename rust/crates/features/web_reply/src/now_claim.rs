//! The report-source check of `status set`: a changed Now that the cold read quotes as a claim that a child session
//! will report needs a source for that report under this session.
//!
//! A source is an open, unarchived worker child of this session, in any run state, or a Pending trigger of this
//! session. The check reads the session tree and the Pending triggers through the session routes and keeps no state.
//! A read that fails stops the command with an error.

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::LIMIT;
use charliebot_cli_common::{json_out, route};
use charliebot_core::paging;
use charliebot_session_api::api as session_routes;
use charliebot_store::metadata::TaskProfile;
use serde::Deserialize;
use serde_json::{Value, json};

/// The task state of a child whose task is still open.
const OPEN: &str = "open";
/// The page size of each tree read: the server's default page.
const TREE_PAGE_LIMIT: &str = "100";

/// The fields of a tree row that the source test reads.
#[derive(Deserialize)]
struct TreeRow {
  task_state: String,
  archived: bool,
  profile: String,
}

/// One page of the session tree and the cursor of the page after it.
#[derive(Deserialize)]
struct TreePage {
  items: Vec<Value>,
  next_cursor: Option<String>,
}

/// Checks the report claims of a changed Now. Returns true when the Now quotes no claim or this session has a source.
/// Otherwise it prints one FAIL line per claim and the session tree with archived rows included, and returns false.
pub fn check_claims(session_id: &str, claims: &[String]) -> Result<bool, CliExit> {
  if claims.is_empty() || has_report_source(session_id)? {
    return Ok(true);
  }
  for claim in claims {
    let claim = claim.lines().collect::<Vec<_>>().join(" ");
    println!(
      "FAIL Now: {claim} — fails the test \"says a child session of this session is in progress and will report\"; \
       this session has no open, unarchived worker and no pending trigger."
    );
  }
  println!("Session tree (archived rows included):");
  print!("{}", json_out::render(&session_tree(session_id)?, None));
  Ok(false)
}

/// Whether this session has a source: an open, unarchived worker child, or a Pending trigger. The tree is read
/// first, and the triggers only when the tree holds no source.
fn has_report_source(session_id: &str) -> Result<bool, CliExit> {
  let mut cursor = None;
  loop {
    let page = tree_page(session_id, false, cursor.as_deref())?;
    for row in &page.items {
      if is_report_source_row(row)? {
        return Ok(true);
      }
    }
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => break,
    }
  }
  Ok(pending_trigger_count(session_id)? > 0)
}

/// Whether one tree row is a source: its task is open, it is not archived and it is a worker.
fn is_report_source_row(row: &Value) -> Result<bool, CliExit> {
  let row = TreeRow::deserialize(row)
    .map_err(|error| CliExit::error(format!("a session tree row does not carry the source fields: {error}")))?;
  Ok(row.task_state == OPEN && !row.archived && row.profile == TaskProfile::Worker.as_str())
}

/// Every page of this session's child rows, archived rows included, in one tree value.
fn session_tree(session_id: &str) -> Result<Value, CliExit> {
  let mut items = Vec::new();
  let mut cursor = None;
  loop {
    let page = tree_page(session_id, true, cursor.as_deref())?;
    items.extend(page.items);
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => return Ok(json!({"items": items, (paging::NEXT_CURSOR): null})),
    }
  }
}

/// One page of this session's child rows from `GET /api/sessions/tree`.
fn tree_page(session_id: &str, include_archived: bool, cursor: Option<&str>) -> Result<TreePage, CliExit> {
  let mut params = vec![
    (session_routes::SESSION_TREE_PARENT_ID_QUERY.to_string(), session_id.to_string()),
    (LIMIT.to_string(), TREE_PAGE_LIMIT.to_string()),
  ];
  if include_archived {
    params.push((session_routes::SESSION_TREE_INCLUDE_ARCHIVED_QUERY.to_string(), "true".to_string()));
  }
  if let Some(cursor) = cursor {
    params.push((session_routes::SESSION_TREE_CURSOR_QUERY.to_string(), cursor.to_string()));
  }
  let result = client::get(session_routes::SESSION_TREE_PATH, Some(params))?;
  serde_json::from_value(result).map_err(|error| CliExit::error(format!("the session tree is not a page: {error}")))
}

/// The number of this session's Pending triggers from `GET /api/sessions/{id}/pending-triggers`.
fn pending_trigger_count(session_id: &str) -> Result<usize, CliExit> {
  let path = route::fill(session_routes::SESSION_PENDING_TRIGGERS_PATH, &[session_id]);
  let result = client::get(&path, None)?;
  let triggers = result.as_array().ok_or_else(|| CliExit::error("the pending triggers are not a list"))?;
  Ok(triggers.len())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::sync::Arc;

  use axum::body::Body;
  use charliebot_core::event_types::TASK_CLOSED;
  use charliebot_store::metadata::UtcDateTime;
  use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus, WatchTarget};
  use http::{Request, StatusCode};
  use serde_json::json;
  use tower::ServiceExt;

  use super::*;
  use crate::test_support::Home;

  /// A home whose startup state holds the trigger manager, as the server's does.
  fn new_home() -> Home {
    let home = Home::new();
    home
      .features
      .startup
      .insert(Arc::new(charliebot_triggers::triggers::TriggerManager::new(Arc::clone(&home.features))))
      .expect("the trigger manager registers");
    home
  }

  /// Closes the task of `session_id` through the event the close route writes.
  async fn close_task(home: &Home, session_id: &str) {
    home.append(session_id, json!({"type": TASK_CLOSED, "outcome": "completed"})).await;
  }

  /// Records a run of `session_id` whose process is this test's own, so the run reads as running.
  fn running_run(home: &Home, session_id: &str) {
    let process = charliebot_core::proc_identity::read_pid_stat(std::process::id()).expect("the test process exists");
    let run_path = home.features.store.run_metadata_path(session_id, "run-live");
    fs::create_dir_all(run_path.parent().expect("the run directory")).expect("the run directory");
    let run = json!({
      "id": "run-live",
      "session_id": session_id,
      "kind": "work",
      "input_event_ids": [],
      "started_at": UtcDateTime::now().to_str(),
      "pid": std::process::id(),
      "pid_start": process.pid_start,
    });
    fs::write(run_path, run.to_string()).expect("the run record");
  }

  /// Writes one Pending trigger for `session_id`, as the trigger tool writes it.
  fn add_pending_trigger(home: &Home, session_id: &str, trigger_id: &str, watch_targets: Vec<WatchTarget>) {
    let directory = home.features.store.session_dir(session_id).join("triggers");
    fs::create_dir_all(&directory).expect("the triggers directory");
    let record = PendingTrigger {
      id: trigger_id.to_string(),
      session_id: session_id.to_string(),
      fire_at: UtcDateTime::now(),
      message: "wake".to_string(),
      created_at: UtcDateTime::now(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets,
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    fs::write(
      directory.join(format!("{trigger_id}.json")),
      serde_json::to_string(&record).expect("the trigger serializes"),
    )
    .expect("the trigger record");
  }

  /// The body of one GET of the session routes, which `Home::send` does not serve.
  async fn session_api_get(home: &Home, uri: &str) -> Value {
    let request = Request::builder().uri(uri).body(Body::empty()).expect("the request builds");
    let response =
      charliebot_session_api::routes(&home.features).oneshot(request).await.expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    serde_json::from_slice(&bytes).expect("the body is JSON")
  }

  /// The rows of one tree page of `parent`, as the session routes answer them.
  async fn tree_rows(home: &Home, parent: &str, include_archived: bool) -> Vec<Value> {
    let uri = format!("/api/sessions/tree?parent_id={parent}&limit=100&include_archived={include_archived}");
    session_api_get(home, &uri).await["items"].as_array().expect("the page lists items").clone()
  }

  /// The Pending triggers of `session_id`, as the session routes answer them.
  async fn pending_triggers(home: &Home, session_id: &str) -> Vec<Value> {
    session_api_get(home, &format!("/api/sessions/{session_id}/pending-triggers"))
      .await
      .as_array()
      .expect("the pending triggers are a list")
      .clone()
  }

  /// Whether each tree row of `rows` is a source, by the check's own row test.
  fn sources(rows: &[Value]) -> Vec<bool> {
    rows.iter().map(|row| is_report_source_row(row).expect("the row carries the source fields")).collect()
  }

  #[tokio::test]
  async fn closed_workers_are_archived_and_no_source_even_when_all_completed() {
    let home = new_home();
    let root = home.manager("root", None).await;
    for name in ["first", "second", "third"] {
      let worker = home.worker(&root, name).await;
      close_task(&home, &worker).await;
    }

    assert!(tree_rows(&home, &root, false).await.is_empty(), "the default read hides archived rows");
    let archived = tree_rows(&home, &root, true).await;
    assert_eq!(archived.len(), 3, "the printed tree keeps every archived worker");
    assert_eq!(sources(&archived), [false, false, false]);
    assert!(pending_triggers(&home, &root).await.is_empty());
  }

  #[tokio::test]
  async fn an_open_worker_is_a_source_whether_it_runs_or_is_idle() {
    let home = new_home();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "idle").await;

    assert_eq!(sources(&tree_rows(&home, &root, false).await), [true], "an idle open worker is a source");
    running_run(&home, &worker);
    assert_eq!(sources(&tree_rows(&home, &root, false).await), [true], "a running open worker is a source");
  }

  #[tokio::test]
  async fn a_running_worker_under_a_closed_parent_is_archived_and_no_source() {
    let home = new_home();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    let worker = home.worker(&child, "worker").await;
    running_run(&home, &worker);
    close_task(&home, &root).await;

    let running_archived = tree_rows(&home, &child, false).await;
    assert_eq!(running_archived.len(), 1, "the default read keeps a running archived worker");
    assert_eq!(running_archived[0]["archived"], json!(true));
    assert_eq!(sources(&running_archived), [false], "an archived open worker is no source, though it runs");
  }

  #[tokio::test]
  async fn a_running_manager_child_is_no_source() {
    let home = new_home();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    running_run(&home, &child);

    assert_eq!(sources(&tree_rows(&home, &root, false).await), [false], "only a worker is a source");
  }

  #[tokio::test]
  async fn a_pending_delayed_trigger_of_the_session_is_a_source() {
    let home = new_home();
    let root = home.manager("root", None).await;
    assert!(pending_triggers(&home, &root).await.is_empty());

    add_pending_trigger(&home, &root, "trigger-one", Vec::new());
    let triggers = pending_triggers(&home, &root).await;
    assert_eq!(triggers.len(), 1, "the route lists the Pending delayed trigger");
    assert!(triggers[0]["watch_targets"].as_array().expect("watch targets are a list").is_empty());
  }

  #[tokio::test]
  async fn a_pending_watch_trigger_of_the_session_is_a_source() {
    let home = new_home();
    let root = home.manager("root", None).await;
    let target = WatchTarget::LocalPid { pid: 1, exit_file: None, log: None };

    add_pending_trigger(&home, &root, "trigger-watch", vec![target]);
    let triggers = pending_triggers(&home, &root).await;

    assert_eq!(triggers.len(), 1, "the route lists the Pending watch trigger");
    assert_eq!(triggers[0]["watch_targets"][0]["kind"], json!("local_pid"));
  }
}
