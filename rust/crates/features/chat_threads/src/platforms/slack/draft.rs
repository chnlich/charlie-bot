//! The Slack draft platform: `auth.test` for the sending user, `conversations.open` for a DM or group DM, then
//! `chat.postMessage` with the registered body.
//!
//! Every call authenticates with `slack.user_token`. A DM or group DM opens the conversation first. A thread reply
//! carries `thread_ts`. The sender never retries and never falls back to the bot token.

use std::sync::Arc;
use std::time::Duration;

use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::credentials::Credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_services::draft::{
  AnswerVerdict, DraftContext, DraftDisplay, DraftPlatform, DraftPlatformFactory, DraftSendFailure,
  DraftSent, Held,
};
use futures_util::future::BoxFuture;
use http::header;
use reqwest::Client;
use serde_json::{Value, json};

use crate::platforms::slack::answer_check;
use crate::platforms::slack::auto_reply::read_counts;
use crate::platforms::slack::auto_reply::reader::SlackReader;
use crate::platforms::slack::auto_reply::ts::SlackTs;
use crate::platforms::slack::config::NAME;
use crate::platforms::slack::draft_display::{self, NameReader};
use crate::platforms::slack::draft_target;
use crate::platforms::slack::slack_client::{
  API_BASE, AUTH_TEST, CHANNEL, CHAT_POST_MESSAGE, CONVERSATIONS_OPEN, TEXT, THREAD_TS, USERS,
};
use crate::platforms::slack::token::{self, TokenKind};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The errors for which the `chat.postMessage` reference says that some aspect of the operation may have succeeded.
const PARTIAL_SUCCESS_ERRORS: [&str; 2] = ["fatal_error", "internal_error"];

/// A failure of a call before `chat.postMessage`: nothing was posted, whatever the cause.
fn before_post(failure: DraftSendFailure) -> DraftSendFailure {
  DraftSendFailure::rejected(failure.detail)
}

/// The Slack platform's sender, built for one send from the live credentials.
pub struct SlackDraftSender {
  http: Client,
  api_base: String,
  token: String,
  timeout: Duration,
}

impl SlackDraftSender {
  /// The sender built from the live Slack user token, over a fresh HTTP client.
  pub fn from_context(context: &DraftContext, api_base: &str) -> anyhow::Result<Self> {
    let credentials = context.credentials.get()?;
    let token =
      crate::platforms::slack::config::require_credential(&credentials, TokenKind::User.key())?;
    let http = http_client::client(&Settings::from_env())?;
    Ok(Self::with_client(http, api_base.to_string(), token, REQUEST_TIMEOUT))
  }

  /// The sender built over an injected client and base URL.
  pub fn with_client(http: Client, api_base: String, token: String, timeout: Duration) -> Self {
    Self { http, api_base, token, timeout }
  }

