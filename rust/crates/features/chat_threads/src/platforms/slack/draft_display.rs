//! How a Slack draft's card shows it: the target as a person names it, and the body's mention, channel and link tokens
//! as Slack will show them. Names are read with the operator's token when the card is read. A name that cannot be read
//! stays as its raw id or token, and the sent bytes are always the registered body. `draft_recipients` reads a draft's
//! recipients through the same `NameReader`.

use std::collections::HashMap;
use std::time::Duration;

use charliebot_core::slack_permalink;
use charliebot_services::draft::{DraftDisplay, DraftPart, DraftPartKind};
use reqwest::{Client, Url};
use serde_json::Value;

use crate::platforms::slack::slack_client::{
  CHANNEL, CONVERSATIONS_INFO, USER, USERGROUPS_LIST, USERS_INFO,
};

const PLATFORM_NAME: &str = "Slack";
const APP_URL: &str = "https://slack.com/";
/// The bound on each name read of a card.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The Web API reads that resolve a card's names.
pub(crate) struct NameReader {
  http: Client,
  api_base: String,
  token: String,
}

impl NameReader {
  pub(crate) fn new(http: Client, api_base: String, token: String) -> Self {
    Self { http, api_base, token }
  }

  /// The names `users.info` gives for one user, the display name before the real name and no empty one, or `None`
  /// when the read fails.
  pub(crate) async fn user_names(&self, id: &str) -> Option<Vec<String>> {
    let payload = self.read(USERS_INFO, &[(USER, id)]).await?;
    let names = ["/user/profile/display_name", "/user/profile/real_name"]
      .iter()
      .filter_map(|pointer| payload.pointer(pointer).and_then(Value::as_str))
      .filter(|name| !name.is_empty())
      .map(str::to_string);
    Some(names.collect())
  }

  /// The payload of an `ok` answer to one read, else `None` with the failure logged.
  pub(crate) async fn read(&self, method: &str, query: &[(&str, &str)]) -> Option<Value> {
    let mut url = Url::parse(&format!("{}{method}", self.api_base)).ok()?;
    url.query_pairs_mut().extend_pairs(query);
    let response = async {
      let response =
        self.http.get(url).bearer_auth(&self.token).timeout(READ_TIMEOUT).send().await?;
      response.bytes().await
    }
    .await;
    let payload: Option<Value> = match &response {
      Ok(body) => serde_json::from_slice(body).ok(),
      Err(_) => None,
    };
    let payload = payload.filter(|payload| payload["ok"] == true);
    if payload.is_none() {
      tracing::warn!(event = "slack_draft_name_unresolved", method, ?query);
    }
    payload
  }
}

