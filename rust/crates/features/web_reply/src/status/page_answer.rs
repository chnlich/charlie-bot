//! The page-answer close: a user message that picks every open question of an artifact page closes each `takeoff`
//! Waiting on you item of the receiving session that links the page. `runtime/tasks` calls [`answered_items`] at the
//! admission of a user message, before the event is built, and [`notify_answered`] after the event that carries the
//! close is stored. Every failure of the page check closes nothing and never rejects the message: the caller logs the
//! reason and admits the message exactly as today.
//!
//! The rule, in the order it reads: the message has the form `charliebot_core::page_answer_message` reads; the candidates are the session's own stored `takeoff` items whose
//! link resolves to that page; the page is read from disk at that moment and the answer is complete when the page has
//! at least one open question and this one message picks every open question, and no draft card of the page carries an
//! unsent message (the test of `features/drafts`, reached through the drafts service). "Open" follows the resolved-fork
//! contract through the registry's page-forks reader, so an open question with no number counts as unanswered.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use charliebot_compat::file_urls;
use charliebot_core::waiting_kind::TAKEOFF;
use charliebot_core::{page_answer_message, paths};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::PageAnswerClose;
use charliebot_store::StoreError;
use futures_util::future::BoxFuture;

use super::confirmation::notify_pages;
use super::stored::stored_status;
use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;
use crate::waiting_id;

/// The item ids a complete page answer of `content` closes for `session_id`, in id order; empty for every other
/// input. The page's open questions are read off the runtime's worker threads, never on the async worker.
pub(crate) async fn answered_items(
  features: &FeatureContext,
  session_id: &str,
  content: &str,
) -> anyhow::Result<Vec<String>> {
  let Some(page_reference) = page_answer_message::page(content) else {
    return Ok(Vec::new());
  };
  // The header's page path resolves the way an item link does: a host file path, its query and fragment dropped.
  let Ok(Some(page_path)) = file_urls::host_file(Some(page_reference)) else {
    return Ok(Vec::new());
  };
  let page = paths::realpath(&page_path);
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| anyhow::anyhow!("{}", StoreError::session_not_found(session_id)))?;
  let Some(status) = stored_status(&meta).map_err(into_anyhow)? else {
    return Ok(Vec::new());
  };
  let candidates = candidates(&status.waiting, &page);
  if candidates.is_empty() {
    return Ok(Vec::new());
  }
  let references: HashSet<String> =
    page_answer_message::entries(content).into_iter().map(|entry| entry.reference).collect();
  let numbers = open_fork_numbers(features, page.clone()).await?;
  let complete = !numbers.is_empty()
    && numbers
      .iter()
      .all(|number| number.as_ref().is_some_and(|n| references.contains(&format!("Q{n}"))));
  if !complete || !features.hooks.draft_ops()?.page_is_settled(features, &page).await? {
    return Ok(Vec::new());
  }
  let mut ids: Vec<String> = candidates.iter().map(|item| waiting_id::item_id(item)).collect();
  ids.sort();
  ids.dedup();
  Ok(ids)
}

/// The `web_status_subtree` notice to the session's own page and its ancestors' pages, sent after the event that
/// carries the close is stored, so a page answered in its own tab updates the Status view open in another tab.
pub(crate) async fn notify_answered(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<()> {
  notify_pages(features, session_id, true).await.map_err(into_anyhow)
}

/// The session's own stored `takeoff` items that link a host file, each with the file's real path.
async fn takeoff_pages(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Vec<(String, PathBuf)>> {
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| anyhow::anyhow!("{}", StoreError::session_not_found(session_id)))?;
  let Some(status) = stored_status(&meta).map_err(into_anyhow)? else {
    return Ok(Vec::new());
  };
  Ok(
    status
      .waiting
      .iter()
      .filter_map(|item| Some((waiting_id::item_id(item), takeoff_page(item)?)))
      .collect(),
  )
}

/// The file a `takeoff` item links, resolved the way the status code resolves item links: `host_file` drops the query
/// and the fragment, and `realpath` canonicalizes it.
fn takeoff_page(item: &WaitingItem) -> Option<PathBuf> {
  if item.kind.as_deref() != Some(TAKEOFF) {
    return None;
  }
  let path = file_urls::host_file(item.link.as_deref()).ok().flatten()?;
  Some(paths::realpath(&path))
}

/// The hook `entry.rs` registers: the functions boxed into the registry's fn pointers.
pub(crate) fn close() -> PageAnswerClose {
  PageAnswerClose {
    answered_items: answered_items_fn,
    notify_answered: notify_answered_fn,
    takeoff_pages: takeoff_pages_fn,
  }
}

fn answered_items_fn<'a>(
  features: &'a FeatureContext,
  session_id: &'a str,
  content: &'a str,
) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
  Box::pin(answered_items(features, session_id, content))
}

fn takeoff_pages_fn<'a>(
  features: &'a FeatureContext,
  session_id: &'a str,
) -> BoxFuture<'a, anyhow::Result<Vec<(String, PathBuf)>>> {
  Box::pin(takeoff_pages(features, session_id))
}

fn notify_answered_fn<'a>(
  features: &'a FeatureContext,
  session_id: &'a str,
) -> BoxFuture<'a, anyhow::Result<()>> {
  Box::pin(notify_answered(features, session_id))
}

fn into_anyhow(error: WebReplyError) -> anyhow::Error {
  match error {
    WebReplyError::Failed(error) => error,
    WebReplyError::Refused { detail, .. } => anyhow::anyhow!("{detail}"),
  }
}

/// The session's own stored `takeoff` items whose link resolves to `page`.
fn candidates<'a>(items: &'a [WaitingItem], page: &Path) -> Vec<&'a WaitingItem> {
  items.iter().filter(|item| takeoff_page(item).is_some_and(|path| path == page)).collect()
}

/// The normalized `span.fn` number of each open fork of `page`, read through the registry's page-forks reader on a
/// blocking thread. An unreadable or unparsable page is the error this returns, which the caller logs.
async fn open_fork_numbers(
  features: &FeatureContext,
  page: PathBuf,
) -> anyhow::Result<Vec<Option<String>>> {
  let reader = features.hooks.page_forks()?;
  let read = tokio::task::spawn_blocking(move || reader.open_fork_numbers(&page));
  read.await.map_err(|error| anyhow::anyhow!("the page-forks read stopped: {error}"))?
}
