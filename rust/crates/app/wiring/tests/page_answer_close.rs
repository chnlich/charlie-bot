//! The composed server's page-answer close: a user message that picks every open question of an artifact page closes
//! each `takeoff` Waiting on you item of the receiving session that links the page. The tests register the packages in
//! the server's order and drive the chat message route, the status read and the sessions list over real page files.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use charliebot_core::event_types;
use charliebot_services::{FeatureContext, test_home};
use charliebot_store::control_events;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{Store, session_channel, waiting_item_id};
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{Instant, timeout};
use tower::ServiceExt;

mod support;
use support::fill_late;

struct Server {
  _home: TempDir,
  home: PathBuf,
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
}

impl Server {
  fn new() -> Server {
    let home = tempfile::tempdir().expect("a temporary home is available");
    let home_path = home.path().to_path_buf();
    // The status read composes hooks across the packages, so the test registers the server's whole list.
    let wired = charliebot_wiring::register_all().expect("the server's packages register");
    let features = test_home::features_over(home.path(), Arc::clone(&wired.hooks));
    fill_late(&features, &wired.late);
    let tasks = wired.late.tasks.get();
    let cfg = features.config.get().expect("the synthetic config loads");
    fs::create_dir_all(cfg.credentials_file().parent().expect("a credentials directory"))
      .expect("the credentials directory is created");
    fs::write(cfg.credentials_file(), "charliebot:\n  access_key: synthetic-access-key\n")
      .expect("the access key writes");
    Server { _home: home, home: home_path, features, tasks }
  }

  fn store(&self) -> &Store {
    &self.features.store
  }
}

/// A manager session with an open task state and the given stored `web_status` value, as the status set writes it.
fn add_session(server: &Server, session_id: &str, status: Option<Value>) {
  let mut meta = SessionMetadata::new(session_id, session_id, TaskProfile::Manager);
  if let Some(status) = status {
    meta.set_extra(event_types::WEB_STATUS, status);
  }
  let directory = server.store().session_dir(session_id);
  fs::create_dir_all(directory.join("data")).expect("the session data directory is created");
  fs::write(
    directory.join("metadata.json"),
    meta.to_json_string(&server.features.hooks.metadata_slots(), true),
  )
  .expect("the metadata writes");
  // A call for an existing session replaces its status and keeps its log, as a status post does.
  let log = directory.join("data").join("chat_events.jsonl");
  OpenOptions::new().append(true).create(true).open(log).expect("the log exists");
  server.store().invalidate_cache(session_id);
}

/// One stored Waiting on you item, with the fields the status record keeps.
fn waiting_item(text: &str, context: Option<&str>, link: Option<&str>, kind: &str) -> Value {
  json!({
    "text": text,
    "context": context,
    "link": link,
    "kind": kind,
  })
}

/// The stored status record that holds `items` as its Waiting on you list.
fn status_with(items: Vec<Value>) -> Value {
  json!({"waiting": items})
}

/// A real artifact page with one `div.fork` per `(number, resolved)` pair; each fork carries the `p.q`/`span.fn`
/// question markup the open-fork reader parses.
fn write_page(dir: &Path, name: &str, forks: &[(&str, bool)]) -> PathBuf {
  let mut body = String::from("<!DOCTYPE html><html><body>");
  for (number, resolved) in forks {
    let class = if *resolved { "fork resolved" } else { "fork" };
    body.push_str(&format!(
      "<div class=\"{class}\"><p class=\"q\"><span class=\"fn\">{number}</span> Question {number}? </p>\
       <p class=\"rec\">r</p><p class=\"trade\">t</p></div>"
    ));
  }
  body.push_str("</body></html>");
  let path = dir.join(name);
  fs::write(&path, body).expect("the page writes");
  path
}

/// Add one draft card per id to the page, each naming a draft of `session_id`.
fn add_cards(page: &Path, session_id: &str, draft_ids: &[&str]) {
  let cards: String = draft_ids
    .iter()
    .map(|id| format!("<a class=\"draft-card\" href=\"/?session={session_id}#draft-{id}\">m</a>"))
    .collect();
  let body = fs::read_to_string(page).expect("the page reads");
  fs::write(page, body.replace("</body>", &format!("{cards}</body>"))).expect("the page writes");
}

