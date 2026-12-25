//! The internal routes behind `charliebot slack reply` and `charliebot slack ack`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::channel_service;
use crate::platforms::slack::pictures::check_pictures;
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::thread_entry::{self, ThreadAdapter, ThreadDetail, ThreadReplyError};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::Response;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_services::caller;
use charliebot_session_api::{Handles, SessionRouteState};
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

/// The internal reply path. The `cli` verb builds its request from this name, so a rename here cannot leave the verb
/// posting to a path the router no longer serves.
pub(crate) const REPLY_PATH: &str = "/api/internal/slack/reply";
/// The reply preflight path, which checks idempotency, thread membership and recorded cold-read rounds.
pub(crate) const REPLY_CHECK_PATH: &str = "/api/internal/slack/reply-check";
/// The internal ack path, which the `ack` verb posts to.
pub(crate) const ACK_PATH: &str = "/api/internal/slack/ack";

/// The Slack routes mounted under `/api/internal`.
pub(crate) fn routes(handles: &Arc<Handles>) -> Router {
  Router::new()
    .route(REPLY_PATH, post_only(reply))
    .route(REPLY_CHECK_PATH, post_only(check_reply))
    .route(ACK_PATH, post_only(ack))
    .with_state(SessionRouteState(Arc::clone(handles)))
}

/// Whether the path is one of the Slack internal routes.
pub(crate) fn matches(path: &str) -> bool {
  matches!(path, REPLY_PATH | REPLY_CHECK_PATH | ACK_PATH)
}

/// The field of the reply body that names the message a reply to a whole channel answers (`--thread`).
pub(crate) const THREAD: &str = "thread";
/// The field of the reply body that names the local picture files a reply attaches (`--image`).
pub(crate) const PICTURES: &str = "pictures";

/// The reply body. `thread` may be null, as a reply to a whole channel without a thread names none. `pictures` names
/// the absolute paths of the pictures to attach, and may be empty.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyBody {
  session_id: String,
  text: String,
  thread: Option<String>,
  #[serde(default)]
  pictures: Vec<PathBuf>,
}

/// The ack body: the ids the session has read (`message_ids`), and the thread they are read in (`thread`), which a
/// session that listens to a whole channel names and any other session may leave null.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckBody {
  session_id: String,
  message_ids: Vec<String>,
  thread: Option<String>,
}

async fn reply(State(route): State<SessionRouteState>, request: Request<Body>) -> Response {
  let handles = &route.0;
  let features = &handles.features;
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let _config = match features.config.get() {
    Ok(config) => config,
    Err(error) => {
      return responses::internal_error(responses::CONFIG_ERROR_CLASS, error.to_string());
    }
  };
  let ValidatedJson(ReplyBody { session_id, text, thread, pictures }) =
    match ValidatedJson::from_json(json) {
      Ok(body) => body,
      Err(response) => return *response,
    };
  if let Err(reason) = check_pictures(&pictures) {
    return answer(Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason)));
  }
  let identity = match caller::resolve_caller(&parts.headers, features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let (request_id, run_started_at) =
    match identity.reply_context(&features.store, "slack reply", &session_id, &text) {
      Ok(context) => context,
      Err(response) => return response,
    };
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::lazy(Arc::clone(&handles.features)));
  let agent_session = identity.claims().map(|claims| claims.session_id.as_str());
  let result = thread_entry::post_reply_to_thread(
    &adapter,
    handles,
    &session_id,
    &text,
    thread.as_deref(),
    request_id.as_deref(),
    run_started_at.as_deref(),
    &pictures,
    agent_session,
  )
  .await;
  answer(result)
}

async fn check_reply(State(route): State<SessionRouteState>, request: Request<Body>) -> Response {
  let handles = Arc::clone(&route.0);
  let features = Arc::clone(&handles.features);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::lazy(Arc::clone(&handles.features)));
  channel_service::check_reply_response(
    &features,
    request,
    "slack reply",
    move |session_id, text, thread, request_id| async move {
      thread_entry::check_reply_to_thread(
        &adapter,
        &handles,
        &session_id,
        &text,
        thread.as_deref(),
        request_id.as_deref(),
      )
      .await
    },
  )
  .await
}

