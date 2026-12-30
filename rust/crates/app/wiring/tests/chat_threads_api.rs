//! The composed server's chat-thread routes: each test registers the packages in the server's order and drives
//! the threads view through the merged router. The Slack, Discord and Feishu packages own the origin slots that
//! the view reads, so the composition lives with the crate that lists the packages.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use charliebot_core::metadata_slot::MetadataSlot;
mod support;

use charliebot_wiring::LateObjects;
use support::{SubsetRegister, fill_late, install};

use charliebot_services::FeatureContext;
use charliebot_services::{RuntimeHooks, test_home};
use charliebot_store::Store;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile};
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const LISTING: (&str, SubsetRegister) =
  ("runtime.session_api", |hooks, late| charliebot_session_api::register(hooks, &late.handles));
const CHAT_THREADS: (&str, SubsetRegister) =
  ("features.chat_threads", |hooks, late| charliebot_chat_threads::register(hooks, &late.handles));
const SLACK: (&str, SubsetRegister) = ("features.slack", |hooks, late| {
  charliebot_chat_threads::platforms::slack::register(hooks, &late.handles)
});
const DISCORD: (&str, SubsetRegister) = ("features.discord", |hooks, late| {
  charliebot_chat_threads::platforms::discord::register(hooks, &late.handles)
});
const FEISHU: (&str, SubsetRegister) = ("features.feishu", |hooks, late| {
  charliebot_chat_threads::platforms::feishu::register(hooks, &late.handles)
});
/// The server's order: the session-api's listing and per-session routes, this package, then the Slack, Discord and
/// Feishu packages that own the origin slots.
const SERVER: [(&str, SubsetRegister); 5] = [LISTING, CHAT_THREADS, SLACK, DISCORD, FEISHU];

/// The server's composition in miniature: the packages register in the given order, and the app merges their
/// routers in that order, as `charliebot-server`'s `app::build` does.
struct Server {
  _home: TempDir,
  features: Arc<FeatureContext>,
}

impl Server {
  fn new(packages: &[(&'static str, SubsetRegister)]) -> Server {
    let home = tempfile::tempdir().expect("a temporary home is available");
    let late = LateObjects::default();
    let mut registry = RuntimeHooks::new();
    install(&mut registry, &late, packages);
    let features = test_home::features_over(home.path(), Arc::new(registry));
    fill_late(&features, &late);
    Server { _home: home, features }
  }
}

/// The chat-thread corpus: a Discord thread, a Slack thread, a task under the Discord thread, a worker under that
/// task, an archived Discord thread and a plain root.
struct Corpus {
  thread: String,
  slack_thread: String,
  child: String,
  grandchild: String,
  archived_thread: String,
  plain: String,
}

fn session(id: &str, profile: TaskProfile, parent: Option<&str>) -> SessionMetadata {
  let mut meta = SessionMetadata::new(id, id, profile);
  meta.task_parent_id = parent.map(str::to_string);
  meta
}

fn write_session(store: &Store, slots: &[MetadataSlot], meta: &SessionMetadata) {
  let path = store.metadata_path(&meta.id);
  fs::create_dir_all(path.parent().expect("a session file has a directory"))
    .expect("the session directory is created");
  fs::write(path, meta.to_json_string(slots, true)).expect("the metadata is written");
}

/// Writes the corpus through the registered slots, so every file carries the origin fields as the store writes them.
fn seed(features: &FeatureContext) -> Corpus {
  charliebot_services::thread_origin::register_origin_field("discord", "discord_origin");
  charliebot_services::thread_origin::register_origin_field("feishu", "feishu_origin");
  charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
  let slots = features.hooks.metadata_slots();
  let store = &features.store;
  let mut thread = session("thread", TaskProfile::Manager, None);
  thread.set_extra(
    "discord_origin",
    json!({"guild_id": "900000000000000010", "thread_id": "900000000000000030"}),
  );
  let mut slack_thread = session("slack-thread", TaskProfile::Manager, None);
  slack_thread.set_extra(
    "slack_origin",
    json!({"channel_id": "C0SYNTHETIC", "thread_ts": "1767600000.000100"}),
  );
  let child = session("child", TaskProfile::Manager, Some("thread"));
  let grandchild = session("grandchild", TaskProfile::Worker, Some("child"));
  let mut archived_thread = session("archived-thread", TaskProfile::Manager, None);
  archived_thread.set_extra(
    "discord_origin",
    json!({"guild_id": "900000000000000010", "thread_id": "900000000000000040"}),
  );
  archived_thread.status = SessionStatus::Archived;
  let plain = session("plain", TaskProfile::Manager, None);
  for meta in [&thread, &slack_thread, &child, &grandchild, &archived_thread, &plain] {
    write_session(store, &slots, meta);
  }
  Corpus {
    thread: thread.id,
    slack_thread: slack_thread.id,
    child: child.id,
    grandchild: grandchild.id,
    archived_thread: archived_thread.id,
    plain: plain.id,
  }
}

async fn send(app: &Router, request: Request<Body>) -> Response {
  app.clone().oneshot(request).await.expect("the router is infallible")
}

fn get_request(uri: &str, gzip: bool) -> Request<Body> {
  let mut builder = Request::builder().method(Method::GET).uri(uri);
  if gzip {
    builder = builder.header(header::ACCEPT_ENCODING, "gzip");
  }
  builder.body(Body::empty()).expect("the request builds")
}

async fn bytes(response: Response) -> Vec<u8> {
  to_bytes(response.into_body(), usize::MAX).await.expect("the body reads").to_vec()
}

async fn json_list(response: Response) -> Vec<Value> {
  assert_eq!(response.status(), StatusCode::OK);
  serde_json::from_slice(&bytes(response).await).expect("the body is a JSON list")
}

fn row_ids(rows: &[Value]) -> HashSet<String> {
  rows.iter().map(|row| row["id"].as_str().expect("a row has an id").to_string()).collect()
}

fn row_for<'a>(rows: &'a [Value], id: &str) -> &'a Value {
  rows.iter().find(|row| row["id"].as_str() == Some(id)).expect("the row is listed")
}