/// Append one draft event to the session log, with `extra` beside its type and draft id.
async fn draft_event(
  server: &Server,
  session_id: &str,
  event_type: &str,
  draft_id: &str,
  extra: Value,
) {
  let mut event = json!({"type": event_type, "draft_id": draft_id});
  event.as_object_mut().unwrap().extend(extra.as_object().expect("an object").clone());
  server.store().persist_and_broadcast(session_id, event).await.expect("the event stores");
}

/// The `/absolute_filepath/...` form a page's comment header and a status item link both carry.
fn file_link(path: &Path) -> String {
  format!("/absolute_filepath{}", path.display())
}

/// The message body the comment tray posts for `entries`: `(reference, answer)` pairs under the page's header.
fn answer_message(page: &Path, entries: &[(&str, &str)]) -> String {
  let mut content = format!("[Artifact comments · {}] ({})\n", file_link(page), entries.len());
  for (index, (reference, answer)) in entries.iter().enumerate() {
    content.push_str(&format!("\n{}. ▸ {}\n   ↳ {}", index + 1, reference, answer));
  }
  content
}

async fn send(app: &Router, request: Request<Body>) -> Response {
  app.clone().oneshot(request).await.expect("the router is infallible")
}

async fn response_json(response: Response) -> Value {
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  serde_json::from_slice(&bytes).expect("the body is JSON")
}

/// POST the chat message route with the operator's access key.
async fn post_message(app: &Router, session_id: &str, content: &str, request_id: &str) -> Response {
  let body = json!({"content": content, "request_id": request_id});
  send(
    app,
    Request::builder()
      .method(Method::POST)
      .uri(format!("/api/chat/{session_id}/message"))
      .header(header::AUTHORIZATION, "Bearer synthetic-access-key")
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(body.to_string()))
      .expect("the request builds"),
  )
  .await
}

/// GET the session's status read.
async fn get_status(app: &Router, session_id: &str) -> Value {
  let response = send(
    app,
    Request::builder()
      .method(Method::GET)
      .uri(format!("/api/internal/web/status?session_id={session_id}"))
      .body(Body::empty())
      .expect("the request builds"),
  )
  .await;
  assert_eq!(response.status(), StatusCode::OK, "the status read answers");
  response_json(response).await
}

/// The session's own Waiting on you items from the status read.
fn own_waiting(status: &Value) -> Vec<Value> {
  status["web_status"]["waiting"].as_array().cloned().unwrap_or_default()
}

/// Whether the status read marks the item `answered`.
fn item_answered(status: &Value, item_id: &str) -> bool {
  own_waiting(status)
    .iter()
    .any(|item| item["item_id"].as_str() == Some(item_id) && item["answered"] == json!(true))
}

/// The `has_waiting_items` flag of the session's row in the sessions list.
async fn sidebar_waiting(app: &Router, session_id: &str) -> bool {
  let response = send(
    app,
    Request::builder()
      .method(Method::GET)
      .uri("/api/sessions/")
      .body(Body::empty())
      .expect("the request builds"),
  )
  .await;
  assert_eq!(response.status(), StatusCode::OK, "the sessions list answers");
  let rows = response_json(response).await;
  let rows = rows.as_array().expect("the sessions list is a row array");
  rows
    .iter()
    .find(|row| row["id"].as_str() == Some(session_id))
    .and_then(|row| row["has_waiting_items"].as_bool())
    .expect("the session's row carries the waiting flag")
}

/// The item id the status read assigns to the stored item with `text`.
fn item_id_of(text: &str, context: Option<&str>, link: Option<&str>) -> String {
  waiting_item_id::item_id(text, context.unwrap_or(""), link.unwrap_or(""))
}

/// A session whose stored status links `page` through one `takeoff` item.
fn linked_session(server: &Server, session_id: &str, page: &Path, kind: &str) -> String {
  let link = file_link(page);
  let item = waiting_item("Pick a store", Some("the page asks"), Some(&link), kind);
  add_session(server, session_id, Some(status_with(vec![item])));
  item_id_of("Pick a store", Some("the page asks"), Some(&link))
}

