//! The Slack draft platform: `auth.test` for the sending user, `conversations.open` for a DM or group DM, then one
//! `slack_send_message` call at Slack's MCP server with the registered body as markdown (`mcp_markdown`).
//!
//! Every call authenticates with `slack.user_token`. A DM or group DM opens the conversation first. A thread reply
//! carries `thread_ts`. The sender never retries and never falls back to `chat.postMessage` or the bot token. A send
//! is `rejected` only when nothing can have been posted, and `unknown` otherwise.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::credentials::Credentials;
use charliebot_core::event_types::{AI_AUTO_REPLY_PREFIX, without_ai_auto_reply_prefix};
use charliebot_core::hot_reload::HotReload;
use charliebot_services::draft::{
  AnswerVerdict, DraftContext, DraftDisplay, DraftPlatform, DraftPlatformFactory, DraftSendFailure,
  DraftSent, Held,
};
use charliebot_store::Store;
use futures_util::future::BoxFuture;
use http::header;
use reqwest::Client;
use serde_json::{Value, json};

use crate::platforms::slack::answer_check;
use crate::platforms::slack::auto_reply::read_counts;
use crate::platforms::slack::auto_reply::reader::SlackReader;
use crate::platforms::slack::auto_reply::ts::SlackTs;
use crate::platforms::slack::config::NAME;
use crate::platforms::slack::config::require_credential;
use crate::platforms::slack::draft_display::{self, NameReader};
use crate::platforms::slack::draft_target;
use crate::platforms::slack::mcp_markdown;
use crate::platforms::slack::mcp_send::{self, MESSAGE_LIMIT};
use crate::platforms::slack::reply_line;
use crate::platforms::slack::slack_client::{
  API_BASE, AUTH_TEST, CONVERSATIONS_OPEN, SlackClient, THREAD_TS, USERS,
};
use crate::platforms::slack::token::{self, MCP_URL, TokenKind};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The Slack platform's sender, built for one send from the live credentials.
pub struct SlackDraftSender {
  http: Client,
  api_base: String,
  mcp_url: String,
  token: String,
  timeout: Duration,
}

impl SlackDraftSender {
  /// The sender built from the live Slack user token, over a fresh HTTP client.
  pub fn from_context(
    context: &DraftContext,
    api_base: &str,
    mcp_url: &str,
  ) -> anyhow::Result<Self> {
    let credentials = context.credentials.get()?;
    let token =
      crate::platforms::slack::config::require_credential(&credentials, TokenKind::User.key())?;
    let http = http_client::client(&Settings::from_env())?;
    Ok(Self::with_client(http, api_base.to_string(), mcp_url.to_string(), token, REQUEST_TIMEOUT))
  }

  /// The sender built over an injected client and base URL.
  pub fn with_client(
    http: Client,
    api_base: String,
    mcp_url: String,
    token: String,
    timeout: Duration,
  ) -> Self {
    Self { http, api_base, mcp_url, token, timeout }
  }

  /// The send of `body` to the target, shown to readers as registered.
  ///
  /// The length is checked before any call. `auth.test` runs first, so a missing or refused user-token scope fails
  /// before a DM is opened or a message posts.
  pub async fn send(&self, target: &Value, body: &str) -> Result<DraftSent, DraftSendFailure> {
    let message = mcp_markdown::from_mrkdwn(body);
    let length = message.chars().count();
    if length > MESSAGE_LIMIT {
      return Err(DraftSendFailure::rejected(format!(
        "the message is {length} characters as markdown, over the limit of {MESSAGE_LIMIT} characters that Slack's \
         send tool takes"
      )));
    }
    read_counts::request(AUTH_TEST);
    let auth = self.post(AUTH_TEST, json!({})).await?;
    let sender = auth
      .get("user_id")
      .and_then(Value::as_str)
      .filter(|user| !user.is_empty())
      .ok_or_else(|| DraftSendFailure::rejected(format!("{AUTH_TEST}: no user_id")))?
      .to_string();
    let channel = self.channel(target).await?;
    let mut arguments = json!({"channel_id": channel, "message": message});
    if let Some(thread) = target.get("thread").and_then(Value::as_str) {
      arguments[THREAD_TS] = json!(thread);
    }
    let url = mcp_send::send_message(
      &self.http,
      &self.mcp_url,
      &self.token,
      self.timeout,
      &channel,
      arguments,
    )
    .await?;
    Ok(DraftSent { sender, url })
  }

