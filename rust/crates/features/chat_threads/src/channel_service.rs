//! The shared service of the chat channels: the `Service` lifecycle over the entrypoint tasks (one gateway listener
//! task plus the boot backfill task), and the answer a refused thread entry gets on the internal routes. A channel's
//! crate keeps its configuration gate and route paths. The lifecycle, the task bookkeeping and the answer shape live
//! here.

use std::future::Future;
use std::marker::PhantomData;
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use charliebot_cli_common::channel_verb::ReplyBody;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_core::credentials::Credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_services::{FeatureContext, Late, caller};
use charliebot_session_api::Handles;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::backfill::run_backfill;
use crate::driver::ChannelDriver;
use crate::thread_entry::{ThreadDetail, ThreadReplyError, spawn_logged};

/// One chat channel's entrypoint tasks: the gateway listener and the boot backfill.
///
/// `Service::start` launches nothing and logs `<channel>_entrypoint_off` unless the channel's settings allow it. A
/// started service runs its tasks as `<channel>-listener` and `<channel>-backfill` and logs
/// `<channel>_entrypoint_started`. `Service::stop` cancels what `start` launched, and returns at once for a service
/// that never started.
pub struct ChannelService<D: ChannelDriver> {
  channel: &'static str,
  handles: Late<Handles>,
  listener_task: Mutex<Option<JoinHandle<()>>>,
  backfill_task: Mutex<Option<JoinHandle<()>>>,
  driver: PhantomData<fn() -> D>,
}

impl<D: ChannelDriver> ChannelService<D> {
  /// The service of channel `D` over the handle bundle its listener and backfill read.
  pub fn new(handles: Late<Handles>) -> Self {
    Self {
      channel: D::NAME,
      handles,
      listener_task: Mutex::new(None),
      backfill_task: Mutex::new(None),
      driver: PhantomData,
    }
  }
}

impl<D: ChannelDriver> Service for ChannelService<D> {
  fn name(&self) -> &'static str {
    D::SERVICE_NAME
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let configured = D::configured(&ctx.features)?;
      self.start_tasks(ctx, configured);
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { self.stop_tasks().await })
  }
}

impl<D: ChannelDriver> ChannelService<D> {
  /// Launch the listener and the backfill when the channel is configured.
  fn start_tasks(&self, ctx: ServiceContext, configured: bool) {
    if !configured {
      tracing::info!(event = %format!("{}_entrypoint_off", self.channel));
      return;
    }
    let listener_handles = self.handles.get();
    let listener_task = spawn_logged(format!("{}-listener", self.channel), async move {
      readable(&listener_handles.features.credentials, D::NAME, D::LISTENER_CREDENTIALS).await;
      D::run_listener(listener_handles).await
    });
    let backfill_handles = self.handles.get();
    let backfill = run_backfill(
      ctx.recovery_done,
      move || async move {
        let features = &backfill_handles.features;
        readable(&features.credentials, D::NAME, D::LISTENER_CREDENTIALS).await;
        D::backfill_lost_summons(backfill_handles).await
      },
      self.channel,
    );
    let backfill_task = spawn_logged(format!("{}-backfill", self.channel), backfill);
    *self.listener_task.lock().expect("the listener task slot is never poisoned") =
      Some(listener_task);
    *self.backfill_task.lock().expect("the backfill task slot is never poisoned") =
      Some(backfill_task);
    tracing::info!(event = %format!("{}_entrypoint_started", self.channel));
  }

  /// Cancel the listener and the backfill, and wait until both have stopped.
  async fn stop_tasks(&self) -> anyhow::Result<()> {
    let listener =
      self.listener_task.lock().expect("the listener task slot is never poisoned").take();
    let backfill =
      self.backfill_task.lock().expect("the backfill task slot is never poisoned").take();
    if let Some(task) = listener {
      cancel_and_wait(task).await?;
    }
    if let Some(task) = backfill {
      cancel_and_wait(task).await?;
    }
    Ok(())
  }
}

/// How often a waiting listener looks at its credentials again.
const CREDENTIAL_WAIT: Duration = Duration::from_secs(1);

/// Return once each of `section`'s `keys` can be read. A referenced token that 1Password cannot give yet holds its
/// listener here, so it connects without a restart once the server has it.
async fn readable(credentials: &HotReload<Credentials>, section: &str, keys: &[&str]) {
  let mut reported = false;
  loop {
    // A file that does not load is the listener's own error to report.
    let Ok(loaded) = credentials.get() else { return };
    let Some(unreadable) = keys.iter().find_map(|key| loaded.get(section, key).err()) else {
      return;
    };
    if !reported {
      tracing::error!(event = %format!("{section}_entrypoint_waits_for_credential"), error = %unreadable);
      reported = true;
    }
    tokio::time::sleep(CREDENTIAL_WAIT).await;
  }
}

/// The answer of an internal channel route: the readback with 200, a refusal with its status and `{"detail": ...}`,
/// or the unhandled failure's 500. The Discord and Feishu routes both return [`ThreadReplyError`] and answer this
/// shape, so it lives beside the error's owner. The Slack routes keep their own answer, whose 500 carries the
/// refusal's detail as JSON instead of logging it.
pub fn reply_response(result: Result<Value, ThreadReplyError>) -> Response {
  match result {
    Ok(body) => responses::json(StatusCode::OK, &body),
    Err(error) if error.status == StatusCode::INTERNAL_SERVER_ERROR => {
      responses::internal_error("RuntimeError", error.to_string())
    }
    Err(ThreadReplyError { status, detail }) => {
      let detail = match detail {
        ThreadDetail::Text(text) => Value::String(text),
        ThreadDetail::Structured(value) => value,
      };
      responses::json(status, &json!({"detail": detail}))
    }
  }
}