#[tokio::test]
async fn a_complete_page_answer_closes_the_linked_takeoff_item() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  let item_id = linked_session(&server, "s-answer", &page, "takeoff");
  let app = support::router(&server.features);

  assert!(sidebar_waiting(&app, "s-answer").await, "the row starts with the waiting flag");
  let status = get_status(&app, "s-answer").await;
  assert!(!item_answered(&status, &item_id), "the item starts open");

  let content = answer_message(&page, &[("Q1", "Keep the old store")]);
  let response = post_message(&app, "s-answer", &content, "req-close-1").await;
  assert_eq!(response.status(), StatusCode::ACCEPTED, "the message is admitted");

  let status = get_status(&app, "s-answer").await;
  assert!(item_answered(&status, &item_id), "the first status read marks the item answered");
  assert!(!sidebar_waiting(&app, "s-answer").await, "the row's waiting flag drops");
}

#[tokio::test]
async fn a_partial_answer_a_comment_and_a_comment_on_the_last_question_close_nothing() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false), ("2", false), ("3", false)]);
  let item_id = linked_session(&server, "s-partial", &page, "takeoff");
  let app = support::router(&server.features);

  // Two of three questions picked.
  let partial = answer_message(&page, &[("Q1", "a"), ("Q2", "b")]);
  assert_eq!(
    post_message(&app, "s-partial", &partial, "req-p1").await.status(),
    StatusCode::ACCEPTED
  );
  // A comment anchored inside a question is no pick.
  let comment = answer_message(&page, &[("Q3 \"Question 3?\"", "just a note")]);
  assert_eq!(
    post_message(&app, "s-partial", &comment, "req-p2").await.status(),
    StatusCode::ACCEPTED
  );
  // Two picks plus a comment on the third question.
  let mixed =
    answer_message(&page, &[("Q1", "a"), ("Q2", "b"), ("Q3 \"Question 3?\"", "note on three")]);
  assert_eq!(
    post_message(&app, "s-partial", &mixed, "req-p3").await.status(),
    StatusCode::ACCEPTED
  );

  let status = get_status(&app, "s-partial").await;
  assert!(!item_answered(&status, &item_id), "a partial answer leaves the item open");
  assert!(sidebar_waiting(&app, "s-partial").await, "the waiting flag stays");
}

#[tokio::test]
async fn a_question_added_to_the_page_after_load_keeps_the_item_open() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false), ("2", false)]);
  let item_id = linked_session(&server, "s-grown", &page, "takeoff");
  let app = support::router(&server.features);

  // The page gains a third question on disk; the answer still picks only the two the user saw.
  write_page(&pages, "plan_v1.html", &[("1", false), ("2", false), ("3", false)]);
  let content = answer_message(&page, &[("Q1", "a"), ("Q2", "b")]);
  assert_eq!(
    post_message(&app, "s-grown", &content, "req-grown").await.status(),
    StatusCode::ACCEPTED
  );

  let status = get_status(&app, "s-grown").await;
  assert!(!item_answered(&status, &item_id), "the new open question keeps the item open");
}

#[tokio::test]
async fn two_takeoff_items_on_one_page_both_close_and_a_review_item_stays_open() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  let link = file_link(&page);
  let takeoff_text = "Pick a store";
  let review_text = "Review the plan";
  let items = vec![
    waiting_item(takeoff_text, Some("ctx-a"), Some(&link), "takeoff"),
    waiting_item("Pick a label", Some("ctx-b"), Some(&link), "takeoff"),
    waiting_item(review_text, Some("ctx-c"), Some(&link), "review"),
    waiting_item("Do the thing", Some("ctx-d"), Some(&link), "user_action"),
  ];
  add_session(&server, "s-two", Some(status_with(items)));
  let app = support::router(&server.features);

  let content = answer_message(&page, &[("Q1", "Keep it")]);
  assert_eq!(post_message(&app, "s-two", &content, "req-two").await.status(), StatusCode::ACCEPTED);

  let status = get_status(&app, "s-two").await;
  for (text, context) in [(takeoff_text, "ctx-a"), ("Pick a label", "ctx-b")] {
    let id = item_id_of(text, Some(context), Some(&link));
    assert!(item_answered(&status, &id), "{text} closes on the complete answer");
  }
  for (text, context) in [(review_text, "ctx-c"), ("Do the thing", "ctx-d")] {
    let id = item_id_of(text, Some(context), Some(&link));
    assert!(!item_answered(&status, &id), "{text} is no takeoff item and stays open");
  }
}

