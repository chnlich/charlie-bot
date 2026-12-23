//! Session metadata write routes.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::delete;
use charliebot_agents::pool_display::session_metadata_shown;
use charliebot_compat::choices;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::{post_only, refuse_other_methods};
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::task_errors::task_http_error;
use charliebot_store::metadata::{
  HAS_UNREAD, RoundRating, SessionMetadata, THUMBS_DOWN, THUMBS_UP,
};
use charliebot_store::{SESSION_NOT_FOUND_DETAIL, Store};
use charliebot_tasks::reading_hold;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::SessionRouteState;
use crate::api;
use crate::route_support::Query;

choices!(RatingChoice = &[THUMBS_UP, THUMBS_DOWN]);

/// The body of the group rename route.
#[derive(Deserialize)]
struct RenameGroupBody {
  old_name: String,
  new_name: String,
}

/// The body of the group delete route.
#[derive(Deserialize)]
struct DeleteGroupBody {
  group: String,
}

/// The body of the set-group route. A null or absent `group` clears the group.
#[derive(Deserialize)]
struct SetGroupBody {
  group: Option<String>,
}

/// The body of the round rating route. A null or absent `rating` clears the rating.
#[derive(Deserialize)]
struct RateRoundBody {
  #[serde(default, deserialize_with = "RatingChoice::nullable")]
  rating: Option<String>,
}

/// The fixed group routes, registered before the routes whose first segment is a session id.
pub(crate) fn routes() -> Router<SessionRouteState> {
  Router::new()
    .route(api::SESSIONS_GROUPS_RENAME_PATH, post_only(rename_group))
    .route(api::SESSIONS_GROUPS_DELETE_PATH, post_only(delete_group))
    .route(api::SESSION_READ_PATH, post_only(mark_session_read))
    .route(api::SESSION_STAR_PATH, post_only(star_session))
    .route(api::SESSION_UNSTAR_PATH, post_only(unstar_session))
    .route(api::SESSION_GROUP_PATH, post_only(set_session_group))
    .route(api::SESSION_ROUND_RATE_PATH, post_only(rate_round))
    .route(
      api::SESSION_PERMANENT_PATH,
      refuse_other_methods(delete(delete_session_permanently), "DELETE"),
    )
}

async fn rename_group(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let body = match read_body(request).await {
    Ok(body) => body,
    Err(response) => return response,
  };
  let ValidatedJson(payload) = match ValidatedJson::<RenameGroupBody>::from_json(body) {
    Ok(payload) => payload,
    Err(response) => return *response,
  };
  let old_name = payload.old_name.as_str();
  let new_name = payload.new_name.as_str();
  match features.store.rename_group(old_name, new_name).await {
    Ok(updated) => responses::fast_json(StatusCode::OK, &json!({"updated": updated})),
    Err(error) => task_http_error(error),
  }
}

async fn delete_group(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let body = match read_body(request).await {
    Ok(body) => body,
    Err(response) => return response,
  };
  let ValidatedJson(payload) = match ValidatedJson::<DeleteGroupBody>::from_json(body) {
    Ok(payload) => payload,
    Err(response) => return *response,
  };
  let group = payload.group.as_str();
  match features.store.delete_group(group).await {
    Ok(updated) => responses::fast_json(StatusCode::OK, &json!({"updated": updated})),
    Err(error) => task_http_error(error),
  }
}

/// The query parameter a click's read carries: whether the page showed the session's unread dot.
const PAGE_DOT: &str = "page_dot";

/// The query parameter a read carries: the event index of the newest chat event the page had rendered.
const SEEN_SEQ: &str = "seen_seq";

