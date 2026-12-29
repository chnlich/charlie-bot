//! The operator's Slack reads for the auto-reply. Every call is a GET with the user token, and a
//! method outside `READ_METHODS` is refused before any request is sent, so the auto-reply cannot
//! write to Slack.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_compat::http_client::{self, Settings};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::Value;

use super::read_counts;
use super::ts::SlackTs;
use crate::platforms::slack::slack_client::{
  AUTH_TEST, CHAT_GET_PERMALINK, CONVERSATIONS_HISTORY, CONVERSATIONS_INFO, CONVERSATIONS_REPLIES,
  SEARCH_MESSAGES, USERS_INFO, checked_payload, next_cursor,
};

pub const READ_METHODS: [&str; 7] = [
  AUTH_TEST,
  CHAT_GET_PERMALINK,
  CONVERSATIONS_HISTORY,
  CONVERSATIONS_INFO,
  CONVERSATIONS_REPLIES,
  SEARCH_MESSAGES,
  USERS_INFO,
];

const READ_TIMEOUT: Duration = Duration::from_secs(20);
const PAGE_SIZE: &str = "200";
const SEARCH_PAGE_SIZE: &str = "100";

/// The operator's identity in the workspace.
pub struct Operator {
  pub user_id: String,
  pub team_id: String,
}

pub struct SlackReader {
  http: Client,
  api_base: String,
  token: String,
}

impl SlackReader {
  pub fn new(api_base: String, token: String) -> Result<Self> {
    let http = http_client::client(&Settings::from_env()).context("build the Slack read client")?;
    Ok(Self { http, api_base, token })
  }

  pub async fn operator(&self) -> Result<Operator> {
    let payload = self.get(AUTH_TEST, &[]).await?;
    Ok(Operator {
      user_id: text_field(&payload, AUTH_TEST, "user_id")?,
      team_id: text_field(&payload, AUTH_TEST, "team_id")?,
    })
  }

  /// The user object of `user`.
  pub async fn user(&self, user: &str) -> Result<Value> {
    let payload = self.get(USERS_INFO, &[("user", user.to_string())]).await?;
    payload.get("user").cloned().context("users.info response has no user")
  }

  /// The channel object of `channel`.
  pub async fn channel(&self, channel: &str) -> Result<Value> {
    let payload = self.get(CONVERSATIONS_INFO, &[("channel", channel.to_string())]).await?;
    payload.get("channel").cloned().context("conversations.info response has no channel")
  }

  /// The permalink Slack gives the message at `ts` in `channel`. A thread reply's permalink names
  /// its thread.
  pub async fn permalink(&self, channel: &str, ts: SlackTs) -> Result<String> {
    let payload = self
      .get(CHAT_GET_PERMALINK, &[("channel", channel.to_string()), ("message_ts", ts.to_string())])
      .await?;
    text_field(&payload, CHAT_GET_PERMALINK, "permalink")
  }

  /// Every message of the thread whose parent is `root`, in Slack order.
  pub async fn thread(&self, channel: &str, root: SlackTs) -> Result<Vec<Value>> {
    self
      .paged(
        CONVERSATIONS_REPLIES,
        vec![
          ("channel", channel.to_string()),
          ("ts", root.to_string()),
          ("limit", PAGE_SIZE.to_string()),
        ],
      )
      .await
  }

  /// Every top-level message of `channel` from `oldest` to `latest`, both included, as the thread
  /// read's window is.
  pub async fn history(
    &self,
    channel: &str,
    oldest: SlackTs,
    latest: SlackTs,
  ) -> Result<Vec<Value>> {
    self
      .paged(
        CONVERSATIONS_HISTORY,
        vec![
          ("channel", channel.to_string()),
          ("oldest", oldest.to_string()),
          ("latest", latest.to_string()),
          ("inclusive", "true".to_string()),
          ("limit", PAGE_SIZE.to_string()),
        ],
      )
      .await
  }

  /// Every search match for `query`, the newest first.
  pub async fn search_all(&self, query: &str) -> Result<Vec<Value>> {
    let mut found = Vec::new();
    for page in 1.. {
      let (matches, pages) = self.search(query, "timestamp", page).await?;
      found.extend(matches);
      if page >= pages {
        break;
      }
    }
    Ok(found)
  }

  /// One page of search matches for `query`, the first by `sort` (`timestamp` or `score`) first,
  /// with the number of pages the search has.
  pub async fn search(&self, query: &str, sort: &str, page: u64) -> Result<(Vec<Value>, u64)> {
    let payload = self
      .get(
        SEARCH_MESSAGES,
        &[
          ("query", query.to_string()),
          ("count", SEARCH_PAGE_SIZE.to_string()),
          ("page", page.to_string()),
          ("sort", sort.to_string()),
          ("sort_dir", "desc".to_string()),
        ],
      )
      .await?;
    let messages = payload.get("messages").context("search.messages response has no messages")?;
    let matches = messages
      .get("matches")
      .and_then(Value::as_array)
      .context("search.messages response has no matches list")?
      .clone();
    let pages = messages
      .pointer("/paging/pages")
      .and_then(Value::as_u64)
      .context("search.messages response has no paging.pages")?;
    Ok((matches, pages))
  }

  async fn paged(&self, method: &str, mut query: Vec<(&str, String)>) -> Result<Vec<Value>> {
    let mut messages = Vec::new();
    loop {
      let payload = self.get(method, &query).await?;
      let page = payload
        .get("messages")
        .and_then(Value::as_array)
        .with_context(|| format!("{method} response has no messages list"))?;
      messages.extend(page.iter().cloned());
      let Some(cursor) = next_cursor(&payload) else {
        return Ok(messages);
      };
      query.retain(|(name, _)| *name != "cursor");
      query.push(("cursor", cursor));
    }
  }