#[tokio::test]
async fn an_answer_to_another_sessions_page_closes_nothing() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  // The receiving session stores no item on the page; another session's item links it.
  add_session(&server, "s-empty", None);
  linked_session(&server, "s-owner", &page, "takeoff");
  let app = support::router(&server.features);

  let content = answer_message(&page, &[("Q1", "Keep it")]);
  assert_eq!(
    post_message(&app, "s-empty", &content, "req-foreign").await.status(),
    StatusCode::ACCEPTED
  );

  let owner_status = get_status(&app, "s-owner").await;
  let owner_id =
    own_waiting(&owner_status)[0]["item_id"].as_str().expect("the item has an id").to_string();
  assert!(!item_answered(&owner_status, &owner_id), "the other session's item stays open");
}

#[tokio::test]
async fn a_missing_or_unparsable_page_stores_the_message_and_closes_nothing() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let missing = pages.join("gone_v1.html");
  let item_id = linked_session(&server, "s-missing", &missing, "takeoff");
  let app = support::router(&server.features);

  let content = answer_message(&missing, &[("Q1", "Keep it")]);
  let response = post_message(&app, "s-missing", &content, "req-missing").await;
  assert_eq!(response.status(), StatusCode::ACCEPTED, "the message is still admitted");

  // An unreadable page: bytes that are not UTF-8 cannot be read as text.
  let bad = pages.join("bad_v1.html");
  fs::write(&bad, [0xff, 0xfe, 0x00, 0x01]).expect("the bad page writes");
  let bad_id = linked_session(&server, "s-bad", &bad, "takeoff");
  let bad_content = answer_message(&bad, &[("Q1", "Keep it")]);
  let response = post_message(&app, "s-bad", &bad_content, "req-bad").await;
  assert_eq!(response.status(), StatusCode::ACCEPTED, "the message is still admitted");

  assert!(
    !item_answered(&get_status(&app, "s-missing").await, &item_id),
    "the missing page closes nothing"
  );
  assert!(
    !item_answered(&get_status(&app, "s-bad").await, &bad_id),
    "the unparsable page closes nothing"
  );
}

#[tokio::test]
async fn a_page_with_no_open_question_closes_nothing() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", true)]);
  let item_id = linked_session(&server, "s-settled", &page, "takeoff");
  let app = support::router(&server.features);

  let content = answer_message(&page, &[("Q1", "Keep it")]);
  assert_eq!(
    post_message(&app, "s-settled", &content, "req-settled").await.status(),
    StatusCode::ACCEPTED
  );

  assert!(
    !item_answered(&get_status(&app, "s-settled").await, &item_id),
    "no open question, no close"
  );
}

#[tokio::test]
async fn a_client_sent_answered_items_field_closes_nothing() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  let item_id = linked_session(&server, "s-inject", &page, "takeoff");
  let app = support::router(&server.features);

  // `answered_items` is a core event field only the server writes: an admission whose fields carry it is refused
  // before anything stores, so a forged field can never close an item.
  let forged = json!({"answered_items": [item_id]});
  let refused = server
    .tasks
    .dispatch
    .admit_input("s-inject", event_types::USER, "just a note", control_events::ACTOR_USER, forged)
    .await;
  assert!(refused.is_err(), "a client-sent answered_items field is refused");

  assert!(
    !item_answered(&get_status(&app, "s-inject").await, &item_id),
    "the forged field closes nothing"
  );
}

#[tokio::test]
async fn a_retried_request_id_stores_one_event_and_closes_once() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  let item_id = linked_session(&server, "s-retry", &page, "takeoff");
  let app = support::router(&server.features);

  let content = answer_message(&page, &[("Q1", "Keep it")]);
  for _ in 0..2 {
    let response = post_message(&app, "s-retry", &content, "req-retry").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
  }

  let log =
    fs::read_to_string(server.store().session_dir("s-retry").join("data/chat_events.jsonl"))
      .expect("the log reads");
  let events: Vec<Value> = log
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| serde_json::from_str(line).unwrap())
    .collect();
  let inputs: Vec<&Value> = events.iter().filter(|event| event["type"] == json!("user")).collect();
  assert_eq!(inputs.len(), 1, "the retried request stores one event");
  assert_eq!(inputs[0]["answered_items"], json!([item_id]), "the event names the closed item");

  let status = get_status(&app, "s-retry").await;
  assert!(item_answered(&status, &item_id), "the item reads answered once");
}