  /// The reader of the conversations this sender posts to, under the same user token.
  pub(crate) fn reader(&self) -> anyhow::Result<SlackReader> {
    SlackReader::new(self.api_base.clone(), self.token.clone())
  }

  /// The channel a post goes to: the named channel, or the one `conversations.open` resolves for the users.
  pub(crate) async fn channel(&self, target: &Value) -> Result<String, DraftSendFailure> {
    if let Some(channel) = target.get("channel").and_then(Value::as_str) {
      if channel.is_empty() {
        return Err(DraftSendFailure::rejected("the Slack target names no channel"));
      }
      return Ok(channel.to_string());
    }
    let users: Vec<&str> = target
      .get("users")
      .and_then(Value::as_array)
      .map(|users| users.iter().filter_map(Value::as_str).collect())
      .unwrap_or_default();
    if users.is_empty() {
      return Err(DraftSendFailure::rejected("the Slack target names no channel and no users"));
    }
    let opened = self.post(CONVERSATIONS_OPEN, json!({(USERS): users.join(",")})).await?;
    opened
      .pointer("/channel/id")
      .and_then(Value::as_str)
      .filter(|channel| !channel.is_empty())
      .map(str::to_string)
      .ok_or_else(|| DraftSendFailure::rejected(format!("{CONVERSATIONS_OPEN}: no channel id")))
  }

  /// The reader of the names a card shows, under the same user token.
  fn name_reader(&self) -> NameReader {
    NameReader::new(self.http.clone(), self.api_base.clone(), self.token.clone())
  }

  /// A Web API call that comes before the send, so every failure of it is a rejection: nothing was posted.
  async fn post(&self, method: &str, payload: Value) -> Result<Value, DraftSendFailure> {
    let failed = |detail: String| DraftSendFailure::rejected(format!("{method}: {detail}"));
    let response = self
      .http
      .post(format!("{}{method}", self.api_base))
      .bearer_auth(&self.token)
      .header(header::CONTENT_TYPE, APPLICATION_JSON)
      .timeout(self.timeout)
      .body(serde_json::to_vec(&payload).expect("a JSON payload serializes"))
      .send()
      .await
      .map_err(|error| failed(error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
      return Err(failed(format!("HTTP {status}")));
    }
    let body = response.bytes().await.map_err(|error| failed(error.to_string()))?;
    let payload: Value =
      serde_json::from_slice(&body).map_err(|_| failed("the response is not JSON".to_string()))?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
      let error = payload.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
      return Err(failed(error.to_string()));
    }
    Ok(payload)
  }
}

/// The Slack entry in the registry's draft platforms.
pub struct SlackDraftPlatform {
  sender: SlackDraftSender,
  api_base: String,
  credentials: Arc<HotReload<Credentials>>,
}

impl SlackDraftPlatform {
  /// The verdict on a reply to `answered`. A read that fails propagates to the caller, which holds the draft.
  async fn answer_verdict(
    &self,
    target: &Value,
    thread: Option<SlackTs>,
    answered: SlackTs,
  ) -> anyhow::Result<AnswerVerdict> {
    let reader = self.sender.reader()?;
    let bot_user = self.bot_user().await?;
    let channel =
      self.sender.channel(target).await.map_err(|failure| anyhow::anyhow!(failure.detail))?;
    answer_check::check(&reader, &bot_user, &channel, thread, answered).await
  }

