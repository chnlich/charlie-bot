//! What every session has for someone who follows them all: the open Waiting on you items and the web replies. The
//! package that owns both registers one reader (`RuntimeHooks::session_news`); another feature reads it through the
//! hooks. This module holds what the reader answers.

use charliebot_store::metadata::UtcDateTime;

/// One open Waiting on you item of one session. Every text is as its session wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewsItem {
  pub session_id: String,
  pub session_name: String,
  /// Derived from the item's text, context and link, so a changed item has a new id.
  pub item_id: String,
  pub kind: Option<String>,
  pub text: String,
  pub context: Option<String>,
  pub link: Option<String>,
  pub since: Option<UtcDateTime>,
}

/// One web reply of one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewsReply {
  pub session_id: String,
  pub session_name: String,
  pub at: UtcDateTime,
  pub text: String,
}

/// Every open Waiting on you item, `read` items included, and the sessions whose stored status could not be read.
#[derive(Clone, Debug, Default)]
pub struct OpenItems {
  pub items: Vec<NewsItem>,
  pub unreadable: Vec<String>,
}

/// The reader's answer: every open item, and the replies later than the asked time, oldest first.
#[derive(Clone, Debug, Default)]
pub struct SessionNews {
  pub items: Vec<NewsItem>,
  pub replies: Vec<NewsReply>,
}