#[tokio::test]
async fn a_closing_answer_sends_the_subtree_notice_and_a_partial_one_does_not() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false), ("2", false)]);
  let item_id = linked_session(&server, "s-notice", &page, "takeoff");
  let app = support::router(&server.features);

  let mut subscription = server.store().subscribe(&session_channel("s-notice"));
  // A partial answer closes nothing, so no notice follows it.
  let partial = answer_message(&page, &[("Q1", "a")]);
  assert_eq!(
    post_message(&app, "s-notice", &partial, "req-n1").await.status(),
    StatusCode::ACCEPTED
  );
  let stray = timeout(Duration::from_millis(300), subscription.recv()).await;
  assert!(
    stray.is_err() || !stray.unwrap().unwrap_or_default().contains("web_status_subtree"),
    "a partial answer sends no subtree notice"
  );

  // The complete answer closes the item and tells the session's own page at once.
  let complete = answer_message(&page, &[("Q1", "a"), ("Q2", "b")]);
  assert_eq!(
    post_message(&app, "s-notice", &complete, "req-n2").await.status(),
    StatusCode::ACCEPTED
  );
  let deadline = Instant::now() + Duration::from_secs(5);
  let mut noticed = false;
  while Instant::now() < deadline && !noticed {
    match timeout(Duration::from_secs(1), subscription.recv()).await {
      Ok(Some(frame)) if frame.contains("web_status_subtree") => noticed = true,
      Ok(Some(_)) => {}
      _ => break,
    }
  }
  assert!(noticed, "the closing answer sends the subtree notice");
  assert!(item_answered(&get_status(&app, "s-notice").await, &item_id), "the status read agrees");
}

#[tokio::test]
async fn a_restored_item_reopens_only_when_its_fields_change() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  let link = file_link(&page);
  let item = waiting_item("Pick a store", Some("the page asks"), Some(&link), "takeoff");
  add_session(&server, "s-reopen", Some(status_with(vec![item])));
  let item_id = item_id_of("Pick a store", Some("the page asks"), Some(&link));
  let app = support::router(&server.features);

  let content = answer_message(&page, &[("Q1", "Keep it")]);
  assert_eq!(
    post_message(&app, "s-reopen", &content, "req-reopen").await.status(),
    StatusCode::ACCEPTED
  );
  assert!(
    item_answered(&get_status(&app, "s-reopen").await, &item_id),
    "the answer closes the item"
  );

  // The owner stores the item again with a changed context: the new id has no Answer record, so it reads open.
  let changed =
    waiting_item("Pick a store", Some("still needed: the user must pick"), Some(&link), "takeoff");
  add_session(&server, "s-reopen", Some(status_with(vec![changed])));
  let changed_id =
    item_id_of("Pick a store", Some("still needed: the user must pick"), Some(&link));
  let status = get_status(&app, "s-reopen").await;
  assert_ne!(changed_id, item_id, "a changed context gives the item a new id");
  assert!(!item_answered(&status, &changed_id), "the re-stored item reads open");

  // Stored unchanged, the item keeps its id and its Answer record keeps it closed.
  let same = waiting_item("Pick a store", Some("the page asks"), Some(&link), "takeoff");
  add_session(&server, "s-reopen", Some(status_with(vec![same])));
  assert!(
    item_answered(&get_status(&app, "s-reopen").await, &item_id),
    "the unchanged item stays closed"
  );
}