/// The display of one registered draft.
pub(crate) async fn display(reader: NameReader, target: &Value, body: &str) -> DraftDisplay {
  let mut names = Names { reader, users: HashMap::new() };
  let thread = target.get("thread").and_then(Value::as_str);
  let (target_name, target_url) = match target.get("channel").and_then(Value::as_str) {
    Some(channel) => {
      let mut name = names.channel(channel).await.unwrap_or_else(|| channel.to_string());
      let url = match thread {
        Some(thread) => {
          name.push_str(" · thread");
          slack_permalink::message_link(channel, thread)
        }
        None => format!("{APP_URL}archives/{channel}"),
      };
      (name, url)
    }
    None => {
      let ids: Vec<&str> = target
        .get("users")
        .and_then(Value::as_array)
        .map(|users| users.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
      let mut people = Vec::new();
      for id in &ids {
        people.push(names.user(id).await.unwrap_or_else(|| (*id).to_string()));
      }
      let kind = if ids.len() == 1 { "DM" } else { "group DM" };
      let url = match ids.as_slice() {
        [only] => format!("{APP_URL}app_redirect?channel={only}"),
        _ => format!("{APP_URL}messages"),
      };
      (format!("{kind} with {}", people.join(", ")), url)
    }
  };
  DraftDisplay {
    platform_name: PLATFORM_NAME.to_string(),
    target: target_name,
    title: None,
    action: None,
    target_url: Some(target_url),
    parts: names.parts(body).await,
  }
}

struct Names {
  reader: NameReader,
  /// The users read for this card, so that one id is read once.
  users: HashMap<String, Option<String>>,
}

impl Names {
  async fn user(&mut self, id: &str) -> Option<String> {
    if let Some(name) = self.users.get(id) {
      return name.clone();
    }
    let name = self.reader.user_names(id).await.and_then(|names| names.into_iter().next());
    self.users.insert(id.to_string(), name.clone());
    name
  }

  /// `#name` of a channel, or `DM with <name>` of a direct message's channel.
  async fn channel(&mut self, id: &str) -> Option<String> {
    let payload = self.reader.read(CONVERSATIONS_INFO, &[(CHANNEL, id)]).await?;
    if let Some(user) = payload.pointer("/channel/user").and_then(Value::as_str) {
      let person = self.user(user).await?;
      return Some(format!("DM with {person}"));
    }
    let name = payload.pointer("/channel/name").and_then(Value::as_str)?;
    Some(format!("#{name}"))
  }

  async fn group(&mut self, id: &str) -> Option<String> {
    let payload = self.reader.read(USERGROUPS_LIST, &[]).await?;
    let groups = payload.get("usergroups")?.as_array()?;
    let group = groups.iter().find(|group| group["id"] == id)?;
    Some(format!("@{}", group["handle"].as_str()?))
  }

  /// The body split into plain text and the tokens Slack shows as names and links.
  async fn parts(&mut self, body: &str) -> Vec<DraftPart> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut rest = body;
    while let Some(open) = rest.find('<') {
      let Some(length) = rest[open + 1..].find(['>', '<', '\n']) else { break };
      let close = open + 1 + length;
      if rest.as_bytes()[close] != b'>' {
        text.push_str(&rest[..close]);
        rest = &rest[close..];
        continue;
      }
      text.push_str(&rest[..open]);
      match self.token(&rest[open + 1..close]).await {
        Some(part) => {
          push_text(&mut parts, &mut text);
          parts.push(part);
        }
        None => text.push_str(&rest[open..=close]),
      }
      rest = &rest[close + 1..];
    }
    text.push_str(rest);
    push_text(&mut parts, &mut text);
    parts
  }

  /// The part one `<token>` shows as, or `None` when it stays as written.
  async fn token(&mut self, token: &str) -> Option<DraftPart> {
    let (head, label) = match token.split_once('|') {
      Some((head, label)) => (head, Some(label).filter(|label| !label.is_empty())),
      None => (token, None),
    };
    let mention = |text: String| Some(DraftPart { kind: DraftPartKind::Mention, text, href: None });
    if let Some(id) = head.strip_prefix('@') {
      return mention(format!("@{}", self.user(id).await?));
    }
    if let Some(id) = head.strip_prefix('#') {
      return match label {
        Some(label) => mention(format!("#{label}")),
        None => mention(self.channel(id).await?),
      };
    }
    if let Some(id) = head.strip_prefix("!subteam^") {
      return match label {
        Some(label) => mention(format!("@{}", label.trim_start_matches('@'))),
        None => mention(self.group(id).await?),
      };
    }
    if matches!(head, "!here" | "!channel" | "!everyone") {
      return mention(format!("@{}", &head[1..]));
    }
    if ["http://", "https://", "mailto:"].iter().any(|scheme| head.starts_with(scheme)) {
      let href = unescape(head);
      let text = label.map_or_else(|| href.clone(), unescape);
      return Some(DraftPart { kind: DraftPartKind::Link, text, href: Some(href) });
    }
    None
  }
}

fn push_text(parts: &mut Vec<DraftPart>, text: &mut String) {
  if !text.is_empty() {
    parts.push(DraftPart::text(unescape(&std::mem::take(text))));
  }
}

/// Slack's three control-character escapes, shown as the characters they stand for.
pub(crate) fn unescape(text: &str) -> String {
  text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}