  async fn get(&self, method: &str, query: &[(&str, String)]) -> Result<Value> {
    let Some(method) = READ_METHODS.into_iter().find(|read| *read == method) else {
      bail!("{method} is not an auto-reply read method");
    };
    let url = Url::parse_with_params(
      &format!("{}{method}", self.api_base),
      query.iter().map(|(name, value)| (*name, value.as_str())),
    )?;
    let mut response = self.send_get(method, url.clone()).await?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
      // Slack names the wait in Retry-After. The read waits it out once; a second 429 fails the read, and so does a wait
      // longer than MAX_RETRY_AFTER: the run ends, and the next run reads the burst again.
      let wait = retry_after(response.headers(), method)?;
      tracing::warn!(
        event = "slack_read_rate_limited",
        method,
        wait_secs = wait.as_secs(),
        "Slack answered 429; the read waits and runs again"
      );
      tokio::time::sleep(wait).await;
      read_counts::rate_limit_waited();
      response = self.send_get(method, url).await?;
    }
    checked_payload(response, method).await
  }

  async fn send_get(&self, method: &'static str, url: Url) -> Result<Response> {
    read_counts::request(method);
    Ok(self.http.get(url).bearer_auth(&self.token).timeout(READ_TIMEOUT).send().await?)
  }
}

fn text_field(payload: &Value, method: &str, field: &str) -> Result<String> {
  payload
    .get(field)
    .and_then(Value::as_str)
    .map(str::to_string)
    .with_context(|| format!("{method} response has no string {field}"))
}

/// The longest wait a 429 read takes. A longer Retry-After fails the read at once.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The wait that a 429 names in its `Retry-After` header: a whole number of seconds, as Slack sends it, and at most
/// `MAX_RETRY_AFTER`.
fn retry_after(headers: &HeaderMap, method: &str) -> Result<Duration> {
  let value = headers
    .get(RETRY_AFTER)
    .with_context(|| format!("{method} answered 429 without Retry-After"))?
    .to_str()
    .with_context(|| format!("{method} sent a Retry-After that is not text"))?;
  let seconds: u64 = value
    .trim()
    .parse()
    .with_context(|| format!("{method} sent Retry-After {value:?}, not a number of seconds"))?;
  let wait = Duration::from_secs(seconds);
  if wait > MAX_RETRY_AFTER {
    bail!(
      "{method} answered 429 with Retry-After {seconds} seconds; the read does not wait that long"
    );
  }
  Ok(wait)
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;
  use std::sync::Arc;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::Duration;

  use axum::response::IntoResponse;
  use axum::{Json, Router};
  use reqwest::StatusCode;
  use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
  use serde_json::json;
  use tokio::net::TcpListener;

  use super::{READ_METHODS, SlackReader, read_counts, retry_after};
  use crate::platforms::slack::slack_client::{
    CHAT_POST_MESSAGE, CONVERSATIONS_REPLIES, REACTIONS_ADD,
  };

  #[test]
  fn retry_after_is_the_seconds_a_429_names_up_to_a_minute_and_nothing_else() {
    let wait = |header: &'static str| {
      let headers = HeaderMap::from_iter([(RETRY_AFTER, HeaderValue::from_static(header))]);
      retry_after(&headers, "conversations.replies")
    };
    assert_eq!(wait("7").unwrap(), Duration::from_secs(7));
    assert_eq!(wait("60").unwrap(), Duration::from_secs(60));
    let error = wait("600").unwrap_err();
    assert!(format!("{error:#}").contains("600"), "{error:#}");
    assert!(wait("Wed, 21 Oct 2026 07:28:00 GMT").is_err());
    assert!(retry_after(&HeaderMap::new(), "conversations.replies").is_err());
  }

  #[tokio::test]
  async fn a_run_counts_each_page_and_the_second_try_after_a_429() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fake = Router::new().fallback(move || {
      let calls = Arc::clone(&calls);
      async move {
        let page = |cursor: &str| {
          Json(json!({"ok": true, "messages": [], "response_metadata": {"next_cursor": cursor}}))
        };
        match calls.fetch_add(1, Ordering::SeqCst) {
          0 => (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "0")]).into_response(),
          1 => page("second-page").into_response(),
          _ => page("").into_response(),
        }
      }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });
    let reader = SlackReader::new(base, "xoxp-test".to_string()).unwrap();

    let counts = read_counts::counted(async {
      reader.thread("C0TEST", "1765800000.000100".parse().unwrap()).await.unwrap();
      read_counts::current()
    })
    .await;

    assert_eq!(counts.requests, BTreeMap::from([(CONVERSATIONS_REPLIES, 3)]));
    assert_eq!(counts.rate_limits_waited, 1);
  }

  #[tokio::test]
  async fn a_write_method_is_refused_before_any_request() {
    let reader =
      SlackReader::new("http://127.0.0.1:9/api/".to_string(), "xoxp-test".to_string()).unwrap();
    for method in [CHAT_POST_MESSAGE, REACTIONS_ADD] {
      assert!(!READ_METHODS.contains(&method));
      let error = reader.get(method, &[]).await.expect_err("a write is refused");
      assert!(error.to_string().contains("not an auto-reply read method"), "{error}");
    }
  }
}