async fn mark_session_read(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let query = Query::new(&request);
  let page_dot = match query.get(PAGE_DOT) {
    None => None,
    Some(_) => match query.parse_bool(PAGE_DOT, false) {
      Ok(page_dot) => Some(page_dot),
      Err(response) => return *response,
    },
  };
  let seen_seq = match query.get(SEEN_SEQ) {
    None => None,
    Some(_) => match query.parse_int(SEEN_SEQ, None, Some(0), None) {
      Ok(seq) => Some(seq as u64),
      Err(response) => return *response,
    },
  };
  let before = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return task_http_error(error),
  };
  // The page's dot and the flag the server held before this read describe the same fact. A mismatch means the
  // page's unread state had diverged from the server's.
  if let Some(page_dot) = page_dot {
    if page_dot == before.has_unread {
      tracing::info!(session = %session_id, page_dot, server_unread = before.has_unread, "session_read_compared");
    } else {
      tracing::warn!(session = %session_id, page_dot, server_unread = before.has_unread, "unread_dot_diverged");
    }
  }
  let completion = Arc::clone(&handles.0.tasks.completion);
  // The opening is stored before the unread flag clears, so the scanner never sees a read session with an old opening.
  if let Err(error) = reading_hold::record_opening(&features.store, &session_id).await {
    return task_http_error(error);
  }
  match features.store.mark_read_seen(&session_id, seen_seq).await {
    Ok(Some(_)) => match completion.recheck_newest_close_requests(&session_id).await {
      Ok(()) => responses::fast_json(
        StatusCode::OK,
        &json!({"session_id": session_id, (HAS_UNREAD): false}),
      ),
      Err(error) => task_http_error(error),
    },
    Ok(None) => session_not_found(),
    Err(error) => task_http_error(error),
  }
}

async fn star_session(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
) -> Response {
  match features.store.star_session(&session_id).await {
    Ok(Some(meta)) => metadata_response(&features.store, meta),
    Ok(None) => session_not_found(),
    Err(error) => task_http_error(error),
  }
}

async fn unstar_session(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
) -> Response {
  match features.store.unstar_session(&session_id).await {
    Ok(Some(meta)) => metadata_response(&features.store, meta),
    Ok(None) => session_not_found(),
    Err(error) => task_http_error(error),
  }
}

async fn set_session_group(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let body = match read_body(request).await {
    Ok(body) => body,
    Err(response) => return response,
  };
  let session = features.store.require_session(&session_id).await;
  let ValidatedJson(payload) = match ValidatedJson::<SetGroupBody>::from_json(body) {
    Ok(payload) => payload,
    Err(response) => return *response,
  };
  if let Err(error) = session {
    return task_http_error(error);
  }
  let group = payload.group.as_deref();
  let meta = match features.store.set_group(&session_id, group).await {
    Ok(Some(meta)) => meta,
    Ok(None) => return session_not_found(),
    Err(error) => return task_http_error(error),
  };
  let mut fields = Map::new();
  fields.insert("group".to_string(), group.map_or(Value::Null, |value| json!(value)));
  if let Err(error) = features
    .store
    .broadcast_sidebar(&session_id, charliebot_core::event_types::SESSION_GROUP_CHANGED, fields)
    .await
  {
    return task_http_error(error);
  }
  metadata_response(&features.store, meta)
}

async fn rate_round(
  State(features): State<Arc<FeatureContext>>,
  AxumPath((session_id, round_id)): AxumPath<(String, String)>,
  request: Request<Body>,
) -> Response {
  let body = match read_body(request).await {
    Ok(body) => body,
    Err(response) => return response,
  };
  if let Err(error) = features.store.require_session(&session_id).await {
    return task_http_error(error);
  }
  let ValidatedJson(payload) = match ValidatedJson::<RateRoundBody>::from_json(body) {
    Ok(payload) => payload,
    Err(response) => return *response,
  };
  let rating = payload
    .rating
    .as_deref()
    .map(|value| RoundRating::from_wire(value).expect("a validated choice names a rating"));
  match features.store.rate_round(&session_id, &round_id, rating).await {
    Ok(Some(meta)) => metadata_response(&features.store, meta),
    Ok(None) => session_not_found(),
    Err(error) => task_http_error(error),
  }
}

