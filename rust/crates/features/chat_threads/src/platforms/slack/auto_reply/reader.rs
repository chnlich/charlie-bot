//! The operator's Slack reads for the auto-reply. Every call is a GET with the user token, and a
//! method outside `READ_METHODS` is refused before any request is sent, so the auto-reply cannot
//! write to Slack.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_compat::http_client::{self, Settings};
use reqwest::{Client, Url};
use serde_json::Value;

use super::ts::SlackTs;
use crate::platforms::slack::slack_client::{
  AUTH_TEST, CHAT_GET_PERMALINK, CONVERSATIONS_HISTORY, CONVERSATIONS_INFO, CONVERSATIONS_REPLIES,
  SEARCH_MESSAGES, USERS_INFO, checked_payload,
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

/// The order of a Slack search's matches. Both orders are descending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchSort {
  /// Slack's relevance score: the best match first.
  Score,
  /// The message time: the newest match first.
  Timestamp,
}

impl SearchSort {
  /// The value of Slack's `sort` parameter for this order.
  fn param(self) -> &'static str {
    match self {
      SearchSort::Score => "score",
      SearchSort::Timestamp => "timestamp",
    }
  }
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

  /// One page of search matches for `query`, the first by `sort` (`timestamp` or `score`) first,
  /// with the number of pages the search has.
  pub async fn search(
    &self,
    query: &str,
    sort: SearchSort,
    page: u64,
  ) -> Result<(Vec<Value>, u64)> {
    let payload = self
      .get(
        SEARCH_MESSAGES,
        &[
          ("query", query.to_string()),
          ("count", SEARCH_PAGE_SIZE.to_string()),
          ("page", page.to_string()),
          ("sort", sort.param().to_string()),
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
      let cursor = payload
        .pointer("/response_metadata/next_cursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
      let Some(cursor) = cursor else {
        return Ok(messages);
      };
      query.retain(|(name, _)| *name != "cursor");
      query.push(("cursor", cursor));
    }
  }

  async fn get(&self, method: &str, query: &[(&str, String)]) -> Result<Value> {
    if !READ_METHODS.contains(&method) {
      bail!("{method} is not an auto-reply read method");
    }
    let url = Url::parse_with_params(
      &format!("{}{method}", self.api_base),
      query.iter().map(|(name, value)| (*name, value.as_str())),
    )?;
    let response = self.http.get(url).bearer_auth(&self.token).timeout(READ_TIMEOUT).send().await?;
    checked_payload(response, method).await
  }
}

fn text_field(payload: &Value, method: &str, field: &str) -> Result<String> {
  payload
    .get(field)
    .and_then(Value::as_str)
    .map(str::to_string)
    .with_context(|| format!("{method} response has no string {field}"))
}

#[cfg(test)]
mod tests {
  use super::{READ_METHODS, SlackReader};
  use crate::platforms::slack::slack_client::{CHAT_POST_MESSAGE, REACTIONS_ADD};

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
