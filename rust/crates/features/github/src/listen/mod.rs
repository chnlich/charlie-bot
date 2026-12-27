//! The pull-request listener: GitHub as a fourth listener platform, where a place is one pull request. GitHub cannot
//! reach this server, so the server polls (`poll`). A poll reads each listened pull request (`query`), turns what the
//! session has not received into messages (`news`), and stores them as `agent_message` inputs. The listener file of a
//! pull request, `listeners/github/<owner>.<repo>.<number>.json`, is the only state. The platform has no reply command
//! and no connection; `turn` states its rules to a session's turns.

use charliebot_core::github_rest::WEB_HOST;
use charliebot_services::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use futures_util::future::BoxFuture;
use serde_json::Value;

mod news;
pub mod poll;
mod query;
pub mod turn;

#[cfg(test)]
mod tests;

/// The platform name: the listener directory, the message block key and the CLI group.
pub const NAME: &str = charliebot_core::event_types::GITHUB_PLATFORM_KEY;

/// The label prefix of the session's armed wake for its pull-request messages.
pub const WAKE_PREFIX: &str = "github-follow";

/// One pull request, as its link or its listener key names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestRef {
  pub owner: String,
  pub repo: String,
  pub number: u64,
}

impl PullRequestRef {
  /// The listener key: the lower-case `owner.repo.number`, so a link's letter case names no second place. An owner
  /// name holds no `.` and the number is last, so the key reads back one way.
  pub fn key(&self) -> String {
    format!("{}.{}.{}", self.owner, self.repo, self.number).to_ascii_lowercase()
  }

  /// The pull request a listener key names.
  pub fn from_key(key: &str) -> Option<Self> {
    let (owner, rest) = key.split_once('.')?;
    let (repo, number) = rest.rsplit_once('.')?;
    Self::of(owner, repo, number)
  }

  /// The pull request a link names: `https://github.com/<owner>/<repo>/pull/<number>`, with any path, query or fragment
  /// inside the pull request.
  pub fn from_link(link: &str) -> Option<Self> {
    let link = link.trim();
    let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://"))?;
    let path = rest.strip_prefix(WEB_HOST)?.strip_prefix('/')?;
    let path = path.split(['?', '#']).next()?;
    let mut parts = path.split('/');
    let (owner, repo, pull, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (pull == "pull").then(|| Self::of(owner, repo, number))?
  }

  /// The reference of these parts, when each is a name GitHub can hold. The parts go into a query and a file name.
  fn of(owner: &str, repo: &str, number: &str) -> Option<Self> {
    let plain = |part: &str, extra: &[char]| {
      !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
    };
    let number = number.parse().ok().filter(|number| *number > 0)?;
    (plain(owner, &['-']) && plain(repo, &['-', '_', '.'])).then(|| Self {
      owner: owner.to_string(),
      repo: repo.to_string(),
      number,
    })
  }
}

fn no_key(_origin: &Value) -> Option<String> {
  None
}

fn no_origin(_key: &str) -> Option<Value> {
  None
}

fn no_thread_origin(_key: &str, _thread: &str) -> Option<Value> {
  None
}

/// A pull request is no thread: no summons names it, so every place function answers none.
static PLACE: ListenerPlace = ListenerPlace {
  key_of: no_key,
  channel_key_of: no_key,
  thread_of: no_key,
  origin_of_key: no_origin,
  thread_origin_in_channel: no_thread_origin,
};

/// The listener hook of GitHub. It reads nothing from GitHub at an attach: the link names the pull request, and the
/// next poll reads it, or says that it does not exist.
pub struct GithubListener;

impl ListenerPlatform for GithubListener {
  fn place(&self) -> &'static ListenerPlace {
    &PLACE
  }

  fn origin_field(&self) -> &'static str {
    "github_origin"
  }

  fn resolve_link<'a>(
    &'a self,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    Box::pin(async move {
      let pull = PullRequestRef::from_link(link)?;
      Some(Ok(ResolvedPlace {
        key: pull.key(),
        read_key: String::new(),
        label: format!("GitHub {}/{}#{}", pull.owner, pull.repo, pull.number),
        newest: None,
      }))
    })
  }

  fn wake_prefix(&self) -> &'static str {
    WAKE_PREFIX
  }

  fn wake_label(&self) -> String {
    WAKE_PREFIX.to_string()
  }

  fn session_reopened<'a>(
    &'a self,
    _session_id: &'a str,
    _request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    // An archived session's places are gone by the next poll, and a listener file holds what was received, so a
    // reopened session needs no catch-up of its own.
    Box::pin(async { Ok(()) })
  }

  fn is_operator(&self, _sender: &str) -> anyhow::Result<bool> {
    // The operator's own account is one of ours, whose posts are no messages, so every person who writes one is another.
    Ok(false)
  }

  fn scope_of_key(&self, _key: &str) -> &'static str {
    "pull_request"
  }

  fn holds_archive(&self) -> bool {
    true
  }

  fn listens_for_manager(&self) -> bool {
    true
  }
}