async fn ack(State(route): State<SessionRouteState>, request: Request<Body>) -> Response {
  let handles = &route.0;
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(AckBody { session_id, message_ids, thread }) =
    match ValidatedJson::from_json(json) {
      Ok(body) => body,
      Err(response) => return *response,
    };
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::lazy(Arc::clone(&handles.features)));
  answer(
    thread_entry::ack_messages(&adapter, handles, &session_id, thread.as_deref(), &message_ids)
      .await,
  )
}

#[cfg(test)]
async fn execute_reply(
  handles: &Arc<Handles>,
  adapter: &Arc<dyn ThreadAdapter>,
  session_id: &str,
  text: &str,
) -> Result<Value, ThreadReplyError> {
  thread_entry::post_reply_to_thread(
    adapter,
    handles,
    session_id,
    text,
    None,
    None,
    None,
    &[],
    None,
  )
  .await
}

fn answer(result: Result<Value, ThreadReplyError>) -> Response {
  match result {
    Ok(body) => responses::json(StatusCode::OK, &body),
    Err(error) => {
      let detail = match error.detail {
        ThreadDetail::Text(text) => Value::String(text),
        ThreadDetail::Structured(value) => value,
      };
      responses::json(error.status, &json!({"detail": detail}))
    }
  }
}

#[cfg(test)]
mod tests {
  use axum::body::to_bytes;
  use axum::http::{Method, Request as HttpRequest};
  use tower::ServiceExt;

  use super::*;
  use crate::platforms::slack::listener_intake::handle_message;
  use crate::platforms::slack::test_support::{FakeApi, Home};
  use crate::platforms::slack::thread_contract::SLACK;

  #[test]
  fn registers_the_internal_slack_reply_and_ack_paths() {
    assert!(matches("/api/internal/slack/reply"));
    assert!(matches("/api/internal/slack/ack"));
    assert!(!matches("/api/internal/slack"));
  }

  #[tokio::test]
  async fn the_reply_route_forbids_extra_keys_and_validates_field_types() {
    let home = Home::new();
    for (path, body, field) in [
      ("/api/internal/slack/reply", json!({"session_id": "s", "text": "x", "extra": 1}), "extra"),
      ("/api/internal/slack/reply", json!({"session_id": 5, "text": "x"}), "session_id"),
      ("/api/internal/slack/reply", json!({"session_id": "s", "text": "x", "thread": 7}), "thread"),
      (
        "/api/internal/slack/ack",
        json!({"session_id": "s", "message_ids": ["1.0"], "extra": 1}),
        "extra",
      ),
      ("/api/internal/slack/ack", json!({"session_id": "s", "message_ids": "1.0"}), "message_ids"),
    ] {
      let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(path)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
      let response = routes(&home.handles).oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{path} {body}");
      let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
      let body: Value = serde_json::from_slice(&bytes).unwrap();
      assert_eq!(body["detail"][0]["loc"], json!(["body", field]), "{path} {body}");
    }
  }

