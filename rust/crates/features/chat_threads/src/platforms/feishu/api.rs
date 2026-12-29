//! The internal Feishu routes behind `charliebot feishu reply`, `read`, `download` and `check`.
//! Each body is validated before the handler runs, so a malformed request answers 422 whatever the session is. A
//! refusal of the handler answers its status with `{"detail": ...}`, and an unhandled failure answers 500.

use std::sync::Arc;

use crate::channel_service::{self, CheckBody, reply_response};
use crate::thread_entry::ThreadReplyError;
use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use charliebot_cli_common::channel_verb::{
  READ_LIMIT_DEFAULT, READ_LIMIT_MAX, READ_LIMIT_MIN, ReplyBody,
};
use charliebot_compat::choices;
use charliebot_compat::extract::{ValidatedJson, between_non_null, non_null};
use charliebot_compat::routing::post_only;
use charliebot_session_api::Handles;
use http::StatusCode;
use serde::Deserialize;

use crate::platforms::feishu::adapter::Bot;
use crate::platforms::feishu::client::BASE_URL;
use crate::platforms::feishu::fields::{
  DOWNLOAD_KINDS, READ_MODE_CHAT, READ_MODE_TOPIC, READ_MODES,
};

choices!(ReadMode = READ_MODES);
choices!(DownloadKind = DOWNLOAD_KINDS);

/// The read request's fields: the calling session, window size, and optional read mode parameters.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadBody {
  session_id: String,
  #[serde(default, deserialize_with = "between_non_null::<READ_LIMIT_MIN, READ_LIMIT_MAX, _>")]
  limit: Option<i64>,
  #[serde(default, deserialize_with = "ReadMode::optional")]
  mode: Option<String>,
  #[serde(default, deserialize_with = "non_null")]
  topic_id: Option<String>,
  #[serde(default, deserialize_with = "non_null")]
  page: Option<String>,
  #[serde(default, deserialize_with = "non_null")]
  thread: Option<String>,
}

/// The download request's fields: the calling session's id, the message and resource keys, the kind, and the output
/// path.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadBody {
  session_id: String,
  message_id: String,
  file_key: String,
  #[serde(deserialize_with = "DownloadKind::text")]
  kind: String,
  output: String,
  #[serde(default, deserialize_with = "non_null")]
  thread: Option<String>,
}

/// The four internal route paths. The `cli` verbs build their requests from these names, so a rename here cannot
/// leave a verb posting to a path the router no longer serves.
pub(crate) const REPLY_PATH: &str = "/api/internal/feishu/reply";
pub(crate) const REPLY_CHECK_PATH: &str = "/api/internal/feishu/reply-check";
pub(crate) const READ_PATH: &str = "/api/internal/feishu/read";
pub(crate) const DOWNLOAD_PATH: &str = "/api/internal/feishu/download";
pub(crate) const CHECK_PATH: &str = "/api/internal/feishu/check";

/// The route table on Feishu's Open API base.
pub fn routes(handles: &Arc<Handles>) -> Router {
  routes_at(handles, BASE_URL)
}

/// The route table with the Open API base `base_url`. The tests point it at a loopback fake.
pub fn routes_at(handles: &Arc<Handles>, base_url: &str) -> Router {
  Router::new()
    .route(REPLY_PATH, post_only(post_reply))
    .route(REPLY_CHECK_PATH, post_only(check_reply))
    .route(READ_PATH, post_only(post_read))
    .route(DOWNLOAD_PATH, post_only(post_download))
    .route(CHECK_PATH, post_only(post_check))
    .with_state(Bot::new(Arc::clone(handles), base_url))
}

/// Whether a path is one of the Feishu routes, whatever the method (the trailing-slash redirect asks this).
pub fn matches(path: &str) -> bool {
  matches!(path, REPLY_PATH | REPLY_CHECK_PATH | READ_PATH | DOWNLOAD_PATH | CHECK_PATH)
}

async fn check_reply(
  State(bot): State<Bot>,
  headers: HeaderMap,
  ValidatedJson(body): ValidatedJson<ReplyBody>,
) -> Response {
  let features = Arc::clone(&bot.handles.features);
  let adapter = bot.adapter();
  let handles = Arc::clone(&bot.handles);
  channel_service::check_reply_response(
    &features,
    &headers,
    body,
    "feishu reply",
    move |session_id, text, thread, request_id| async move {
      crate::thread_entry::check_reply_to_thread(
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

/// The reply route (`POST /api/internal/feishu/reply`): checks the thread is fresh, then posts the text to it.
async fn post_reply(
  State(bot): State<Bot>,
  headers: HeaderMap,
  ValidatedJson(body): ValidatedJson<ReplyBody>,
) -> Response {
  let features = Arc::clone(&bot.handles.features);
  channel_service::post_reply_response(
    &features,
    &headers,
    body,
    "feishu reply",
    move |session_id, text, thread, request_id, run_started_at, agent_session| async move {
      bot
        .post_reply_with_caller_context(
          &session_id,
          &text,
          thread.as_deref(),
          request_id.as_deref(),
          run_started_at.as_deref(),
          agent_session.as_deref(),
        )
        .await
    },
  )
  .await
}

/// The read route (`POST /api/internal/feishu/read`): the session's topic or one of its read-only group views.
async fn post_read(
  State(bot): State<Bot>,
  ValidatedJson(body): ValidatedJson<ReadBody>,
) -> Response {
  let limit = body.limit.unwrap_or(READ_LIMIT_DEFAULT) as usize;
  let page = body.page.as_deref();
  let thread = body.thread.as_deref();
  let result = match (body.mode.as_deref(), body.topic_id.as_deref(), page) {
    (None, None, None) => bot.read_thread(&body.session_id, thread, limit).await,
    (Some(READ_MODE_CHAT), None, page) => {
      bot.read_chat(&body.session_id, thread, limit, page).await
    }
    (Some(READ_MODE_TOPIC), Some(thread_id), page) => {
      bot.read_topic(&body.session_id, thread, thread_id, limit, page).await
    }
    _ => Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "read mode parameters do not match the selected mode",
    )),
  };
  reply_response(result)
}

/// The download route (`POST /api/internal/feishu/download`): writes one image or file from the session's group into
/// the session directory.
async fn post_download(
  State(bot): State<Bot>,
  ValidatedJson(body): ValidatedJson<DownloadBody>,
) -> Response {
  reply_response(
    bot
      .download(
        &body.session_id,
        body.thread.as_deref(),
        &body.message_id,
        &body.file_key,
        &body.kind,
        &body.output,
      )
      .await,
  )
}

/// The check route (`POST /api/internal/feishu/check`): the app's setup.
async fn post_check(State(bot): State<Bot>, _: ValidatedJson<CheckBody>) -> Response {
  reply_response(bot.check_setup().await)
}
