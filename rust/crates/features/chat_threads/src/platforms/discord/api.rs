//! The internal Discord routes behind `charliebot discord reply`, `read` and `check`.
//! Each body is validated before the handler runs, so a malformed request answers 422 whatever the session is. A
//! refusal of the handler answers its status with `{"detail": ...}`, and an unhandled failure answers 500.

use std::sync::Arc;

use crate::channel_service::{self, CheckBody, reply_response};
use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use charliebot_cli_common::channel_verb::{
  READ_LIMIT_DEFAULT, READ_LIMIT_MAX, READ_LIMIT_MIN, ReplyBody,
};
use charliebot_compat::extract::{ValidatedJson, between_non_null};
use charliebot_compat::routing::post_only;
use charliebot_session_api::Handles;
use serde::Deserialize;

use crate::platforms::discord::discord_client::BASE_URL;
use crate::platforms::discord::discord_listener::Bot;

/// `DiscordReadRequest`: the calling session's id, an optional channel link, an optional earlier-history cursor, and
/// the window size.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadBody {
  session_id: String,
  url: Option<String>,
  before: Option<String>,
  thread: Option<String>,
  #[serde(default, deserialize_with = "between_non_null::<READ_LIMIT_MIN, READ_LIMIT_MAX, _>")]
  limit: Option<i64>,
}

/// The three internal route paths. The `cli` verbs build their requests from these names, so a rename here cannot
/// leave a verb posting to a path the router no longer serves.
pub(crate) const REPLY_PATH: &str = "/api/internal/discord/reply";
pub(crate) const REPLY_CHECK_PATH: &str = "/api/internal/discord/reply-check";
pub(crate) const READ_PATH: &str = "/api/internal/discord/read";
pub(crate) const CHECK_PATH: &str = "/api/internal/discord/check";

/// The route table on Discord's REST base.
pub fn routes(handles: &Arc<Handles>) -> Router {
  routes_at(handles, BASE_URL)
}

/// The route table with the REST base `base_url`. The tests point it at a loopback fake.
pub fn routes_at(handles: &Arc<Handles>, base_url: &str) -> Router {
  Router::new()
    .route(REPLY_PATH, post_only(post_reply))
    .route(REPLY_CHECK_PATH, post_only(check_reply))
    .route(READ_PATH, post_only(post_read))
    .route(CHECK_PATH, post_only(post_check))
    .with_state(Bot::new(Arc::clone(handles), base_url))
}

/// Whether a path is one of the Discord routes, whatever the method (the trailing-slash redirect asks this).
pub fn matches(path: &str) -> bool {
  matches!(path, REPLY_PATH | REPLY_CHECK_PATH | READ_PATH | CHECK_PATH)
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
    "discord reply",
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

/// `POST /api/internal/discord/reply`: checks the thread is fresh, then posts the text to it.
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
    "discord reply",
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

/// `POST /api/internal/discord/read`: the session's own thread, or the channel the link names.
async fn post_read(
  State(bot): State<Bot>,
  ValidatedJson(body): ValidatedJson<ReadBody>,
) -> Response {
  let limit = body.limit.unwrap_or(READ_LIMIT_DEFAULT) as usize;
  reply_response(
    bot
      .read_thread(
        &body.session_id,
        body.url.as_deref(),
        body.before.as_deref(),
        body.thread.as_deref(),
        limit,
      )
      .await,
  )
}

/// `POST /api/internal/discord/check`: the bot token's setup.
async fn post_check(State(bot): State<Bot>, _: ValidatedJson<CheckBody>) -> Response {
  reply_response(bot.check_setup().await)
}