fn keys(row: &Value) -> HashSet<String> {
  row.as_object().expect("a row is an object").keys().cloned().collect()
}

#[tokio::test]
async fn an_empty_threads_view_lists_no_row_and_names_every_requested_id_gone() {
  let server = Server::new(&SERVER);
  // A session without a thread origin leaves the Threads view empty while the store still holds a corpus.
  let slots = server.features.hooks.metadata_slots();
  let plain = session("plain-only", TaskProfile::Manager, None);
  write_session(&server.features.store, &slots, &plain);
  let app = support::router(&server.features);

  let rows = json_list(send(&app, get_request("/api/sessions/chat-threads", false)).await).await;
  assert!(rows.is_empty(), "an empty Threads view lists no row");

  let response =
    send(&app, get_request(&format!("/api/sessions/chat-threads?ids={}", plain.id), false)).await;
  assert_eq!(response.status(), StatusCode::OK);
  let value: Value =
    serde_json::from_slice(&bytes(response).await).expect("the row refresh is JSON");
  assert_eq!(value["gone"], json!([plain.id]), "a row outside the empty view comes back gone");
}

#[tokio::test]
async fn the_threads_view_roots_each_thread_session_and_its_descendants() {
  let server = Server::new(&SERVER);
  let corpus = seed(&server.features);

  let views = server.features.store.view_subtree_roots().expect("the views resolve");
  let threads = &views["threads"];
  assert_eq!(threads[&corpus.thread], corpus.thread);
  assert_eq!(threads[&corpus.slack_thread], corpus.slack_thread);
  assert_eq!(threads[&corpus.child], corpus.thread);
  assert_eq!(threads[&corpus.grandchild], corpus.thread);
  assert_eq!(threads[&corpus.archived_thread], corpus.archived_thread);
  assert!(!threads.contains_key(&corpus.plain));

  // The route lists the active members only: the archived thread session stays out.
  let rows = json_list(
    send(&support::router(&server.features), get_request("/api/sessions/chat-threads", false))
      .await,
  )
  .await;
  let expected =
    HashSet::from([corpus.thread, corpus.slack_thread, corpus.child, corpus.grandchild]);
  assert_eq!(row_ids(&rows), expected);
}

/// A Feishu thread session: the origin the Feishu line stamps on the sessions it creates.
fn feishu_thread(id: &str, parent: Option<&str>) -> SessionMetadata {
  let mut meta = session(id, TaskProfile::Manager, parent);
  meta.set_extra(
    "feishu_origin",
    json!({"tenant_key": "synthetic-tenant", "chat_id": "oc_synthetic", "root_id": "om_synthetic_root"}),
  );
  meta
}