  /// The send of `body` to the target exactly as registered.
  ///
  /// `auth.test` runs first, so a missing or refused user-token scope fails before a DM is opened or a message posts.
  pub async fn send(&self, target: &Value, body: &str) -> Result<DraftSent, DraftSendFailure> {
    read_counts::request(AUTH_TEST);
    let auth = self.post(AUTH_TEST, json!({})).await.map_err(before_post)?;
    let sender = auth
      .get("user_id")
      .and_then(Value::as_str)
      .filter(|user| !user.is_empty())
      .ok_or_else(|| DraftSendFailure::rejected(format!("{AUTH_TEST}: no user_id")))?
      .to_string();
    let channel = self.channel(target).await.map_err(before_post)?;
    let mut payload = json!({(CHANNEL): channel, (TEXT): body});
    if let Some(thread) = target.get("thread").and_then(Value::as_str) {
      payload[THREAD_TS] = json!(thread);
    }
    let posted = self.post(CHAT_POST_MESSAGE, payload).await?;
    let ts =
      posted.get("ts").and_then(Value::as_str).filter(|ts| !ts.is_empty()).ok_or_else(|| {
        DraftSendFailure::unknown(format!(
          "{CHAT_POST_MESSAGE}: no ts, so the message may have gone out"
        ))
      })?;
    Ok(DraftSent { sender, url: charliebot_core::slack_permalink::message_link(&channel, ts) })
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

  async fn post(&self, method: &str, payload: Value) -> Result<Value, DraftSendFailure> {
    let response = self
      .http
      .post(format!("{}{method}", self.api_base))
      .bearer_auth(&self.token)
      .header(header::CONTENT_TYPE, APPLICATION_JSON)
      .timeout(self.timeout)
      .body(serde_json::to_vec(&payload).expect("a JSON payload serializes"))
      .send()
      .await
      .map_err(|error| DraftSendFailure::unknown(format!("{method}: {error}")))?;
    let status = response.status();
    if status.is_server_error() {
      return Err(DraftSendFailure::unknown(format!("{method}: HTTP {status}")));
    }
    if !status.is_success() {
      return Err(DraftSendFailure::rejected(format!("{method}: HTTP {status}")));
    }
    let body = response
      .bytes()
      .await
      .map_err(|error| DraftSendFailure::unknown(format!("{method}: {error}")))?;
    let payload: Value = serde_json::from_slice(&body).map_err(|_| {
      DraftSendFailure::unknown(format!(
        "{method}: the response is not JSON, so the message may have gone out"
      ))
    })?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
      let error = payload.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
      let detail = format!("{method}: {error}");
      return Err(if PARTIAL_SUCCESS_ERRORS.contains(&error) {
        DraftSendFailure::unknown(detail)
      } else {
        DraftSendFailure::rejected(detail)
      });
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
  platform_factory_over(API_BASE.to_string())
}

/// The factory whose sender posts to `api_base`: production uses [`API_BASE`], and the auto-reply tests name a fake.
pub(crate) fn platform_factory_over(api_base: String) -> DraftPlatformFactory {
  Arc::new(move |context: &DraftContext| {
    let sender = SlackDraftSender::from_context(context, &api_base)?;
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
      charliebot_cli_common::http::ensure_crypto_provider();
      SlackDraftSender::with_client(
        Client::new(),
        self.base.clone(),
        "synthetic-user-token".to_string(),
        Duration::from_secs(2),
      )
    }

    fn requests(&self) -> Vec<(String, Value)> {
      self.requests.lock().unwrap().clone()
    }

    fn bodies(&self, method: &str) -> Vec<Value> {
      self.requests().into_iter().filter(|(name, _)| name == method).map(|(_, body)| body).collect()
    }

    fn posts(&self) -> Vec<Value> {
      self.bodies("chat.postMessage")
    }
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
      (
        "chat.postMessage",
        200,
        json!({"ok": true, "channel": "C0SYNTHETIC", "ts": "1700000000.000200"}),
      ),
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
    assert_eq!(sent.url, "https://slack.com/archives/C0SYNTHETIC/p1700000000000200");
    let posts = stub.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0], json!({"channel": "C0SYNTHETIC", "text": body}));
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
      stub.posts()[0],
      json!({"channel": "C0SYNTHETIC", "text": "thread answer", "thread_ts": "1700000000.000100"})
    );
  }

  #[tokio::test]
  async fn a_dm_opens_the_conversation_first_and_posts_into_it() {
    let stub = Stub::start(ok_answers());

    let sent =
      stub.sender().send(&json!({"users": ["U0SYNTHETIC"]}), "private answer").await.unwrap();

    assert_eq!(stub.bodies("conversations.open"), [json!({"users": "U0SYNTHETIC"})]);
    assert_eq!(stub.posts(), [json!({"channel": "D0SYNTHETIC", "text": "private answer"})]);
    assert_eq!(sent.url, "https://slack.com/archives/D0SYNTHETIC/p1700000000000200");
  }

  #[tokio::test]
  async fn a_group_dm_opens_the_conversation_with_every_user() {
    let stub = Stub::start(ok_answers());

    stub
      .sender()
      .send(&json!({"users": ["U0SYNTHETIC", "U1SYNTHETIC"]}), "group answer")
      .await
      .unwrap();

    assert_eq!(stub.bodies("conversations.open"), [json!({"users": "U0SYNTHETIC,U1SYNTHETIC"})]);
    assert_eq!(stub.posts(), [json!({"channel": "D0SYNTHETIC", "text": "group answer"})]);
  }

  #[tokio::test]
  async fn a_missing_chat_write_scope_is_a_rejection_and_posts_nothing() {
    let stub = Stub::start(vec![
      ("auth.test", 200, json!({"ok": true, "user_id": "U0SYNTHETIC"})),
      ("chat.postMessage", 200, json!({"ok": false, "error": "missing_scope"})),
    ]);

    let failure = stub
      .sender()
      .send(&json!({"channel": "C0SYNTHETIC", "thread": null}), "body")
      .await
      .unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
    assert!(failure.detail.contains("missing_scope"), "{}", failure.detail);
    assert_eq!(stub.posts().len(), 1, "the sender never retries");
  }

  #[tokio::test]
  async fn a_post_that_may_have_gone_out_is_unknown_and_a_refused_one_is_rejected() {
    use DraftFailureOutcome::{Rejected, Unknown};
    for (status, answer, expected) in [
      (500, json!({}), Unknown),
      (503, json!({"ok": false, "error": "service_unavailable"}), Unknown),
      (200, json!({"ok": false, "error": "internal_error"}), Unknown),
      (200, json!({"ok": false, "error": "fatal_error"}), Unknown),
      (200, json!({"ok": true}), Unknown),
      (429, json!({"ok": false, "error": "ratelimited"}), Rejected),
      (200, json!({"ok": false, "error": "not_in_channel"}), Rejected),
    ] {
      let stub = Stub::start(vec![
        ("auth.test", 200, json!({"ok": true, "user_id": "U0SYNTHETIC"})),
        ("chat.postMessage", status, answer.clone()),
      ]);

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
    charliebot_cli_common::http::ensure_crypto_provider();
    let sender = SlackDraftSender::with_client(
      Client::new(),
      base,
      "synthetic-user-token".to_string(),
      Duration::from_millis(20),
    );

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
    charliebot_cli_common::http::ensure_crypto_provider();
    let sender = SlackDraftSender::with_client(
      Client::new(),
      base,
      "synthetic-user-token".to_string(),
      Duration::from_secs(2),
    );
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