  /// A Web API client under the bot token.
  fn bot_client(&self) -> anyhow::Result<SlackClient> {
    let token = require_credential(&*self.credentials.get()?, TokenKind::Bot.key())?;
    let http = http_client::client(&Settings::from_env())?;
    Ok(SlackClient::with_client(http, token, String::new(), None, self.api_base.clone()))
  }

  /// The CharlieBot bot's user id: the identity its bot token authenticates as.
  async fn bot_user(&self) -> anyhow::Result<String> {
    token::bot_user_id(&self.credentials, self.api_base.clone()).await
  }
}

impl DraftPlatform for SlackDraftPlatform {
  fn name(&self) -> &'static str {
    NAME
  }

  fn validate_target(&self, target: &Value) -> Result<Value, String> {
    draft_target::validate_target(target)
  }

  fn target_label(&self, target: &Value) -> String {
    draft_target::target_label(target)
  }

  fn display<'a>(&'a self, target: &'a Value, body: &'a str) -> BoxFuture<'a, DraftDisplay> {
    Box::pin(draft_display::display(self.sender.name_reader(), target, body))
  }

  fn send<'a>(
    &'a self,
    target: &'a Value,
    body: &'a str,
  ) -> BoxFuture<'a, Result<DraftSent, DraftSendFailure>> {
    Box::pin(async move { self.sender.send(target, body).await })
  }

  fn reply_line<'a>(
    &'a self,
    home: &'a Path,
    store: &'a Store,
    session_id: &'a str,
    target: &'a Value,
    url: &'a str,
  ) -> BoxFuture<'a, Option<String>> {
    Box::pin(reply_line::line(
      self.bot_client().map(Arc::new),
      home,
      store,
      session_id,
      target,
      url,
    ))
  }

  /// Slack shows the app that sent a message, so a clicked one carries no prefix.
  fn held_body<'a>(&self, body: &'a str) -> Option<&'a str> {
    body.starts_with(AI_AUTO_REPLY_PREFIX).then(|| without_ai_auto_reply_prefix(body))
  }

  /// The operator's posts since the answered message, read with the user token. The answered message is named by its
  /// timestamp, and a thread reply names its thread in the target. A read that fails holds the draft with its reason.
  fn check_answer<'a>(
    &'a self,
    target: &'a Value,
    answers: Option<&'a str>,
  ) -> BoxFuture<'a, Result<AnswerVerdict, String>> {
    Box::pin(async move {
      let Some(answers) = answers else {
        return Err(
          "a Slack body that starts with [AI auto reply] names the message it answers (--answers) or the \
           operator's request for it (--asked-by)"
            .to_string(),
        );
      };
      let answered: SlackTs = answers.parse().map_err(|error| format!("answers: {error:#}"))?;
      let thread = match target.get("thread").and_then(Value::as_str) {
        Some(thread) => Some(
          thread.parse::<SlackTs>().map_err(|error| format!("the target's thread: {error:#}"))?,
        ),
        None => None,
      };
      match self.answer_verdict(target, thread, answered).await {
        Ok(verdict) => Ok(verdict),
        Err(error) => Ok(AnswerVerdict::Held(Held {
          reason: format!("Slack could not be read, so the draft was not sent: {error:#}"),
          posts: Vec::new(),
        })),
      }
    })
  }
}

/// The factory the Slack package registers under the platform name `slack`.
pub fn platform_factory() -> DraftPlatformFactory {
  platform_factory_over(API_BASE.to_string(), MCP_URL.to_string())
}

/// The factory whose sender calls `api_base` and posts through `mcp_url`: production uses [`API_BASE`] and [`MCP_URL`],
/// and the auto-reply tests name a fake.
pub(crate) fn platform_factory_over(api_base: String, mcp_url: String) -> DraftPlatformFactory {
  Arc::new(move |context: &DraftContext| {
    let sender = SlackDraftSender::from_context(context, &api_base, &mcp_url)?;
    Ok(Arc::new(SlackDraftPlatform {
      sender,
      api_base: api_base.clone(),
      credentials: Arc::clone(&context.credentials),
    }) as Arc<dyn DraftPlatform>)
  })
}