#[tokio::test]
async fn a_thread_session_nested_under_a_workspace_manager_lists_only_in_the_workspace() {
  let server = Server::new(&SERVER);
  let corpus = seed(&server.features);
  let nested = feishu_thread("feishu-nested", Some(&corpus.plain));
  write_session(&server.features.store, &server.features.hooks.metadata_slots(), &nested);
  let app = support::router(&server.features);

  let workspace = row_ids(&json_list(send(&app, get_request("/api/sessions/", false)).await).await);
  let threads =
    row_ids(&json_list(send(&app, get_request("/api/sessions/chat-threads", false)).await).await);
  assert!(workspace.contains(&nested.id), "the nested thread session lists in the Workspace");
  assert!(
    !threads.contains(&nested.id),
    "the nested thread session does not list in the Threads view"
  );
}

#[tokio::test]
async fn a_quiet_top_level_thread_and_its_subtree_list_only_in_the_threads_view() {
  let server = Server::new(&SERVER);
  seed(&server.features);
  let slots = server.features.hooks.metadata_slots();
  let top = feishu_thread("feishu-top", None);
  let child = session("feishu-top-child", TaskProfile::Manager, Some(&top.id));
  let worker = session("feishu-top-worker", TaskProfile::Worker, Some(&child.id));
  for meta in [&top, &child, &worker] {
    write_session(&server.features.store, &slots, meta);
  }
  let app = support::router(&server.features);

  let workspace = row_ids(&json_list(send(&app, get_request("/api/sessions/", false)).await).await);
  let threads =
    row_ids(&json_list(send(&app, get_request("/api/sessions/chat-threads", false)).await).await);
  let subtree = HashSet::from([top.id.clone(), child.id.clone(), worker.id.clone()]);
  assert!(
    subtree.is_subset(&threads),
    "the top-level thread session and its subtree list in the Threads view"
  );
  assert!(
    subtree.is_disjoint(&workspace),
    "the top-level thread session's subtree does not list in the Workspace"
  );
}

#[tokio::test]
async fn the_workspace_and_threads_lists_overlap_on_waiting_paths() {
  let mut packages = SERVER.to_vec();
  packages.push(("features.web_reply", |hooks, _| charliebot_web_reply::register(hooks)));
  let server = Server::new(&packages);
  let corpus = seed(&server.features);
  let mut cron = session("cron-bound", TaskProfile::Manager, None);
  cron.schedule_cron = Some("0 8 * * *".to_string());
  write_session(&server.features.store, &server.features.hooks.metadata_slots(), &cron);
  let app = support::router(&server.features);
  let store = &server.features.store;
  let direct = feishu_thread("waiting-direct", None);
  let root = feishu_thread("waiting-root", None);
  let parent = session("waiting-parent", TaskProfile::Manager, Some(&root.id));
  let leaf = session("waiting-leaf", TaskProfile::Worker, Some(&parent.id));
  let sibling = session("quiet-sibling", TaskProfile::Manager, Some(&root.id));
  for meta in [&direct, &root, &parent, &leaf, &sibling] {
    write_session(store, &server.features.hooks.metadata_slots(), meta);
  }
  let waiting = [&direct.id, &leaf.id];
  let set_items = async |id: &str, items: Value| {
    store
      .update_slot_fields(
        id,
        "web_reply",
        Map::from_iter([("web_status".into(), json!({"waiting": items}))]),
      )
      .await
  };
  let initial = json_list(send(&app, get_request("/api/sessions/", false)).await).await;
  assert!(!row_ids(&initial).contains(&root.id));
  for id in waiting {
    set_items(id, json!([{"text": "Choose a delivery date"}])).await.unwrap().unwrap();
  }
  let workspace = json_list(send(&app, get_request("/api/sessions/", false)).await).await;
  let threads = json_list(send(&app, get_request("/api/sessions/chat-threads", false)).await).await;
  let workspace_ids = row_ids(&workspace);
  let thread_ids = row_ids(&threads);

  let active: HashSet<String> = server
    .features
    .store
    .list_sessions(Some(SessionStatus::Active), None, Some(false))
    .expect("the active rows list")
    .rows
    .iter()
    .map(|row| row.id.clone())
    .collect();
  assert!(workspace_ids.contains(&corpus.plain));
  assert!(workspace_ids.contains(&cron.id), "a cron-bound session stays in the Workspace");
  // `waiting-direct` is a thread session itself: its stored item counts as none, so it stays out of the Workspace
  // and its Threads row reports no waiting items. `waiting-leaf` has no origin field, so its item keeps it and the
  // path to it in both lists.
  let overlap = HashSet::from([root.id.clone(), parent.id.clone(), leaf.id.clone()]);
  let gone = overlap.iter().cloned().chain([direct.id.clone()]).collect::<HashSet<_>>();
  assert!(thread_ids.contains(&sibling.id));
  assert!(thread_ids.contains(&corpus.slack_thread));
  assert!(thread_ids.contains(&direct.id));
  assert_eq!(threads.len(), thread_ids.len());
  assert_eq!(&workspace_ids & &thread_ids, overlap);
  assert_eq!(workspace.len(), workspace_ids.len());
  assert!(!workspace_ids.contains(&direct.id));
  assert_eq!(row_for(&threads, &direct.id)["has_waiting_items"], false);
  assert_eq!(row_for(&workspace, &leaf.id)["has_waiting_items"], true);
  assert_eq!(row_for(&threads, &leaf.id)["has_waiting_items"], true);
  let get = async |uri: &str| {
    let response = send(&app, get_request(uri, false)).await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice::<Value>(&bytes(response).await).unwrap()
  };
  let poll = "/api/sessions/status?filter=all";
  let open = get(poll).await;
  for id in &overlap {
    assert!(open["rows"].get(id).is_some());
  }
  assert!(open["rows"].get(&direct.id).is_none());
  for id in waiting {
    set_items(id, json!([])).await.unwrap().unwrap();
  }
  let closed = json_list(send(&app, get_request("/api/sessions/", false)).await).await;
  assert!(row_ids(&closed).is_disjoint(&thread_ids));
  let refresh =
    get("/api/sessions/?ids=waiting-root,waiting-parent,waiting-leaf,waiting-direct").await;
  assert_eq!(serde_json::from_value::<HashSet<String>>(refresh["gone"].clone()).unwrap(), gone);
  let closed = get(poll).await;
  for id in &overlap {
    assert!(closed["rows"].get(id).is_none());
  }
  assert_eq!(&workspace_ids | &thread_ids, active);
  assert!(!thread_ids.contains(&corpus.plain));

  // One row shape: every Threads row carries the Workspace row's keys, except the fields it holds at null, which
  // no row sends.
  let shape = keys(row_for(&workspace, &corpus.plain));
  for row in &threads {
    let id = row["id"].as_str().expect("a row has an id");
    let meta = server
      .features
      .store
      .get_session(id)
      .await
      .expect("the row's session reads")
      .expect("the row's session exists");
    let values = server.features.store.session_metadata_value(&meta);
    for field in shape.difference(&keys(row)) {
      assert!(
        values.get(field).is_none_or(Value::is_null),
        "{field} is absent from a Threads row but holds a value"
      );
    }
  }
}