#[tokio::test]
async fn the_facts_fold_and_the_answer_record_agree_with_the_status_read() {
  let server = Server::new();
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, "plan_v1.html", &[("1", false)]);
  let item_id = linked_session(&server, "s-facts", &page, "takeoff");
  let app = support::router(&server.features);

  let content = answer_message(&page, &[("Q1", "Keep it")]);
  assert_eq!(
    post_message(&app, "s-facts", &content, "req-facts").await.status(),
    StatusCode::ACCEPTED
  );

  // The folded click record is the Answer record the status read's marks read.
  let clicked = server.store().status_clicked("s-facts").expect("the click facts read");
  let record =
    clicked.iter().find(|record| record.item_id == item_id).expect("the item has a record");
  assert!(record.closes_item(), "the Answer record closes its item");
  assert_eq!(record.label, "Answer");
}

/// A page with one open question and the given cards, linked by two `takeoff` items of a new session; the drafts `d1`
/// (and, for `replaced`, its replacement `d2`) are registered in the session's log. Returns the page and the item ids.
async fn card_page(server: &Server, session_id: &str, cards: &[&str]) -> (PathBuf, [String; 2]) {
  let pages = server.home.join("pages");
  fs::create_dir_all(&pages).expect("the pages directory is created");
  let page = write_page(&pages, &format!("{session_id}_v1.html"), &[("1", false)]);
  add_cards(&page, session_id, cards);
  let link = file_link(&page);
  let items = ["Pick a store", "Pick a label"];
  let stored = items.map(|text| waiting_item(text, None, Some(&link), "takeoff"));
  add_session(server, session_id, Some(status_with(stored.to_vec())));
  draft_event(server, session_id, event_types::DRAFT_REGISTERED, "d1", json!({})).await;
  (page, items.map(|text| item_id_of(text, None, Some(&link))))
}

/// Answer the page's question and return whether each item then reads answered.
async fn answer_and_read(
  server: &Server,
  session_id: &str,
  page: &Path,
  item_ids: &[String; 2],
) -> [bool; 2] {
  let app = support::router(&server.features);
  let content = answer_message(page, &[("Q1", "Keep it")]);
  let response = post_message(&app, session_id, &content, "req-card").await;
  assert_eq!(response.status(), StatusCode::ACCEPTED, "the message is admitted");
  let log =
    fs::read_to_string(server.store().session_dir(session_id).join("data/chat_events.jsonl"))
      .expect("the log reads");
  assert!(log.contains("req-card"), "the message is stored");
  let status = get_status(&app, session_id).await;
  [0, 1].map(|index| item_answered(&status, &item_ids[index]))
}

#[tokio::test]
async fn a_page_with_an_unsent_message_closes_nothing() {
  let server = Server::new();
  let (page, ids) = card_page(&server, "s-unsent", &["d1"]).await;
  assert_eq!(answer_and_read(&server, "s-unsent", &page, &ids).await, [false, false]);
}

#[tokio::test]
async fn a_sent_or_withdrawn_message_lets_the_answer_close() {
  let server = Server::new();
  for (session_id, event_type) in
    [("s-sent", event_types::DRAFT_SENT), ("s-withdrawn", event_types::DRAFT_WITHDRAWN)]
  {
    let (page, ids) = card_page(&server, session_id, &["d1"]).await;
    draft_event(&server, session_id, event_type, "d1", json!({})).await;
    assert_eq!(answer_and_read(&server, session_id, &page, &ids).await, [true, true]);
  }
}

#[tokio::test]
async fn a_replaced_draft_stands_for_its_replacement() {
  let server = Server::new();
  for (session_id, sent, closes) in [("s-old-sent", false, false), ("s-new-sent", true, true)] {
    let (page, ids) = card_page(&server, session_id, &["d1"]).await;
    let replaces = json!({"replaces": "d1"});
    draft_event(&server, session_id, event_types::DRAFT_REGISTERED, "d2", replaces).await;
    if sent {
      draft_event(&server, session_id, event_types::DRAFT_SENT, "d2", json!({})).await;
    }
    assert_eq!(answer_and_read(&server, session_id, &page, &ids).await, [closes, closes]);
  }
}

#[tokio::test]
async fn a_card_whose_draft_is_not_found_closes_nothing() {
  let server = Server::new();
  let (page, ids) = card_page(&server, "s-unknown", &["d1", "no-such-draft"]).await;
  draft_event(&server, "s-unknown", event_types::DRAFT_SENT, "d1", json!({})).await;
  assert_eq!(answer_and_read(&server, "s-unknown", &page, &ids).await, [false, false]);
}
