//! The GitHub draft platform: the server calls the REST API with the operator's own token.
//!
//! The token command comes from the core config's `github.user_token_command`, so no repository content names the
//! operator's host. A pull request opens with `draft: true`. A comment goes to the issues comments endpoint. A verdict
//! goes out only while its pull request is open at the commit that the card names. One that rests on the operator's words
//! also needs a commit that is older than those words. The sender never retries and never falls back to another account.

use std::sync::Arc;
use std::time::Duration;

use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::config::GITHUB_USER_TOKEN_COMMAND_PATH;
use charliebot_core::github_rest;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::draft::{
  DraftContext, DraftDisplay, DraftPart, DraftPlatform, DraftPlatformFactory, DraftSendFailure,
  DraftSent,
};
use charliebot_tasks::land::write_credential::host_token;
use futures_util::future::BoxFuture;
use http::{Method, header};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;

use crate::target::{self, Target};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// The GitHub platform: a fresh HTTP client per send request, and the host's token command.
pub struct GithubDraftPlatform {
  http: Client,
  api_base: String,
  token_command: Option<String>,
}

impl GithubDraftPlatform {
  /// The platform built from the live host config, with a fresh HTTP client.
  fn from_context(context: &DraftContext, api_base: &str) -> anyhow::Result<Self> {
    let config = context.config.get()?;
    let token_command = config.github.user_token_command.clone();
    let http = http_client::client(&Settings::from_env())?;
    Ok(Self::with_client(http, api_base.to_string(), token_command))
  }

  /// The platform built over an injected client and base URL.
  pub fn with_client(http: Client, api_base: String, token_command: Option<String>) -> Self {
    Self { http, api_base, token_command }
  }