#[tokio::test]
async fn the_threads_route_serves_its_own_body_on_every_repeat() {
  let server = Server::new(&SERVER);
  seed(&server.features);
  let app = support::router(&server.features);

  let workspace = bytes(send(&app, get_request("/api/sessions/", false)).await).await;
  let threads = bytes(send(&app, get_request("/api/sessions/chat-threads", false)).await).await;
  assert_ne!(workspace, threads);
  assert_eq!(bytes(send(&app, get_request("/api/sessions/", false)).await).await, workspace);
  assert_eq!(
    bytes(send(&app, get_request("/api/sessions/chat-threads", false)).await).await,
    threads
  );

  let gzip = send(&app, get_request("/api/sessions/chat-threads", true)).await;
  assert_eq!(gzip.headers()[header::CONTENT_ENCODING], "gzip");
  assert_eq!(gzip.headers()[header::VARY], "Accept-Encoding");
  let gzip_threads = bytes(gzip).await;
  assert_eq!(
    bytes(send(&app, get_request("/api/sessions/chat-threads", true)).await).await,
    gzip_threads
  );
  assert_ne!(bytes(send(&app, get_request("/api/sessions/", true)).await).await, gzip_threads);
}

#[tokio::test]
async fn the_threads_route_wins_over_the_per_session_route() {
  let server = Server::new(&SERVER);
  let corpus = seed(&server.features);
  let app = support::router(&server.features);

  let rows = json_list(send(&app, get_request("/api/sessions/chat-threads", false)).await).await;
  let expected =
    HashSet::from([corpus.thread.clone(), corpus.slack_thread, corpus.child, corpus.grandchild]);
  assert_eq!(row_ids(&rows), expected);

  // The session-api's per-session route still answers the ids the static path does not claim.
  let per_session =
    send(&app, get_request(&format!("/api/sessions/{}", corpus.thread), false)).await;
  assert_eq!(per_session.status(), StatusCode::OK);
  let body = serde_json::from_slice::<Value>(&bytes(per_session).await).expect("the body is JSON");
  assert_eq!(body["id"], json!(corpus.thread));

  // An API GET route does not answer HEAD: 405 with `allow: GET`.
  let head = Request::builder()
    .method(Method::HEAD)
    .uri("/api/sessions/chat-threads")
    .body(Body::empty())
    .expect("the request builds");
  let head = send(&app, head).await;
  assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
  assert_eq!(head.headers()[header::ALLOW], "GET");
}