#[cfg(test)]
mod tests {
  use std::io::{Read, Write};
  use std::net::{TcpListener, TcpStream};
  use std::path::PathBuf;
  use std::sync::{Arc, Mutex};
  use std::thread;
  use std::time::Duration;

  use charliebot_core::config::ConfigError;
  use charliebot_services::draft::DraftFailureOutcome;

  use super::*;

  /// One stub Slack Web API: it answers each recorded request by the method in its path.
  struct Stub {
    base: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
  }

  impl Stub {
    fn start(answers: Vec<(&'static str, u16, Value)>) -> Stub {
      let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
      let base = format!("http://{}/api/", listener.local_addr().unwrap());
      let requests = Arc::new(Mutex::new(Vec::new()));
      let recorded = Arc::clone(&requests);
      let answers: Vec<(String, u16, Value)> = answers
        .into_iter()
        .map(|(method, status, value)| (method.to_string(), status, value))
        .collect();
      // The thread lives as long as the test binary. Every response closes its connection, and a test's later stubs
      // bind their own ports.
      thread::spawn(move || {
        for stream in listener.incoming() {
          let Ok(mut stream) = stream else { break };
          let Some((method, body)) = read_request(&mut stream) else { continue };
          recorded.lock().unwrap().push((method.clone(), body));
          let Some((_, status, value)) = answers.iter().find(|(name, _, _)| *name == method) else {
            write_response(&mut stream, 500, &json!({"ok": false, "error": "no_scripted_answer"}));
            continue;
          };
          write_response(&mut stream, *status, value);
        }
      });
      Stub { base, requests }
    }

    fn sender(&self) -> SlackDraftSender {
      sender_over(self.base.clone(), Duration::from_secs(2))
    }

    fn requests(&self) -> Vec<(String, Value)> {
      self.requests.lock().unwrap().clone()
    }

    fn bodies(&self, method: &str) -> Vec<Value> {
      self.requests().into_iter().filter(|(name, _)| name == method).map(|(_, body)| body).collect()
    }

    /// The arguments of the send tool's calls. No test may reach `chat.postMessage`.
    fn posts(&self) -> Vec<Value> {
      assert!(self.bodies("chat.postMessage").is_empty());
      let calls = self.bodies("mcp");
      for call in &calls {
        assert_eq!(call["method"], "tools/call");
        assert_eq!(call["params"]["name"], "slack_send_message");
      }
      calls.into_iter().map(|call| call["params"]["arguments"].clone()).collect()
    }
  }

  fn sender_over(base: String, timeout: Duration) -> SlackDraftSender {
    charliebot_cli_common::http::ensure_crypto_provider();
    let mcp = format!("{base}mcp");
    SlackDraftSender::with_client(
      Client::new(),
      base,
      mcp,
      "synthetic-user-token".to_string(),
      timeout,
    )
  }

  const LINK: &str = "https://synthetic.slack.com/archives/C0SYNTHETIC/p1700000000000200";

  /// A tool result whose one text item is `payload`.
  fn tool_result(payload: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": payload.to_string()}]}})
  }