  /// The send of `body` in the form the target describes: a draft pull request, a comment, or a verdict.
  pub async fn send(&self, target: &Value, body: &str) -> Result<DraftSent, DraftSendFailure> {
    let target = Target::parse(target).map_err(DraftSendFailure::rejected)?;
    let token = self.operator_token().await?;
    if let Target::Review { repo, number, commit, .. } = &target {
      self
        .require_open_at(repo, *number, commit, &token)
        .await
        .map_err(DraftSendFailure::rejected)?;
    }
    let (path, payload) = target.request(body);
    let response = self
      .request(Method::POST, &path, &token)
      .header(header::CONTENT_TYPE, APPLICATION_JSON)
      .body(serde_json::to_vec(&payload).expect("a JSON payload serializes"))
      .send()
      .await
      .map_err(|error| DraftSendFailure::unknown(format!("POST {path}: {error}")))?;
    let status = response.status();
    let bytes = response.bytes().await;
    if !status.is_success() {
      let payload: Option<Value> = bytes.ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
      let message = payload
        .as_ref()
        .and_then(|payload| payload.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("no message");
      // A refused review names its reason, such as an approval of one's own pull request, only in `errors`.
      let errors: String = payload
        .as_ref()
        .and_then(|payload| payload.get("errors")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|error| format!(": {error}"))
        .collect();
      let detail = format!("POST {path}: HTTP {status}: {message}{errors}");
      return Err(if status.is_server_error() {
        DraftSendFailure::unknown(detail)
      } else {
        DraftSendFailure::rejected(detail)
      });
    }
    let bytes =
      bytes.map_err(|error| DraftSendFailure::unknown(format!("POST {path}: {error}")))?;
    let payload: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let sender = payload
      .pointer("/user/login")
      .and_then(Value::as_str)
      .filter(|login| !login.is_empty())
      .ok_or_else(|| {
        DraftSendFailure::unknown(format!(
          "POST {path}: the response names no author, so the write may have landed"
        ))
      })?
      .to_string();
    let url = payload
      .get("html_url")
      .and_then(Value::as_str)
      .filter(|url| !url.is_empty())
      .ok_or_else(|| {
        DraftSendFailure::unknown(format!(
          "POST {path}: the response names no URL, so the write may have landed"
        ))
      })?
      .to_string();
    Ok(DraftSent { sender, url })
  }

  /// One REST request to `path` with the operator's token.
  fn request(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
    self
      .http
      .request(method, format!("{}{path}", self.api_base))
      .bearer_auth(token)
      .header(header::ACCEPT, github_rest::ACCEPT_JSON)
      .header(github_rest::API_VERSION_HEADER, github_rest::API_VERSION)
      .header(header::USER_AGENT, github_rest::USER_AGENT)
      .timeout(REQUEST_TIMEOUT)
  }

  /// Refuses a pull request that is not open with `commit` as its head. A read that fails refuses too, because nothing
  /// is posted yet.
  async fn require_open_at(
    &self,
    repo: &str,
    number: u64,
    commit: &str,
    token: &str,
  ) -> Result<(), String> {
    let path = github_rest::pull_path(repo, number);
    let pull = self.read(&path, token).await?;
    let state = pull["state"].as_str().ok_or_else(|| format!("GET {path}: no state"))?;
    let head = pull
      .pointer(github_rest::PULL_HEAD_SHA_POINTER)
      .and_then(Value::as_str)
      .ok_or_else(|| format!("GET {path}: no head"))?;
    let head_moved = !head.eq_ignore_ascii_case(commit);
    if state == "open" && !head_moved {
      return Ok(());
    }
    let moved = format!(
      "the pull request's head is now {}, and this card is for {}",
      target::short_commit(head),
      target::short_commit(commit)
    );
    Err(match (state == "open", head_moved) {
      (true, _) => moved,
      (false, true) => format!("the pull request is {state}, and {moved}"),
      (false, false) => format!("the pull request is {state}"),
    })
  }

  /// Refuses a verdict whose commit is not older than `asked_at`, the time of the operator's words: the operator cannot
  /// have meant a commit that was made after them. A date that cannot be read refuses too.
  async fn require_older_commit(
    &self,
    target: &Value,
    asked_at: UtcDateTime,
  ) -> Result<(), String> {
    let Target::Review { repo, commit, .. } = Target::parse(target)? else {
      return Err("the target is no review verdict".to_string());
    };
    let short = target::short_commit(&commit);
    let unread = |error: String| format!("the date of commit {short} cannot be read: {error}");
    let token = self.operator_token().await.map_err(|failure| unread(failure.detail))?;
    let path = format!("repos/{repo}/git/commits/{commit}");
    let answer = self.read(&path, &token).await.map_err(unread)?;
    let date = answer
      .pointer("/committer/date")
      .and_then(Value::as_str)
      .ok_or_else(|| unread(format!("GET {path}: no committer date")))?;
    let made_at = UtcDateTime::parse(date).map_err(|error| unread(format!("{date}: {error}")))?;
    if made_at.into_inner() < asked_at.into_inner() {
      return Ok(());
    }
    let (made_at, asked_at) = (made_at.to_str(), asked_at.to_str());
    Err(format!(
      "commit {short} is from {made_at}, not older than the operator's words of {asked_at}"
    ))
  }

  /// The JSON answer of one GET of `path`. The error names the request.
  async fn read(&self, path: &str, token: &str) -> Result<Value, String> {
    let unread = |error: String| format!("GET {path}: {error}");
    let response = self
      .request(Method::GET, path, token)
      .send()
      .await
      .map_err(|error| unread(error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
      return Err(unread(format!("HTTP {status}")));
    }
    let bytes = response.bytes().await.map_err(|error| unread(error.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|error| unread(error.to_string()))
  }

  /// The token the host's token command prints, from one run of that command.
  async fn operator_token(&self) -> Result<String, DraftSendFailure> {
    let Some(command) = self.token_command.as_deref().filter(|command| !command.trim().is_empty())
    else {
      return Err(DraftSendFailure::rejected(format!(
        "{GITHUB_USER_TOKEN_COMMAND_PATH} is not configured, so a GitHub draft cannot be sent from the operator's account",
      )));
    };
    host_token(command).await.map_err(|error| DraftSendFailure::rejected(format!("{error:#}")))
  }
}

impl DraftPlatform for GithubDraftPlatform {
  fn name(&self) -> &'static str {
    "github"
  }

  fn validate_target(&self, target: &Value) -> Result<Value, String> {
    target::validate_target(target)
  }

  fn target_label(&self, target: &Value) -> String {
    target::target_label(target)
  }

  /// A target that does not parse is no comment, so it is kept for the operator.
  fn operator_only(&self, target: &Value) -> bool {
    Target::parse(target).map_or(true, |target| target.operator_only())
  }

  fn asked_hold<'a>(
    &'a self,
    target: &'a Value,
    asked_at: UtcDateTime,
    reading: BoxFuture<'a, Result<String, String>>,
  ) -> BoxFuture<'a, Option<String>> {
    Box::pin(async move {
      let answer = match reading.await {
        Ok(answer) => answer,
        Err(reason) => return Some(reason),
      };
      if let Err(reason) =
        Target::parse(target).and_then(|card| crate::verdict_line::check(&card, &answer))
      {
        return Some(format!("the operator's words do not give this verdict: {reason}"));
      }
      self.require_older_commit(target, asked_at).await.err()
    })
  }