  #[tokio::test]
  async fn a_stale_thread_refuses_until_the_session_takes_its_messages_and_then_until_a_round_claims_them()
   {
    let home = Home::new();
    let session = home.thread_session("synthetic-slack-session", "1700000000.000100").await;
    home.listen_thread(&session.id, "1700000000.000100", Some("1700000000.000050")).await;
    let api = FakeApi::start(&[]).await;
    let thread = [
      json!({"user": "U_ALLOWED", "ts": "1700000000.000110", "text": "first follow up"}),
      json!({"user": "U_ALLOWED", "bot_id": "B_TEST", "ts": "1700000000.000115", "text": "bot noise"}),
      json!({"user": "U_OTHER", "ts": "1700000000.000120", "text": "lurker"}),
      json!({"user": "U_ALLOWED", "ts": "1700000000.000130", "text": "second follow up"}),
    ];
    api.set_thread_messages(
      thread
        .iter()
        .cloned()
        .chain([json!({"user": "U_ALLOWED", "ts": "1700000000.000050", "text": "summon"})])
        .collect(),
    );
    let features = &home.features;
    let handles = &home.handles;
    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(&api.client)));

    let stale = execute_reply(handles, &adapter, &session.id, "the answer").await.unwrap_err();
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    let ThreadDetail::Structured(detail) = stale.detail else {
      panic!("stale thread has a structured refusal")
    };
    assert_eq!(detail["error"], "stale_thread");
    assert_eq!(
      detail["new_messages"],
      json!([
        {"ts": "1700000000.000110", "user": "U_ALLOWED", "text_preview": "first follow up"},
        {"ts": "1700000000.000115", "user": "U_ALLOWED", "text_preview": "bot noise"},
        {"ts": "1700000000.000120", "user": "U_OTHER", "text_preview": "lurker"},
        {"ts": "1700000000.000130", "user": "U_ALLOWED", "text_preview": "second follow up"}
      ])
    );
    assert!(api.posts().is_empty());

    // The live messages land in the session, each one the listener takes; the reply then waits for a round to claim them.
    for message in &thread {
      let mut event = message.clone();
      event["channel"] = json!("C_TEST");
      event["thread_ts"] = json!("1700000000.000100");
      crate::platforms::slack::listener_intake::handle_message(
        &event,
        Some("T_TEST"),
        handles,
        Arc::clone(&api.client),
      )
      .await
      .unwrap();
    }
    let waiting = execute_reply(handles, &adapter, &session.id, "the answer").await.unwrap_err();
    assert_eq!(waiting.status, StatusCode::PRECONDITION_FAILED);
    let ThreadDetail::Structured(detail) = waiting.detail else {
      panic!("waiting input has a structured refusal")
    };
    assert_eq!(
      detail["new_messages"],
      json!([
        {"ts": "1700000000.000110", "user": "U_ALLOWED", "text_preview": "first follow up"},
        {"ts": "1700000000.000115", "user": "U_ALLOWED", "text_preview": "bot noise"},
        {"ts": "1700000000.000120", "user": "U_OTHER", "text_preview": "lurker"},
        {"ts": "1700000000.000130", "user": "U_ALLOWED", "text_preview": "second follow up"}
      ])
    );
    assert!(api.posts().is_empty());
  }

  const THREAD: &str = "1700000000.000100";
  const FIRST: &str = "1700000000.000110";
  const BOT_NOISE: &str = "1700000000.000115";
  const LURKER: &str = "1700000000.000120";
  const SECOND: &str = "1700000000.000130";

  /// A listened Slack thread whose messages a reply is refused for: two follow-ups, a bot's post, and a lurker's message,
  /// each one the listener takes.
  async fn stale_thread(home: &Home) -> (String, FakeApi, Arc<dyn ThreadAdapter>) {
    let session = home.thread_session("synthetic-slack-session", THREAD).await;
    home.listen_thread(&session.id, THREAD, Some("1700000000.000050")).await;
    home.store_summon(&session.id, THREAD, "1700000000.000050", "U_ALLOWED").await;
    let api = FakeApi::start(&[]).await;
    api.set_thread_messages(vec![
      json!({"user": "U_ALLOWED", "ts": "1700000000.000050", "text": "summon"}),
      json!({"user": "U_ALLOWED", "ts": FIRST, "text": "first follow up"}),
      json!({"user": "U_ALLOWED", "bot_id": "B_TEST", "ts": "1700000000.000115", "text": "bot noise"}),
      json!({"user": "U_OTHER", "ts": LURKER, "text": "lurker"}),
      json!({"user": "U_ALLOWED", "ts": SECOND, "text": "second follow up"}),
    ]);
    let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
    ));
    (session.id, api, adapter)
  }

  fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
  }

  #[tokio::test]
  async fn an_ack_of_the_listed_ids_releases_the_refusal_and_the_resend_posts_in_the_same_round() {
    let home = Home::new();
    let (session_id, api, adapter) = stale_thread(&home).await;
    let handles = &home.handles;
    let refused = execute_reply(handles, &adapter, &session_id, "the answer").await.unwrap_err();
    assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED);
    assert!(api.posts().is_empty());

    let readback = thread_entry::ack_messages(
      &adapter,
      handles,
      &session_id,
      None,
      &ids(&[FIRST, BOT_NOISE, LURKER, SECOND]),
    )
    .await
    .expect("the listed ids ack");
    assert_eq!(readback, json!({"acked": 4, "read_point_ts": SECOND}));

    let resent =
      execute_reply(handles, &adapter, &session_id, "the answer").await.expect("the resend posts");
    assert_eq!(resent["posted"], json!(true));
    assert_eq!(api.posts().len(), 1);
  }

  #[tokio::test]
  async fn a_missing_listed_id_refuses_naming_it_and_a_batch_of_new_ids_acks_in_one_call() {
    let home = Home::new();
    let (session_id, _api, adapter) = stale_thread(&home).await;
    let handles = &home.handles;
    let missing = thread_entry::ack_messages(&adapter, handles, &session_id, None, &ids(&[SECOND]))
      .await
      .unwrap_err();
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(missing.to_string().contains(FIRST), "{missing}");
    let readback = thread_entry::ack_messages(
      &adapter,
      handles,
      &session_id,
      None,
      &ids(&[FIRST, BOT_NOISE, LURKER, SECOND]),
    )
    .await
    .expect("a batch of listed ids acks in one call");
    assert_eq!(readback["acked"], json!(4));
  }

  #[tokio::test]
  async fn an_id_the_judgment_does_not_know_refuses_naming_it() {
    let home = Home::new();
    let (session_id, _api, adapter) = stale_thread(&home).await;
    let unknown = thread_entry::ack_messages(
      &adapter,
      &home.handles,
      &session_id,
      None,
      &ids(&["1700000000.000999"]),
    )
    .await
    .unwrap_err();
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(unknown.to_string().contains("1700000000.000999"), "{unknown}");
  }

  #[tokio::test]
  async fn a_repeated_ack_of_read_ids_changes_nothing() {
    let home = Home::new();
    let (session_id, _api, adapter) = stale_thread(&home).await;
    let handles = &home.handles;
    thread_entry::ack_messages(
      &adapter,
      handles,
      &session_id,
      None,
      &ids(&[FIRST, BOT_NOISE, LURKER, SECOND]),
    )
    .await
    .unwrap();
    let acks = |home: &Home| {
      home.events(&session_id).into_iter().filter(|event| event["type"] == "slack_ack").count()
    };
    let before = acks(&home);
    let again = thread_entry::ack_messages(
      &adapter,
      handles,
      &session_id,
      None,
      &ids(&[FIRST, BOT_NOISE, LURKER, SECOND]),
    )
    .await
    .expect("a repeated ack succeeds");
    assert_eq!(again, json!({"acked": 4, "read_point_ts": SECOND}));
    assert_eq!(acks(&home), before);
    assert_eq!(home.read_point(THREAD), Some(SECOND.to_string()));
  }

  #[tokio::test]
  async fn a_stale_refusal_records_only_the_refusal_and_arms_no_wake() {
    let home = Home::new();
    let (session_id, api, adapter) = stale_thread(&home).await;
    let before = home.events(&session_id).len();
    execute_reply(&home.handles, &adapter, &session_id, "the answer").await.unwrap_err();
    assert!(api.posts().is_empty());
    let events = home.events(&session_id);
    assert_eq!(events.len(), before + 1, "the refusal is the session's one new record");
    assert_eq!(events[before]["type"], charliebot_core::event_types::ASSISTANT_ERROR);
    assert_eq!(home.pending_follow_wakes(&SLACK, &session_id).await, 0);
  }

  #[tokio::test]
  async fn an_answered_message_missing_from_the_read_is_refused_by_name_and_posts_nothing() {
    let home = Home::new();
    let session = home.thread_session("synthetic-slack-session", THREAD).await;
    home.store_summon(&session.id, THREAD, "1700000000.000060", "U_ALLOWED").await;
    let api = FakeApi::start(&[]).await;
    // The read holds only an older message: the summon the session answers is not in it.
    api.set_thread_messages(vec![
      json!({"user": "U_ALLOWED", "ts": "1700000000.000010", "text": "earlier"}),
    ]);
    let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
    ));

    let refused =
      execute_reply(&home.handles, &adapter, &session.id, "the answer").await.unwrap_err();

    assert_eq!(refused.status, StatusCode::CONFLICT);
    let ThreadDetail::Structured(detail) = &refused.detail else {
      panic!("the refusal names its code: {refused}")
    };
    assert_eq!(detail["error"], "answered_message_missing");
    assert!(
      detail["message"].as_str().is_some_and(|message| message.contains("1700000000.000060")),
      "{refused}"
    );
    assert!(api.posts().is_empty(), "no reply reaches Slack");
  }

  #[tokio::test]
  async fn a_follow_up_stored_and_unclaimed_is_released_by_its_ack_and_keeps_its_wake() {
    let home = Home::new();
    let session = home.thread_session("synthetic-slack-session", THREAD).await;
    home.listen_thread(&session.id, THREAD, Some("1700000000.000050")).await;
    let api = FakeApi::start(&[]).await;
    api.set_thread_messages(vec![
      json!({"user": "U_ALLOWED", "ts": "1700000000.000050", "text": "summon"}),
      json!({"user": "U_ALLOWED", "ts": FIRST, "text": "first follow up"}),
    ]);
    let features = &home.features;
    let handles = &home.handles;
    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(&api.client)));
    // The follow-up arrives in the listened thread and is stored; no round has claimed it.
    let event = json!({"type": "message", "channel": "C_TEST", "user": "U_ALLOWED", "thread_ts": THREAD, "ts": FIRST});
    let stored =
      handle_message(&event, Some("T_TEST"), handles, Arc::clone(&api.client)).await.unwrap();
    assert_eq!(stored.as_deref(), Some(session.id.as_str()));

    let refused = execute_reply(handles, &adapter, &session.id, "the answer").await.unwrap_err();
    assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED);
    assert!(refused.to_string().contains(FIRST), "{refused}");
    assert!(api.posts().is_empty());

    let readback = thread_entry::ack_messages(&adapter, handles, &session.id, None, &ids(&[FIRST]))
      .await
      .expect("the stored id acks");
    assert_eq!(readback["acked"], json!(1));

    execute_reply(handles, &adapter, &session.id, "the answer").await.expect("the resend posts");
    assert_eq!(api.posts().len(), 1);
    let triggers = handles.triggers.clone();
    assert_eq!(
      triggers.list_triggers(&session.id).await.unwrap().len(),
      1,
      "the follow wake stays armed"
    );
  }

  /// One agent run sends one request id for one text, whichever threads it names.
  #[tokio::test]
  async fn one_request_id_posts_once_in_each_thread_it_is_sent_to() {
    const OTHER: &str = "1700000000.000200";
    let home = Home::new();
    let session = home.thread_session("two-threads", THREAD).await;
    for thread in [THREAD, OTHER] {
      home.listen_thread(&session.id, thread, Some(OTHER)).await;
    }
    let api = FakeApi::start(&[]).await;
    api.set_thread_messages(
      [THREAD, OTHER].map(|ts| json!({"user": "U_ALLOWED", "ts": ts, "text": "root"})).to_vec(),
    );
    let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
    ));
    let send = async |thread: &str| {
      thread_entry::post_reply_to_thread(
        &adapter,
        &home.handles,
        &session.id,
        "the answer",
        Some(thread),
        Some("reply-run"),
        None,
        &[],
        None,
      )
      .await
      .unwrap()
    };

    send(THREAD).await;
    let check = thread_entry::check_reply_to_thread(
      &adapter,
      &home.handles,
      &session.id,
      "the answer",
      Some(OTHER),
      Some("reply-run"),
    )
    .await
    .unwrap();
    assert_eq!(check.get("posted"), None, "{check}");
    assert_eq!(send(OTHER).await["posted"], true);
    send(THREAD).await;

    let threads: Vec<Value> = api.posts().iter().map(|post| post["thread_ts"].clone()).collect();
    assert_eq!(threads, [json!(THREAD), json!(OTHER)]);
  }

  /// A session with one thread sends the same reply whether or not it names the thread. An event a release stored under
  /// the request id alone counts for the thread it records, and for no other.
  #[tokio::test]
  async fn a_repeat_to_one_thread_posts_once_named_or_not_and_over_an_older_event() {
    let home = Home::new();
    let session = home.thread_session("one-thread", THREAD).await;
    home.listen_thread(&session.id, THREAD, Some(THREAD)).await;
    let api = FakeApi::start(&[]).await;
    api.set_thread_messages(vec![json!({"user": "U_ALLOWED", "ts": THREAD, "text": "root"})]);
    let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
    ));
    let send = async |thread: Option<&str>, request_id: &str| {
      thread_entry::post_reply_to_thread(
        &adapter,
        &home.handles,
        &session.id,
        "the answer",
        thread,
        Some(request_id),
        None,
        &[],
        None,
      )
      .await
      .unwrap()
    };

    send(Some(THREAD), "reply-run").await;
    send(None, "reply-run").await;
    assert_eq!(api.posts().len(), 1);

    home
      .append(
        &session.id,
        json!({
          "id": charliebot_store::control_events::stable_request_event_id(&session.id, "old-run"),
          "request_id": "old-run",
          "type": SLACK.reply_event_type,
          "content": "the answer",
          (SLACK.reply_event_type): {"chars": 10, "chunks": 1, (crate::thread_event::REPLY_THREAD): THREAD},
        }),
      )
      .await;
    send(None, "old-run").await;
    assert_eq!(api.posts().len(), 1);
  }
}