async fn delete_session_permanently(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let caller = match resolve_request_caller(&request, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  match features.store.delete_permanently(&session_id, caller.task_caller()).await {
    Ok(true) => Response::builder()
      .status(StatusCode::NO_CONTENT)
      .body(Body::empty())
      .expect("a no-content response is valid"),
    Ok(false) => session_not_found(),
    Err(error) => task_http_error(error),
  }
}

#[allow(clippy::result_large_err)]
async fn read_body(request: Request<Body>) -> Result<Option<Value>, Response> {
  let (parts, body) = request.into_parts();
  extract::read_json(&parts.headers, body).await.map_err(|response| *response)
}

#[allow(clippy::result_large_err)]
fn resolve_request_caller(
  request: &Request<Body>,
  features: &FeatureContext,
) -> Result<CallerIdentity, Response> {
  caller::resolve_caller(request.headers(), features)
}

fn metadata_response(store: &Store, meta: SessionMetadata) -> Response {
  let value = session_metadata_shown(store, &meta);
  responses::fast_json(StatusCode::OK, &value)
}

fn session_not_found() -> Response {
  responses::json(StatusCode::NOT_FOUND, &json!({"detail": SESSION_NOT_FOUND_DETAIL}))
}

#[cfg(test)]
mod tests {
  use crate::Handles;
  use charliebot_services::RuntimeHooks;
  use std::fmt::Debug;
  use std::fs;
  use std::sync::Mutex as StdMutex;

  use axum::Router;
  use axum::body::{Body, to_bytes};
  use axum::http::{Method, Request, StatusCode, header};
  use charliebot_core::config::CREDENTIALS_FILENAME;

  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_core::test_support::EventSink;
  use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::{Value, json};
  use tower::ServiceExt;
  use tracing::Event;
  use tracing::field::{Field, Visit};

  use super::*;

  const ACCESS_KEY: &str = "synthetic-access-key";
  const SESSION_ID: &str = "synthetic-write-session";

  #[derive(Clone)]
  struct MessageCapture(Arc<StdMutex<Vec<String>>>);

  impl EventSink for MessageCapture {
    fn event(&self, event: &Event<'_>) {
      let mut visitor = MessageVisitor::default();
      event.record(&mut visitor);
      if let Some(message) = visitor.message {
        self.0.lock().unwrap().push(message);
      }
    }
  }

  #[derive(Default)]
  struct MessageVisitor {
    message: Option<String>,
  }

  impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
      if field.name() == "message" {
        self.message = Some(format!("{value:?}").trim_matches('"').to_string());
      }
    }
  }

  fn feature_context() -> (crate::test_support::GatedHome, Arc<Handles>) {
    let permit = crate::test_support::hold_sidebar_gate();
    let home = tempfile::tempdir().unwrap();
    fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
    )
    .unwrap();
    let features =
      charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
    (
      crate::test_support::GatedHome::hold(home, permit),
      crate::test_support::handles_over(features),
    )
  }

  fn add_session(
    features: &FeatureContext,
    session_id: &str,
    group: Option<&str>,
    has_unread: bool,
  ) {
    let mut meta =
      SessionMetadata::new(session_id, format!("Synthetic {session_id}"), TaskProfile::Manager);
    meta.group = group.map(str::to_string);
    meta.has_unread = has_unread;
    meta.updated_at = UtcDateTime::parse("2026-10-18T10:00:00Z").unwrap();
    let path = features.store.metadata_path(session_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, meta.to_json_string(&features.hooks.metadata_slots(), true)).unwrap();
  }

  async fn add_task(features: &FeatureContext, session_id: &str) {
    features
      .store
      .create_task(
        CreateTask {
          request_id: session_id.to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(format!("Synthetic {session_id}")),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: Some(session_id.to_string()),
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
  }

  fn add_run(features: &FeatureContext, session_id: &str, run_id: &str, launched: bool) {
    let path = features.store.run_metadata_path(session_id, run_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = if launched {
      json!({"id": run_id, "session_id": session_id, "kind": "work", "pid": 424242, "pid_start": "1"})
    } else {
      json!({"id": run_id, "session_id": session_id, "kind": "work"})
    };
    fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
  }

  async fn send(
    router: &Router,
    method: Method,
    path: &str,
    body: Option<Value>,
    authorization: Option<&str>,
  ) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if body.is_some() {
      builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(authorization) = authorization {
      builder = builder.header(header::AUTHORIZATION, authorization);
    }
    let body =
      body.map_or_else(Body::empty, |value| Body::from(serde_json::to_vec(&value).unwrap()));
    let response = router.clone().oneshot(builder.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let raw = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = if raw.is_empty() { Value::Null } else { serde_json::from_slice(&raw).unwrap() };
    (status, value)
  }

  #[tokio::test(flavor = "current_thread")]
  async fn a_read_stores_the_opening_of_a_session_that_handed_over_a_page() {
    let _permit = crate::test_support::hold_sidebar_gate();
    let home = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package("runtime.tasks", charliebot_tasks::session_archive::register).unwrap();
    let features = charliebot_services::test_home::features_over(home.path(), Arc::new(registry));
    let handles = crate::test_support::handles_over(features);
    let features = Arc::clone(&handles.features);
    add_task(&features, SESSION_ID).await;
    let reply = json!({"type": "web_reply", "content": "[page](/absolute_filepath/tmp/p.html)"});
    features.store.append_chat_event(SESSION_ID, reply).await.unwrap();
    features.store.mark_unread(SESSION_ID).await.unwrap();
    let router = crate::routes::routes(&handles);

    let (status, _) =
      send(&router, Method::POST, &format!("/api/sessions/{SESSION_ID}/read"), None, None).await;

    assert_eq!(status, StatusCode::OK);
    let stored = features.store.read_metadata_fresh(SESSION_ID).unwrap().unwrap();
    assert!(!stored.has_unread);
    assert!(charliebot_tasks::session_archive::inbound_at_of(&stored).unwrap().is_some());
  }

  #[tokio::test(flavor = "current_thread")]
  #[ignore = "integration"]
  async fn metadata_write_routes_match_success_errors_broadcasts_and_logs() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    add_session(&features, SESSION_ID, Some("Old group"), true);
    add_session(&features, "group-session", Some("Old group"), false);
    let router = crate::routes::routes(&handles);
    let messages = Arc::new(StdMutex::new(Vec::new()));
    let _capture = charliebot_core::test_support::install_events(Arc::new(MessageCapture(
      Arc::clone(&messages),
    )));

    let mut sidebar = features.store.subscribe(charliebot_store::streaming::SIDEBAR_CHANNEL);
    let (status, body) =
      send(&router, Method::POST, &format!("/api/sessions/{SESSION_ID}/read"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"session_id": SESSION_ID, "has_unread": false}));
    let frame: Value = serde_json::from_str(&sidebar.recv().await.unwrap()).unwrap();
    assert_eq!(
      frame,
      json!({"type": "unread_changed", "session_id": SESSION_ID, "has_unread": false})
    );
    let stored = features.store.read_metadata_fresh(SESSION_ID).unwrap().unwrap();
    assert_eq!(stored.updated_at, UtcDateTime::parse("2026-10-18T10:00:00Z").unwrap());
    let (status, body) =
      send(&router, Method::POST, &format!("/api/sessions/{SESSION_ID}/read"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["has_unread"], false);
    assert!(
      tokio::time::timeout(std::time::Duration::from_millis(1), sidebar.recv()).await.is_err()
    );
    // A click's read names the dot the page showed: a dot over a read session is the diverged page state.
    let read_with_dot =
      |page_dot: &str| format!("/api/sessions/{SESSION_ID}/read?page_dot={page_dot}");
    let (status, _) = send(&router, Method::POST, &read_with_dot("false"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&router, Method::POST, &read_with_dot("true"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    let read_logs: Vec<String> = messages
      .lock()
      .unwrap()
      .iter()
      .filter(|message| message.starts_with("session_read") || message.starts_with("unread_dot"))
      .cloned()
      .collect();
    assert_eq!(read_logs, ["session_read_compared", "unread_dot_diverged"]);
    let (status, _) = send(&router, Method::POST, &read_with_dot("maybe"), None, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A read's seen_seq lands as the session's stored position, forward-only.
    let read_with_seq =
      |seen_seq: &str| format!("/api/sessions/{SESSION_ID}/read?seen_seq={seen_seq}");
    let (status, _) = send(&router, Method::POST, &read_with_seq("42"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    let stored = features.store.read_metadata_fresh(SESSION_ID).unwrap().unwrap();
    assert_eq!(stored.last_seen_seq, Some(42));
    let (status, _) = send(&router, Method::POST, &read_with_seq("9"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    let stored = features.store.read_metadata_fresh(SESSION_ID).unwrap().unwrap();
    assert_eq!(stored.last_seen_seq, Some(42), "a lower report keeps the position");
    let (status, _) = send(&router, Method::POST, &read_with_seq("-1"), None, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) =
      send(&router, Method::POST, &format!("/api/sessions/{SESSION_ID}/star"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["starred"], true);
    let (status, body) =
      send(&router, Method::POST, &format!("/api/sessions/{SESSION_ID}/unstar"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["starred"], false);

    let (status, body) = send(
      &router,
      Method::POST,
      &format!("/api/sessions/{SESSION_ID}/group"),
      Some(json!({"group": "New group"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["group"], "New group");
    let frame: Value = serde_json::from_str(&sidebar.recv().await.unwrap()).unwrap();
    assert_eq!(
      frame,
      json!({"type": "session_group_changed", "session_id": SESSION_ID, "group": "New group"})
    );
    let (status, body) = send(
      &router,
      Method::POST,
      &format!("/api/sessions/{SESSION_ID}/group"),
      Some(json!({})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["group"], Value::Null);
    let frame: Value = serde_json::from_str(&sidebar.recv().await.unwrap()).unwrap();
    assert_eq!(frame["group"], Value::Null);

    let (status, body) = send(
      &router,
      Method::POST,
      "/api/sessions/groups/rename",
      Some(json!({"old_name": "Old group", "new_name": "Renamed group"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"updated": 1}));
    let (status, body) = send(
      &router,
      Method::POST,
      "/api/sessions/groups/delete",
      Some(json!({"group": "Renamed group"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"updated": 1}));

    let (status, body) = send(
      &router,
      Method::POST,
      &format!("/api/sessions/{SESSION_ID}/rounds/round-a/rate"),
      Some(json!({"rating": "thumbs_up"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["round_ratings"]["round-a"], "thumbs_up");
    let (status, body) = send(
      &router,
      Method::POST,
      &format!("/api/sessions/{SESSION_ID}/rounds/round-a/rate"),
      Some(json!({"rating": null})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["round_ratings"], json!({}));

    let (status, body) =
      send(&router, Method::POST, "/api/sessions/groups/rename", Some(json!({})), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "missing");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "old_name"]));
    assert_eq!(body["detail"].as_array().map(Vec::len), Some(1));
    let (status, body) = send(
      &router,
      Method::POST,
      "/api/sessions/groups/rename",
      Some(json!({"old_name": "Old group"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "missing");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "new_name"]));
    let (status, body) =
      send(&router, Method::POST, "/api/sessions/groups/delete", Some(json!({})), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"], json!(["body", "group"]));
    let (status, body) =
      send(&router, Method::POST, &format!("/api/sessions/{SESSION_ID}/group"), None, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"], json!(["body"]));
    let (status, body) = send(
      &router,
      Method::POST,
      &format!("/api/sessions/{SESSION_ID}/rounds/round-a/rate"),
      Some(json!({"rating": "neutral"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "rating"]));

    for path in [
      format!("/api/sessions/{SESSION_ID}/star"),
      format!("/api/sessions/{SESSION_ID}/unstar"),
      format!("/api/sessions/{SESSION_ID}/read"),
    ] {
      let (status, body) =
        send(&router, Method::POST, &path.replace(SESSION_ID, "missing-session"), None, None).await;
      assert_eq!(status, StatusCode::NOT_FOUND);
      assert_eq!(body, json!({"detail": SESSION_NOT_FOUND_DETAIL}));
    }
    let (status, body) = send(
      &router,
      Method::POST,
      "/api/sessions/missing-session/group",
      Some(json!({"group": 1})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "group"]));
    let (status, body) = send(
      &router,
      Method::POST,
      "/api/sessions/missing-session/rounds/round-a/rate",
      Some(json!({"rating": "neutral"})),
      None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"detail": SESSION_NOT_FOUND_DETAIL}));

    let captured = messages.lock().unwrap().clone();
    for event in [
      "session_starred",
      "session_unstarred",
      "session_group_set",
      "group_renamed",
      "group_deleted",
      "round_rated",
    ] {
      assert!(
        captured.iter().any(|message| message == event),
        "missing log event {event}: {captured:?}"
      );
    }
  }

  #[tokio::test]
  async fn a_group_write_reads_back_at_once_through_the_session_detail_route() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    add_session(&features, "group-read-back", Some("Old group"), false);
    let router = crate::routes::routes(&handles);
    let (status, before) =
      send(&router, Method::GET, "/api/sessions/group-read-back", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["group"], "Old group");

    let group = json!({"group": "New group"});
    let (status, _) =
      send(&router, Method::POST, "/api/sessions/group-read-back/group", Some(group), None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, after) =
      send(&router, Method::GET, "/api/sessions/group-read-back", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["group"], "New group");
  }

  #[tokio::test(flavor = "current_thread")]
  #[ignore = "integration"]
  async fn permanent_delete_routes_match_scope_errors_and_guards() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    for session_id in ["permanent-session", "permanent-conflict", "agent-session"] {
      add_task(&features, session_id).await;
    }
    add_run(&features, "agent-session", "agent-run", true);
    let token = run_token::sign_run_token(
      &RunTokenClaims {
        session_id: "agent-session".to_string(),
        run_id: "agent-run".to_string(),
        agent: "synthetic-agent".to_string(),
      },
      ACCESS_KEY,
    )
    .unwrap();
    let agent_auth = format!("Bearer {token}");
    let router = crate::routes::routes(&handles);
    let messages = Arc::new(StdMutex::new(Vec::new()));
    let _capture = charliebot_core::test_support::install_events(Arc::new(MessageCapture(
      Arc::clone(&messages),
    )));

    let conflict_path = features.store.chat_events_path("permanent-conflict");
    fs::create_dir_all(conflict_path.parent().unwrap()).unwrap();
    fs::write(
      &conflict_path,
      "{\"id\":\"preserved-user\",\"type\":\"user\",\"content\":\"synthetic\"}\n",
    )
    .unwrap();
    features.store.clear_chat_events_cache("permanent-conflict");
    assert_eq!(
      features.store.facts_of("permanent-conflict").unwrap().events_by_id["preserved-user"]["type"]
        .as_str(),
      Some("user")
    );
    let (status, body) =
      send(&router, Method::DELETE, "/api/sessions/permanent-conflict/permanent", None, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"]["blockers"], json!(["has preserved conversation/evidence: user"]));
    let (status, body) =
      send(&router, Method::DELETE, "/api/sessions/missing-session/permanent", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"detail": "task missing-session not found"}));
    let (status, body) = send(
      &router,
      Method::DELETE,
      "/api/sessions/permanent-session/permanent",
      None,
      Some(&agent_auth),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, json!({"detail": "permanent delete requires operator credentials"}));
    let (status, body) =
      send(&router, Method::DELETE, "/api/sessions/permanent-session/permanent", None, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    assert!(!features.store.session_dir("permanent-session").exists());
    assert!(
      messages.lock().unwrap().iter().any(|message| message == "session_deleted_permanently")
    );
  }

  #[tokio::test(flavor = "current_thread")]
  #[ignore = "integration"]
  async fn the_removed_archive_delete_route_answers_405() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    add_task(&features, "removed-delete").await;
    let router = crate::routes::routes(&handles);
    let (status, _) =
      send(&router, Method::DELETE, "/api/sessions/removed-delete", None, None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
  }
}