  fn read_request(stream: &mut TcpStream) -> Option<(String, Value)> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
      let read = stream.read(&mut buffer).ok()?;
      if read == 0 {
        return None;
      }
      request.extend_from_slice(&buffer[..read]);
      if request.windows(4).any(|window| window == b"\r\n\r\n") {
        break;
      }
    }
    let text = String::from_utf8_lossy(&request).to_string();
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let path = request_line.split_whitespace().nth(1)?;
    let method = path.rsplit('/').next()?.to_string();
    let length: usize = text
      .lines()
      .find_map(|line| {
        line
          .to_ascii_lowercase()
          .strip_prefix("content-length:")
          .map(|value| value.trim().to_string())
      })
      .and_then(|value| value.parse().ok())
      .unwrap_or(0);
    let body_start = text.find("\r\n\r\n")? + 4;
    let mut body = request[body_start..].to_vec();
    while body.len() < length {
      let read = stream.read(&mut buffer).ok()?;
      if read == 0 {
        break;
      }
      body.extend_from_slice(&buffer[..read]);
    }
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some((method, body))
  }

  fn write_response(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = value.to_string();
    let response = format!(
      "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    );
    let _ = stream.write_all(response.as_bytes());
  }

  fn ok_answers() -> Vec<(&'static str, u16, Value)> {
    vec![
      ("auth.test", 200, json!({"ok": true, "user_id": "U0SYNTHETIC"})),
      ("conversations.open", 200, json!({"ok": true, "channel": {"id": "D0SYNTHETIC"}})),
      ("mcp", 200, tool_result(json!({"message_link": LINK}))),
    ]
  }

  fn body_text() -> String {
    (0..120).map(|index| format!("line {index} of the approved message\n")).collect()
  }

  #[tokio::test]
  async fn a_channel_post_sends_the_registered_body_without_opening_a_conversation() {
    let stub = Stub::start(ok_answers());
    let body = body_text();

    let sent =
      stub.sender().send(&json!({"channel": "C0SYNTHETIC", "thread": null}), &body).await.unwrap();

    assert_eq!(sent.sender, "U0SYNTHETIC");
    assert_eq!(sent.url, LINK);
    assert_eq!(stub.posts(), [json!({"channel_id": "C0SYNTHETIC", "message": body})]);
    assert!(stub.bodies("conversations.open").is_empty());
  }

  #[tokio::test]
  async fn a_thread_reply_carries_the_thread_timestamp() {
    let stub = Stub::start(ok_answers());

    stub
      .sender()
      .send(&json!({"channel": "C0SYNTHETIC", "thread": "1700000000.000100"}), "thread answer")
      .await
      .unwrap();

    assert_eq!(
      stub.posts(),
      [
        json!({"channel_id": "C0SYNTHETIC", "message": "thread answer", "thread_ts": "1700000000.000100"})
      ]
    );
  }

  #[tokio::test]
  async fn a_dm_and_a_group_dm_open_the_conversation_first_and_post_into_it() {
    for (users, joined) in [
      (json!(["U0SYNTHETIC"]), "U0SYNTHETIC"),
      (json!(["U0SYNTHETIC", "U1SYNTHETIC"]), "U0SYNTHETIC,U1SYNTHETIC"),
    ] {
      let mut answers = ok_answers();
      let link = LINK.replace("C0SYNTHETIC", "D0SYNTHETIC");
      answers[2].2 = tool_result(json!({"message_link": link}));
      let stub = Stub::start(answers);

      let sent = stub.sender().send(&json!({"users": users}), "private answer").await.unwrap();
      assert_eq!(sent.url, link);

      assert_eq!(stub.bodies("conversations.open"), [json!({"users": joined})]);
      assert_eq!(stub.posts(), [json!({"channel_id": "D0SYNTHETIC", "message": "private answer"})]);
    }
  }

  #[tokio::test]
  async fn a_mrkdwn_body_reaches_the_tool_as_markdown() {
    let stub = Stub::start(ok_answers());

    stub
      .sender()
      .send(
        &json!({"channel": "C0SYNTHETIC"}),
        "<@U0SYNTHETIC> *请看* <https://example.test/plan|计划>\n- 一\n- 二\n谢谢",
      )
      .await
      .unwrap();

    assert_eq!(
      stub.posts()[0]["message"],
      "<@U0SYNTHETIC> **请看** [计划](https://example.test/plan)\n- 一\n- 二\n\n谢谢"
    );
  }

  #[tokio::test]
  async fn a_body_over_the_tool_limit_is_refused_before_any_call() {
    let stub = Stub::start(ok_answers());

    let failure = stub
      .sender()
      .send(&json!({"channel": "C0SYNTHETIC"}), &"长".repeat(MESSAGE_LIMIT + 1))
      .await
      .unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
    assert!(failure.detail.contains("5000"), "{}", failure.detail);
    assert!(stub.requests().is_empty());
  }

  #[tokio::test]
  async fn a_result_with_a_message_ts_gives_the_permalink() {
    let context = json!({"message_context": {"message_ts": "1700000000.000200"}});
    let mut answers = ok_answers();
    answers[2] = ("mcp", 200, tool_result(context));
    let stub = Stub::start(answers);

    let sent = stub.sender().send(&json!({"channel": "C0SYNTHETIC"}), "body").await.unwrap();

    assert_eq!(sent.url, "https://slack.com/archives/C0SYNTHETIC/p1700000000000200");
  }

  #[tokio::test]
  async fn a_send_that_may_have_gone_out_is_unknown_and_a_refused_one_is_rejected() {
    use DraftFailureOutcome::{Rejected, Unknown};
    let error =
      |code: i64| json!({"jsonrpc": "2.0", "id": 1, "error": {"code": code, "message": "m"}});
    let tool_error = |text: &str| json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true, "content": [{"type": "text", "text": text}]}});
    for (status, answer, expected) in [
      (401, json!({}), Rejected),
      (403, json!({}), Rejected),
      (500, json!({}), Unknown),
      (408, json!({}), Unknown),
      (429, json!({}), Rejected),
      (503, json!({}), Unknown),
      (200, tool_error("missing_scope"), Rejected),
      (200, tool_error("fatal_error"), Unknown),
      (303, json!({}), Unknown),
      (200, tool_error("posted but lookup failed: missing_scope"), Unknown),
      (
        200,
        tool_result(json!({"message_link": "https://slack.com/archives/C0SYNTHETIC"})),
        Unknown,
      ),
      (200, error(-32602), Rejected),
      (200, error(-32603), Unknown),
      (200, tool_error("An API error occurred: not_in_channel"), Rejected),
      (200, tool_error("An API error occurred: internal_error"), Unknown),
      (200, tool_error("the request timed out"), Unknown),
      (200, tool_result(json!({"ok": true})), Unknown),
    ] {
      let mut answers = ok_answers();
      answers[2] = ("mcp", status, answer.clone());
      let stub = Stub::start(answers);

      let failure =
        stub.sender().send(&json!({"channel": "C0SYNTHETIC"}), "body").await.unwrap_err();

      assert_eq!(failure.outcome, expected, "HTTP {status} {answer}");
      assert_eq!(stub.posts().len(), 1, "the sender never retries");
    }
  }

  #[tokio::test]
  async fn a_failure_before_the_post_is_a_rejection_whatever_its_cause() {
    let auth_ok = ("auth.test", 200, json!({"ok": true, "user_id": "U0SYNTHETIC"}));
    for answers in [
      vec![("auth.test", 500, json!({}))],
      vec![("auth.test", 200, json!({"ok": false, "error": "internal_error"}))],
      vec![auth_ok.clone(), ("conversations.open", 502, json!({}))],
      vec![
        auth_ok.clone(),
        ("conversations.open", 200, json!({"ok": false, "error": "fatal_error"})),
      ],
    ] {
      let stub = Stub::start(answers);

      let failure =
        stub.sender().send(&json!({"users": ["U0SYNTHETIC"]}), "body").await.unwrap_err();

      assert_eq!(failure.outcome, DraftFailureOutcome::Rejected, "{}", failure.detail);
      assert!(stub.posts().is_empty());
    }
  }

  #[tokio::test]
  async fn a_timeout_of_auth_test_is_a_rejection() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    // The listener holds the connection in its backlog and never answers.
    let sender = sender_over(base, Duration::from_millis(20));

    let failure = sender.send(&json!({"channel": "C0SYNTHETIC"}), "body").await.unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
    drop(listener);
  }

  #[tokio::test]
  async fn a_timeout_of_the_post_is_unknown() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    let (request_seen, wait_for_request) = tokio::sync::oneshot::channel();
    let holder = thread::spawn(move || {
      let (mut auth, _) = listener.accept().unwrap();
      assert!(read_request(&mut auth).is_some(), "auth.test reaches the stub");
      write_response(&mut auth, 200, &json!({"ok": true, "user_id": "U0SYNTHETIC"}));
      let (mut stream, _) = listener.accept().unwrap();
      assert!(read_request(&mut stream).is_some(), "the timed-out request reaches the stub");
      request_seen.send(()).unwrap();
      let mut buffer = [0_u8; 1024];
      while stream.read(&mut buffer).expect("the client closes its timed-out request") != 0 {}
    });
    let sender = sender_over(base, Duration::from_secs(2));
    let request = tokio::spawn(async move {
      sender.send(&json!({"channel": "C0SYNTHETIC", "thread": null}), "body").await
    });
    wait_for_request.await.unwrap();
    tokio::time::pause();

    let failure = request.await.unwrap().unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Unknown);
    holder.join().unwrap();
  }

  /// The platform of the registry, whose credentials cannot be read: a check that needs them fails with that reason.
  fn platform_without_credentials() -> SlackDraftPlatform {
    charliebot_cli_common::http::ensure_crypto_provider();
    let sender = SlackDraftSender::with_client(
      Client::new(),
      API_BASE.to_string(),
      MCP_URL.to_string(),
      "synthetic-user-token".to_string(),
      REQUEST_TIMEOUT,
    );
    let credentials = Arc::new(HotReload::new(
      PathBuf::from("credentials.yaml"),
      "credentials_reload_failed",
      Box::new(|| Err(ConfigError("this test reads no credentials".to_string()))),
    ));
    SlackDraftPlatform { sender, api_base: API_BASE.to_string(), credentials }
  }

  #[test]
  fn the_registered_platform_validates_and_labels_the_same_target() {
    let platform = platform_without_credentials();
    assert_eq!(platform.name(), "slack");
    assert_eq!(
      platform.validate_target(&json!({"channel": "C1"})).unwrap(),
      json!({"channel": "C1", "thread": null})
    );
    assert_eq!(platform.target_label(&json!({"users": ["U1"]})), "Slack DM with U1");
  }

  #[tokio::test]
  async fn an_auto_reply_check_without_the_answered_message_is_refused() {
    let platform = platform_without_credentials();
    let target = json!({"channel": "C1"});
    let outcome = platform.check_answer(&target, None).await;
    assert!(outcome.is_err(), "the check needs the answered message: {outcome:?}");
  }

  #[tokio::test]
  async fn an_answered_message_that_is_not_a_slack_timestamp_is_refused() {
    let platform = platform_without_credentials();
    let target = json!({"channel": "C1"});
    let outcome = platform.check_answer(&target, Some("yesterday")).await;
    assert!(outcome.is_err(), "the answered message must be a Slack ts: {outcome:?}");
  }

  #[tokio::test]
  async fn a_check_that_cannot_read_slack_holds_the_draft_and_says_why() {
    let platform = platform_without_credentials();
    let target = json!({"channel": "C1"});
    let verdict = platform
      .check_answer(&target, Some("1765450000.000100"))
      .await
      .expect("an unreadable Slack is a hold, not a refusal");
    let AnswerVerdict::Held(held) = verdict else {
      panic!("an unreadable Slack sends nothing: {verdict:?}");
    };
    assert!(held.posts.is_empty());
    assert!(held.reason.contains("this test reads no credentials"), "{}", held.reason);
  }
}
