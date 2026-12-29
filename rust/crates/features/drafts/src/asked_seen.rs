//! What the operator was looking at when they wrote the message that a draft names: the Waiting on you items that the
//! message answers, the card that the draft replaces, and the pages that the message comments on or an answered item
//! links.
//!
//! Each of them is older than the message, so no text that an agent wrote after the words reads as something the
//! operator saw. One that is newer or cannot be read is left out. The words then stand alone, and the cold read leaves
//! an unclear order for the operator's click.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use charliebot_compat::file_urls;
use charliebot_core::event_types;
use charliebot_core::page_answer_message;
use charliebot_core::timefmt;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::waiting_item_id::web_status_items;
use charliebot_store::{ChatEvent, clicked_items};
use charliebot_tasks::plan_close_check::html_text_with_addresses;
use serde_json::Value;

use crate::asked_message::{MESSAGE_CHARS, Message};
use crate::log;

/// The most characters of one page's text.
const PAGE_CHARS: usize = 40_000;

/// The items, the card and the pages, in this order. `before` holds the session's events older than `named`, whose
/// text is `words`. `replaces` is the id of the card that the new draft replaces.
pub(crate) async fn messages(
  before: &[Value],
  named: &Value,
  words: &str,
  session_id: &str,
  replaces: Option<&str>,
) -> Vec<Message> {
  let mut links: Vec<String> =
    page_answer_message::sections(words).into_iter().map(|(page, _)| page.to_string()).collect();
  let mut messages = Vec::new();
  let is = |event: &Value, kind: &str| log::value_text(event, "type") == kind;
  if let Some(status) = before.iter().rfind(|event| is(event, event_types::WEB_STATUS)) {
    let status = ChatEvent::from_value(status);
    let items = web_status_items(&status);
    for (id, _) in clicked_items(words, session_id) {
      if let Some(item) = items.iter().find(|item| item.id == id) {
        let text = format!("{}\n{}", item.text, item.context);
        messages.push(Message::other("waiting item", text.trim(), MESSAGE_CHARS));
        links.push(item.link.to_string());
      }
    }
  }
  let card = replaces.and_then(|id| {
    before.iter().find(|event| {
      is(event, event_types::DRAFT_REGISTERED) && log::value_text(event, log::DRAFT_ID) == id
    })
  });
  if let Some(card) = card {
    let text = format!(
      "{}\n\n{}",
      log::value_text(card, log::TARGET_LABEL),
      log::value_text(card, log::BODY)
    );
    messages.push(Message::other("draft card", &text, MESSAGE_CHARS));
  }
  if let Ok(written) = UtcDateTime::parse(log::value_text(named, "timestamp")) {
    messages.extend(pages(&links, written).await);
  }
  messages
}

/// The text of each page that `links` name, once each. A page that is left out for an error is logged.
async fn pages(links: &[String], written: UtcDateTime) -> Vec<Message> {
  let mut paths: Vec<PathBuf> = Vec::new();
  for link in links {
    if let Ok(Some(path)) = file_urls::host_file(Some(link))
      && !paths.contains(&path)
    {
      paths.push(path);
    }
  }
  let read = tokio::task::spawn_blocking(move || {
    let mut pages = Vec::new();
    for path in paths {
      match page_text(&path, written) {
        Ok(Some(text)) => pages.push(Message::other("page", &text, PAGE_CHARS)),
        Ok(None) => {}
        Err(error) => {
          tracing::warn!(page = %path.display(), error = %format!("{error:#}"), "asked_page_unread");
        }
      }
    }
    pages
  });
  read.await.unwrap_or_else(|error| {
    tracing::warn!(%error, "asked_pages_unread");
    Vec::new()
  })
}

/// The text of the page at `path`, or `None` when it is no HTML file or was changed at or after `written`.
fn page_text(path: &Path, written: UtcDateTime) -> anyhow::Result<Option<String>> {
  let extension = path.extension().and_then(OsStr::to_str).unwrap_or_default();
  if !["html", "htm"].iter().any(|html| extension.eq_ignore_ascii_case(html)) || !path.is_file() {
    return Ok(None);
  }
  let mut file = File::open(path)?;
  let mut source = String::new();
  file.read_to_string(&mut source)?;
  // The inode change time: a rename into place and a set modification time leave the modification time old. It is read
  // after the text, so a write during the read counts too.
  let metadata = file.metadata()?;
  let changed = timefmt::file_time_ns(metadata.ctime(), metadata.ctime_nsec());
  if changed >= written.into_inner().unix_timestamp_nanos() {
    return Ok(None);
  }
  html_text_with_addresses(&source).map(Some)
}
