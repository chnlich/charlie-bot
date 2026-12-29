//! The shared service of the chat channels: the `Service` lifecycle over the entrypoint tasks (one gateway listener
//! task plus the boot backfill task), the reply routes, and the answer a refused thread entry gets on the internal
//! routes. A channel's crate keeps its configuration gate and route paths. The lifecycle, the task bookkeeping, the
//! reply routes and the answer shape live here.

use std::future::Future;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_cli_common::channel_verb::ReplyBody;
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::responses;
use charliebot_core::credentials::Credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_services::caller_identity::CallerIdentity;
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
use crate::reply_event::MESSAGE_ID;
use crate::thread_entry::{self, ThreadAdapter, ThreadDetail, ThreadReplyError, spawn_logged};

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

/// The caller of a channel's reply route, the request id it answers and when its run started, resolved under `verb`.
#[allow(clippy::result_large_err)]
pub(crate) fn reply_caller(
  features: &FeatureContext,
  headers: &HeaderMap,
  verb: &str,
  session_id: &str,
  text: &str,
) -> Result<(CallerIdentity, Option<String>, Option<String>), Response> {
  let identity = caller::resolve_caller(headers, features)?;
  let (request_id, run_started_at) =
    identity.reply_context(&features.store, verb, session_id, text)?;
  Ok((identity, request_id, run_started_at))
}

/// What one channel supplies to the reply routes, [`check_reply`] and [`post_reply`].
pub trait ReplyBot: Clone + Send + Sync + 'static {
  /// The CLI verb the caller's reply context is resolved under.
  const VERB: &'static str;
  /// Whether the channel's replies open a new group message (`chat` in the reply body). A route of a channel whose
  /// replies do not refuses the field.
  const TAKES_CHAT: bool = false;

  fn handles(&self) -> &Arc<Handles>;

  /// A fresh adapter for one request.
  fn adapter(&self) -> Arc<dyn ThreadAdapter>;

  /// What the channel records after a reply to `thread` is posted.
  fn after_reply(
    &self,
    _session_id: &str,
    _thread: Option<&str>,
  ) -> impl Future<Output = Result<(), ThreadReplyError>> + Send {
    async { Ok(()) }
  }

  /// Post `text` into the session's thread, bound to the verified caller's run request, and return the readback the CLI
  /// prints. `agent_session` is the calling agent's own session, None for another caller.
  fn post_reply_with_caller_context(
    &self,
    session_id: &str,
    text: &str,
    thread: Option<&str>,
    request_id: Option<&str>,
    run_started_at: Option<&str>,
    agent_session: Option<&str>,
  ) -> impl Future<Output = Result<Value, ThreadReplyError>> + Send {
    async move {
      let readback = thread_entry::post_reply_to_thread(
        &self.adapter(),
        self.handles(),
        session_id,
        text,
        thread,
        request_id,
        run_started_at,
        &[],
        agent_session,
      )
      .await?;
      self.after_reply(session_id, thread).await?;
      Ok(readback)
    }
  }

  /// Post `text` as a new message in the main chat of the group `chat` and register the session as the listener of its
  /// thread (`thread_entry::post_new_message`), then record what follows a reply in that thread.
  fn post_new_message_with_caller_context(
    &self,
    request: thread_entry::Request<'_>,
    chat: &str,
  ) -> impl Future<Output = Result<Value, ThreadReplyError>> + Send {
    async move {
      let readback =
        thread_entry::post_new_message(&self.adapter(), self.handles(), request, chat).await?;
      let posted = readback[MESSAGE_ID].as_str().map(str::to_string);
      self.after_reply(request.session_id, posted.as_deref()).await?;
      Ok(readback)
    }
  }
}

/// The refusal of `chat` on a channel whose replies open no group message: the field is unknown to it.
fn refuse_chat<B: ReplyBot>(chat: Option<&str>) -> Option<Response> {
  (chat.is_some() && !B::TAKES_CHAT).then(|| {
    responses::json(
      StatusCode::UNPROCESSABLE_ENTITY,
      &json!({"detail": format!("`{}` takes no chat field", B::VERB)}),
    )
  })
}

/// A channel's reply route: checks the thread is fresh, then posts the text to it.
pub(crate) async fn post_reply<B: ReplyBot>(
  State(bot): State<B>,
  headers: HeaderMap,
  ValidatedJson(ReplyBody { session_id, text, thread, chat }): ValidatedJson<ReplyBody>,
) -> Response {
  if let Some(response) = refuse_chat::<B>(chat.as_deref()) {
    return response;
  }
  let features = &bot.handles().features;
  let (identity, request_id, run_started_at) =
    match reply_caller(features, &headers, B::VERB, &session_id, &text) {
      Ok(caller) => caller,
      Err(response) => return response,
    };
  let request = thread_entry::Request {
    session_id: &session_id,
    text: &text,
    request_id: request_id.as_deref(),
    run_started_at: run_started_at.as_deref(),
    agent_session: identity.session_id(),
  };
  reply_response(match (chat.as_deref(), thread.as_deref()) {
    (Some(chat), None) => bot.post_new_message_with_caller_context(request, chat).await,
    (Some(_), Some(_)) => Err(chat_and_thread()),
    (None, thread) => {
      bot
        .post_reply_with_caller_context(
          &session_id,
          &text,
          thread,
          request.request_id,
          request.run_started_at,
          request.agent_session,
        )
        .await
    }
  })
}

/// The refusal of a reply body that names both a thread and a group.
fn chat_and_thread() -> ThreadReplyError {
  ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "chat and thread exclude each other")
}

/// A channel's reply read check: resolves the same caller context as the post route, then asks whether a current-turn
/// read is required before the reply is sent.
pub(crate) async fn check_reply<B: ReplyBot>(
  State(bot): State<B>,
  headers: HeaderMap,
  ValidatedJson(ReplyBody { session_id, text, thread, chat }): ValidatedJson<ReplyBody>,
) -> Response {
  if let Some(response) = refuse_chat::<B>(chat.as_deref()) {
    return response;
  }
  if chat.is_some() && thread.is_some() {
    return reply_response(Err(chat_and_thread()));
  }
  let handles = bot.handles();
  let (_, request_id, _) =
    match reply_caller(&handles.features, &headers, B::VERB, &session_id, &text) {
      Ok(caller) => caller,
      Err(response) => return response,
    };
  reply_response(
    thread_entry::check_reply_to_thread(
      &bot.adapter(),
      handles,
      &session_id,
      &text,
      thread.as_deref(),
      chat.as_deref(),
      request_id.as_deref(),
    )
    .await,
  )
}

/// The check route's request model: the request carries no fields. The Discord and Feishu routes mount the same check
/// over their own bot, so the model lives here.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckBody {}

#[cfg(test)]
mod tests {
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
  #[ignore = "integration"]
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