  fn check_body(&self, target: &Value, body: &str) -> Result<(), String> {
    Target::parse(target)?.check_body(body)
  }

  fn display<'a>(&'a self, target: &'a Value, body: &'a str) -> BoxFuture<'a, DraftDisplay> {
    let display = match Target::parse(target) {
      Ok(target) => target.display(body),
      // A registered target was validated, so only a hand-edited log reaches this.
      Err(error) => DraftDisplay {
        platform_name: "GitHub".to_string(),
        target: error,
        title: None,
        action: None,
        target_url: None,
        parts: vec![DraftPart::text(body)],
      },
    };
    Box::pin(async move { display })
  }

  fn send<'a>(
    &'a self,
    target: &'a Value,
    body: &'a str,
  ) -> BoxFuture<'a, Result<DraftSent, DraftSendFailure>> {
    Box::pin(async move { Self::send(self, target, body).await })
  }
}

/// The factory the GitHub package registers under the platform name `github`.
pub fn platform_factory() -> DraftPlatformFactory {
  platform_factory_over(github_rest::API_BASE.to_string())
}

/// The factory whose sender calls `api_base`: production uses [`github_rest::API_BASE`], and the tests name a stub.
pub(crate) fn platform_factory_over(api_base: String) -> DraftPlatformFactory {
  Arc::new(move |context: &DraftContext| {
    let platform = GithubDraftPlatform::from_context(context, &api_base)?;
    Ok(Arc::new(platform) as Arc<dyn DraftPlatform>)
  })
}

#[cfg(test)]
mod tests {
  use std::io::{Read, Write};
  use std::net::{TcpListener, TcpStream};
  use std::path::Path;
  use std::sync::{Arc, Mutex};
  use std::thread;

  use charliebot_services::draft::DraftFailureOutcome;
  use serde_json::json;

  use super::*;

  struct Recorded {
    method: String,
    path: String,
    authorization: String,
    body: Value,
  }