/// The answer of a channel's reply route: reads and validates the body as [`ReplyBody`], resolves the caller's
/// reply context under `verb`, calls `post` with `(session_id, text, thread, request_id, run_started_at,
/// agent_session)` (the last is the calling agent's own session, None for another caller), and answers through
/// [`reply_response`]. The Discord and Feishu reply routes share this request flow and answer shape, so the handler
/// body lives here.
pub async fn post_reply_response<F, Fut>(
  features: &FeatureContext,
  request: Request<Body>,
  verb: &str,
  post: F,
) -> Response
where
  F: FnOnce(String, String, Option<String>, Option<String>, Option<String>, Option<String>) -> Fut,
  Fut: Future<Output = Result<Value, ThreadReplyError>>,
{
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(ReplyBody { session_id, text, thread }) = match ValidatedJson::from_json(json) {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let identity = match caller::resolve_caller(&parts.headers, features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let (request_id, run_started_at) =
    match identity.reply_context(&features.store, verb, &session_id, &text) {
      Ok(context) => context,
      Err(response) => return response,
    };
  let agent_session = identity.session_id().map(str::to_string);
  reply_response(post(session_id, text, thread, request_id, run_started_at, agent_session).await)
}

/// The answer of a reply's read check: resolve the same caller context as the post route, then ask whether a current-turn
/// read is required before the reply is sent.
pub async fn check_reply_response<F, Fut>(
  features: &FeatureContext,
  request: Request<Body>,
  verb: &str,
  check: F,
) -> Response
where
  F: FnOnce(String, String, Option<String>, Option<String>) -> Fut,
  Fut: Future<Output = Result<Value, ThreadReplyError>>,
{
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(ReplyBody { session_id, text, thread }) = match ValidatedJson::from_json(json) {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let identity = match caller::resolve_caller(&parts.headers, features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let (request_id, _) = match identity.reply_context(&features.store, verb, &session_id, &text) {
    Ok(context) => context,
    Err(response) => return response,
  };
  reply_response(check(session_id, text, thread, request_id).await)
}

/// The check route's request model: the request carries no fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckBody {}

/// The answer of a channel's check route: the request's body must carry no fields, then `check`'s result answers
/// through [`reply_response`]. The Discord and Feishu routes mount the same check over their own bot, so the body model
/// and the handler body live here.
pub async fn check_response(
  request: Request<Body>,
  check: impl Future<Output = Result<Value, ThreadReplyError>>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  if let Err(response) = ValidatedJson::<CheckBody>::from_json(json) {
    return *response;
  }
  reply_response(check.await)
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::config::CREDENTIALS_FILENAME;
  use charliebot_core::credentials::{generation, load_credentials, serve_with};
  use charliebot_shell_harness::write_executable;

  use super::*;
  use crate::platforms::discord::driver::DiscordDriver;
  use crate::platforms::feishu::driver::FeishuDriver;
  use crate::platforms::slack::driver::SlackDriver;

  /// A listener whose tokens cannot be read at its start goes on once the server has them, without a restart, for each
  /// channel's credential keys.
  #[tokio::test]
  async fn a_listener_waits_for_its_referenced_tokens_and_then_goes_on() {
    for (section, keys) in [
      (SlackDriver::NAME, SlackDriver::LISTENER_CREDENTIALS),
      (DiscordDriver::NAME, DiscordDriver::LISTENER_CREDENTIALS),
      (FeishuDriver::NAME, FeishuDriver::LISTENER_CREDENTIALS),
    ] {
      let home = tempfile::tempdir().unwrap();
      let op = home.path().join("op");
      let value = home.path().join("value");
      write_executable(&op, format!("#!/bin/sh\nexec cat {}\n", value.display()));
      let entries: String =
        keys.iter().map(|key| format!("  {key}: op://Vault/{section}/{key}\n")).collect();
      std::fs::write(
        home.path().join(CREDENTIALS_FILENAME),
        format!("onepassword:\n  service_account_token: synthetic\n{section}:\n{entries}"),
      )
      .unwrap();
      serve_with(home.path(), &op, Duration::from_millis(200)).unwrap();
      let path = home.path().to_path_buf();
      let version = path.clone();
      let credentials = Arc::new(HotReload::with_version(
        path.join(CREDENTIALS_FILENAME),
        "credentials_reload_failed",
        Box::new(move || generation(&version)),
        Box::new(move || load_credentials(&path)),
      ));

      let waiting = tokio::spawn({
        let credentials = Arc::clone(&credentials);
        async move { readable(&credentials, section, keys).await }
      });
      tokio::time::sleep(Duration::from_millis(100)).await;
      assert!(!waiting.is_finished(), "{section}: the listener waits while op fails");
      std::fs::write(&value, "synthetic-token").unwrap();
      tokio::time::timeout(Duration::from_secs(20), waiting).await.unwrap().unwrap();
    }
  }
}