#[tokio::test]
async fn the_threads_view_exists_only_with_this_package() {
  let server = Server::new(&[LISTING]);
  let corpus = seed(&server.features);

  assert!(server.features.store.view_subtree_roots().expect("the views resolve").is_empty());
  let workspace =
    json_list(send(&support::router(&server.features), get_request("/api/sessions/", false)).await)
      .await;
  assert!(row_ids(&workspace).contains(&corpus.thread));
}

#[tokio::test]
async fn a_listened_row_carries_its_place_label_and_scope_once_its_mark_refreshes() {
  let server = Server::new(&SERVER);
  let slots = server.features.hooks.metadata_slots();
  let root = session("listening-root", TaskProfile::Manager, None);
  write_session(&server.features.store, &slots, &root);
  let app = support::router(&server.features);
  let listed_row =
    |rows: Vec<Value>| rows.into_iter().find(|row| row["id"] == root.id).expect("the root lists");

  assert!(
    listed_row(json_list(send(&app, get_request("/api/sessions/", false)).await).await)
      .get("listeners")
      .is_none()
  );

  // The attach writes the place's listener file and marks the session's row dirty, which rebuilds the row overlay.
  let home = server.features.store.config().charliebot_home.clone();
  let guard = server.features.store.control_lock().await;
  let file = ListenerFile {
    session_id: root.id.clone(),
    label: "Slack #alerts 2023-11-14 22:13".to_string(),
    read_points: BTreeMap::new(),
  };
  listener_files::write_listener(&home, "slack", "T1-C2-1700000000.000100", &file, &guard)
    .expect("the file writes");
  drop(guard);
  mark_sidebar_dirty(&root.id);

  let listed = listed_row(json_list(send(&app, get_request("/api/sessions/", false)).await).await);
  assert_eq!(
    listed["listeners"],
    json!([{"platform": "slack", "place": "T1-C2-1700000000.000100",
      "label": "Slack #alerts 2023-11-14 22:13", "scope": "thread"}])
  );

  // A removal names its place: none named is refused, and an unheld one is not found. The removal itself is covered
  // where the sessions are task-tree nodes.
  let remove = |query: &str| {
    Request::builder()
      .method(Method::DELETE)
      .uri(format!("/api/sessions/{}/listener{query}", root.id))
      .body(Body::empty())
      .expect("the request builds")
  };
  for (query, status) in
    [("", StatusCode::UNPROCESSABLE_ENTITY), ("?platform=slack&place=T1-C9", StatusCode::NOT_FOUND)]
  {
    assert_eq!(send(&app, remove(query)).await.status(), status, "{query}");
  }
}

#[tokio::test]
async fn an_archived_listened_row_carries_its_place_on_the_archived_route() {
  let server = Server::new(&SERVER);
  let slots = server.features.hooks.metadata_slots();
  let mut archived = session("listening-archived", TaskProfile::Manager, None);
  archived.status = SessionStatus::Archived;
  write_session(&server.features.store, &slots, &archived);
  let home = server.features.store.config().charliebot_home.clone();
  let guard = server.features.store.control_lock().await;
  listener_files::write_listener(
    &home,
    "slack",
    "T1-C2-1700000000.000200",
    &ListenerFile {
      session_id: archived.id.clone(),
      label: "Slack #alerts 2023-11-14 22:13".to_string(),
      read_points: BTreeMap::new(),
    },
    &guard,
  )
  .expect("the file writes");
  drop(guard);
  mark_sidebar_dirty(&archived.id);

  let app = support::router(&server.features);
  let answered = send(&app, get_request("/api/sessions/archived", false)).await;
  assert_eq!(answered.status(), StatusCode::OK);
  let body: Value =
    serde_json::from_slice(&bytes(answered).await).expect("the body is a JSON object");
  let rows: Vec<Value> =
    serde_json::from_value(body["sessions"].clone()).expect("the archived page lists its sessions");
  let listed =
    rows.into_iter().find(|row| row["id"] == archived.id).expect("the archived row lists");
  assert_eq!(
    listed["listeners"],
    json!([{"platform": "slack", "place": "T1-C2-1700000000.000200",
      "label": "Slack #alerts 2023-11-14 22:13", "scope": "thread"}])
  );
}