  /// One stub GitHub API: it answers each POST with `status` and `value`, each GET with the pull request it holds, and
  /// records what it saw.
  struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<Recorded>>>,
  }

  impl Stub {
    fn start(status: u16, value: Value) -> Stub {
      Self::with_pull(status, value, Value::Null)
    }

    fn with_pull(status: u16, value: Value, pull: Value) -> Stub {
      let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
      let base = format!("http://{}/", listener.local_addr().unwrap());
      let seen = Arc::new(Mutex::new(Vec::new()));
      let recorded = Arc::clone(&seen);
      thread::spawn(move || {
        for stream in listener.incoming() {
          let Ok(mut stream) = stream else { break };
          let Some(request) = read_request(&mut stream) else { continue };
          let read = request.method == "GET";
          recorded.lock().unwrap().push(request);
          let (status, value) = if read { (200, &pull) } else { (status, &value) };
          write_response(&mut stream, status, value);
        }
      });
      Stub { base, seen }
    }

    fn requests(&self) -> Vec<Recorded> {
      self
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|record| Recorded {
          method: record.method.clone(),
          path: record.path.clone(),
          authorization: record.authorization.clone(),
          body: record.body.clone(),
        })
        .collect()
    }
  }

  fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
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
    let mut words = request_line.split_whitespace();
    let method = words.next()?.to_string();
    let path = words.next()?.to_string();
    let authorization = text
      .lines()
      .find_map(|line| {
        line
          .to_ascii_lowercase()
          .strip_prefix("authorization:")
          .map(|value| value.trim().to_string())
      })
      .unwrap_or_default();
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
    Some(Recorded {
      method,
      path,
      authorization,
      body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
  }

  fn write_response(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = value.to_string();
    let response = format!(
      "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    );
    let _ = stream.write_all(response.as_bytes());
  }

  fn platform(base: &str, token_command: Option<String>) -> GithubDraftPlatform {
    charliebot_cli_common::http::ensure_crypto_provider();
    GithubDraftPlatform::with_client(Client::new(), base.to_string(), token_command)
  }

  fn token_script(dir: &Path) -> String {
    let path = dir.join("print-token");
    charliebot_shell_harness::write_executable(&path, "#!/bin/sh\necho synthetic-github-token\n");
    path.to_str().unwrap().to_string()
  }

  fn long_body() -> String {
    (0..100).map(|index| format!("line {index} of the approved body\n")).collect()
  }

  #[tokio::test]
  async fn a_draft_pull_request_posts_its_four_fields_and_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(
      201,
      json!({"html_url": "https://github.example/o/r/pull/7", "user": {"login": "operator"}}),
    );
    let body = long_body();

    let sent = platform(&stub.base, Some(token_script(dir.path())))
      .send(&json!({"repo": "o/r", "title": "T", "head": "feature", "base": "main"}), &body)
      .await
      .unwrap();

    assert_eq!(sent.sender, "operator");
    assert_eq!(sent.url, "https://github.example/o/r/pull/7");
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/repos/o/r/pulls");
    assert_eq!(requests[0].authorization.to_ascii_lowercase(), "bearer synthetic-github-token");
    assert_eq!(
      requests[0].body,
      json!({"title": "T", "head": "feature", "base": "main", "body": body, "draft": true})
    );
  }

  #[tokio::test]
  async fn a_comment_posts_the_body_to_the_issue_comments_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(
      201,
      json!({"html_url": "https://github.example/o/r/pull/7#c", "user": {"login": "operator"}}),
    );

    platform(&stub.base, Some(token_script(dir.path())))
      .send(&json!({"repo": "o/r", "number": 7}), "the comment")
      .await
      .unwrap();

    let requests = stub.requests();
    assert_eq!(requests[0].path, "/repos/o/r/issues/7/comments");
    assert_eq!(requests[0].body, json!({"body": "the comment"}));
  }

  /// The commit that was read in the recorded case of a moved head, and the head that the author pushed after it.
  const READ: &str = "f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c";
  const PUSHED: &str = "ba6c05032979fbcaeed8193f4af44a4d9a819884";

  fn verdict(review: &str) -> Value {
    json!({"repo": "o/r", "number": 7, "review": review, "commit": READ})
  }

  fn pull(state: &str, head: &str) -> Value {
    json!({"state": state, "head": {"sha": head}})
  }

  #[tokio::test]
  async fn a_verdict_posts_one_review_at_the_commit_that_was_read() {
    let dir = tempfile::tempdir().unwrap();
    for (review, body, posted) in [
      ("approve", "", json!({"event": "APPROVE", "commit_id": READ})),
      ("approve", "Fine.", json!({"event": "APPROVE", "commit_id": READ, "body": "Fine."})),
      (
        "request-changes",
        "Wrong.",
        json!({"event": "REQUEST_CHANGES", "commit_id": READ, "body": "Wrong."}),
      ),
    ] {
      let stub = Stub::with_pull(
        200,
        json!({"html_url": "https://github.example/o/r/pull/7#r", "user": {"login": "operator"}}),
        pull("open", READ),
      );

      let sent = platform(&stub.base, Some(token_script(dir.path())))
        .send(&verdict(review), body)
        .await
        .unwrap();

      assert_eq!(sent.sender, "operator");
      assert_eq!(sent.url, "https://github.example/o/r/pull/7#r");
      let requests = stub.requests();
      let calls: Vec<(&str, &str)> =
        requests.iter().map(|call| (call.method.as_str(), call.path.as_str())).collect();
      assert_eq!(calls, [("GET", "/repos/o/r/pulls/7"), ("POST", "/repos/o/r/pulls/7/reviews")]);
      for request in &requests {
        assert_eq!(request.authorization.to_ascii_lowercase(), "bearer synthetic-github-token");
      }
      assert_eq!(requests[1].body, posted);
    }
  }

  #[tokio::test]
  async fn a_verdict_on_a_moved_closed_or_unreadable_pull_request_posts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for (pull, reason) in [
      (pull("open", PUSHED), "the pull request's head is now ba6c0503"),
      (pull("closed", READ), "the pull request is closed"),
      (pull("closed", PUSHED), "is closed, and the pull request's head is now ba6c0503"),
      (json!({"state": "open"}), "no head"),
    ] {
      let stub = Stub::with_pull(200, json!({}), pull);

      let failure = platform(&stub.base, Some(token_script(dir.path())))
        .send(&verdict("approve"), "")
        .await
        .unwrap_err();

      assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
      assert!(failure.detail.contains(reason), "{}", failure.detail);
      assert!(stub.requests().iter().all(|call| call.method == "GET"), "{reason}");
    }
  }

  #[test]
  fn only_a_verdict_is_kept_for_the_operator() {
    let platform = platform(github_rest::API_BASE, None);
    assert!(platform.operator_only(&verdict("approve")));
    assert!(platform.operator_only(&verdict("request-changes")));
    assert!(!platform.operator_only(&json!({"repo": "o/r", "number": 7})));
    assert!(
      !platform
        .operator_only(&json!({"repo": "o/r", "title": "T", "head": "feature", "base": "main"}))
    );
  }

  #[tokio::test]
  async fn a_platform_error_response_is_a_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(404, json!({"message": "Not Found"}));

    let failure = platform(&stub.base, Some(token_script(dir.path())))
      .send(&json!({"repo": "o/r", "number": 7}), "the comment")
      .await
      .unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
    assert!(failure.detail.contains("Not Found"), "{}", failure.detail);
    assert_eq!(stub.requests().len(), 1, "the sender never retries");
  }

  #[tokio::test]
  async fn a_server_error_on_the_write_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    for target in [
      json!({"repo": "o/r", "number": 7}),
      json!({"repo": "o/r", "title": "T", "head": "feature", "base": "main"}),
    ] {
      let stub = Stub::start(502, json!({"message": "Server Error"}));

      let failure = platform(&stub.base, Some(token_script(dir.path())))
        .send(&target, "the text")
        .await
        .unwrap_err();

      assert_eq!(failure.outcome, DraftFailureOutcome::Unknown, "{}", failure.detail);
      assert_eq!(stub.requests().len(), 1, "the sender never retries");
    }
  }

  #[tokio::test]
  async fn a_lost_response_is_unknown() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let holder = thread::spawn(move || {
      let (stream, _) = listener.accept().unwrap();
      drop(stream);
    });
    let dir = tempfile::tempdir().unwrap();

    let failure = platform(&base, Some(token_script(dir.path())))
      .send(&json!({"repo": "o/r", "number": 7}), "the comment")
      .await
      .unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Unknown);
    holder.join().unwrap();
  }

  #[tokio::test]
  async fn an_absent_token_command_is_a_rejection_before_any_request() {
    let stub = Stub::start(201, json!({"html_url": "u", "user": {"login": "operator"}}));

    let failure = platform(&stub.base, None)
      .send(&json!({"repo": "o/r", "number": 7}), "the comment")
      .await
      .unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
    assert!(
      failure.detail.contains("github.user_token_command is not configured"),
      "{}",
      failure.detail
    );
    assert!(stub.requests().is_empty());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_failing_token_command_is_a_rejection_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(201, json!({"html_url": "u", "user": {"login": "operator"}}));

    let failure = platform(&stub.base, Some("false".to_string()))
      .send(&json!({"repo": "o/r", "number": 7}), "x")
      .await
      .unwrap_err();

    assert_eq!(failure.outcome, DraftFailureOutcome::Rejected);
    assert!(failure.detail.contains("github.user_token_command exited"), "{}", failure.detail);
    assert!(stub.requests().is_empty());
    drop(dir);
  }

  #[test]
  fn the_registered_platform_validates_and_labels_the_same_target() {
    let platform = platform(github_rest::API_BASE, None);
    assert_eq!(platform.name(), "github");
    assert_eq!(
      platform.validate_target(&json!({"repo": "o/r", "number": 3})).unwrap(),
      json!({"repo": "o/r", "number": 3})
    );
    assert_eq!(
      platform.target_label(&json!({"repo": "o/r", "number": 3})),
      "GitHub comment on o/r#3"
    );
  }
}
