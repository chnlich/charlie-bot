//! The open Waiting on you items of every open session, for a reader that follows them all (`session_news`) and for the
//! home page (`open_items`). It hides what the Status view shows as settled: an item that a done or reply click
//! answered, a login item that its login's state answered and a sudo item whose request no longer waits.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_services::session_news::{NewsItem, OpenItems};
use charliebot_store::Store;
use charliebot_store::metadata::{SessionStatus, UtcDateTime};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::derived_waiting;
use super::stored::stored_status;
use crate::login_wait;
use crate::waiting_id;

/// The kind of an item that asks the user to read a page and nothing else.
pub(crate) const READ_KIND: &str = "read";

/// The stored items of the open sessions: each session's row as the login merge takes it, the open session ids and
/// their names.
struct Stored {
  rows: Vec<Value>,
  open: HashSet<String>,
  names: HashMap<String, String>,
  unreadable: Vec<String>,
}

fn stored_items(store: &Store) -> anyhow::Result<Stored> {
  // Shared rows: nearly every active row on disk is a closed task that the listing drops, and owned rows would copy
  // each one first.
  let mut metas = store.list_session_rows(Some(SessionStatus::Active), None, None)?;
  metas.sort_by(|a, b| a.id.cmp(&b.id));
  let mut found = Stored {
    rows: Vec::new(),
    open: HashSet::new(),
    names: HashMap::new(),
    unreadable: Vec::new(),
  };
  for meta in metas {
    if store.status_task_state(&meta.id)? != "open" {
      continue;
    }
    found.open.insert(meta.id.clone());
    found.names.insert(meta.id.clone(), meta.name.clone());
    // One session with an unreadable status leaves the others readable, as an ancestor's status read does.
    let status = match stored_status(&meta) {
      Ok(Some(status)) if !status.waiting.is_empty() => status,
      Ok(_) => continue,
      Err(error) => {
        tracing::error!(session_id = %meta.id, error = ?error, "open_items_status_read_failed");
        found.unreadable.push(meta.id.clone());
        continue;
      }
    };
    let clicked = store.status_clicked(&meta.id)?;
    let mut items = Vec::new();
    for item in &status.waiting {
      let item_id = waiting_id::item_id(item);
      let answered = clicked.iter().any(|click| click.closes_item() && click.item_id == item_id);
      if answered {
        continue;
      }
      items.push(json!({
        "item_id": item_id,
        "kind": item.kind,
        "text": item.text,
        "context": item.context,
        "link": item.link,
        "since": item.since.map(UtcDateTime::to_str),
        "shown_since": item.since.map(UtcDateTime::to_str),
      }));
    }
    found.rows.push(json!({"session_id": meta.id, "name": meta.name, "waiting": items}));
  }
  Ok(found)
}

/// Every open item: the stored ones, the derived ones that an open session or `read_session` holds, and one item per
/// waiting login.
pub(crate) async fn open_items(
  features: &FeatureContext,
  read_session: &str,
) -> anyhow::Result<OpenItems> {
  let store = Arc::clone(&features.store);
  let mut stored = tokio::task::spawn_blocking(move || stored_items(&store)).await??;
  let mut holders = stored.open.clone();
  holders.insert(read_session.to_string());
  let derived = derived_waiting::items(features, read_session, Some(&holders), None)
    .await
    .map_err(super::stored::failure)?;
  let mut derived: Vec<Value> = derived
    .iter()
    .map(|item| {
      json!({
        "session_id": item.session_id,
        "text": item.text,
        "context": item.context,
        "link": item.link,
        "since": item.since.to_str(),
        "shown_since": item.since.to_str(),
        "task": item.task,
      })
    })
    .collect();
  let logins = login_wait::merge(features, None, "", "", &mut stored.rows, &mut derived)
    .map_err(super::stored::failure)?;

  let mut items = Vec::new();
  let item = |session_id: &str, value: &Value, since: &Value| -> anyhow::Result<NewsItem> {
    let text = value["text"].as_str().unwrap_or_default();
    let context = value["context"].as_str();
    let link = value["link"].as_str();
    Ok(NewsItem {
      session_id: session_id.to_string(),
      session_name: stored.names.get(session_id).cloned().unwrap_or_default(),
      item_id: charliebot_store::waiting_item_id::item_id(
        text,
        context.unwrap_or_default(),
        link.unwrap_or_default(),
      ),
      kind: value["kind"].as_str().map(str::to_string),
      text: text.to_string(),
      context: context.map(str::to_string),
      link: link.map(str::to_string),
      since: since.as_str().map(UtcDateTime::parse).transpose()?,
    })
  };
  // A login item is told once, by its merged row.
  for row in &stored.rows {
    let session_id = row["session_id"].as_str().unwrap_or_default();
    for value in row["waiting"].as_array().into_iter().flatten() {
      if value["login_target"].is_null() {
        items.push(item(session_id, value, &value["since"])?);
      }
    }
  }
  for value in &derived {
    if value["login_target"].is_null() {
      items.push(item(value["session_id"].as_str().unwrap_or_default(), value, &value["since"])?);
    }
  }
  for login in &logins {
    let session_id = login["sources"][0]["session_id"].as_str().unwrap_or_default();
    items.push(item(session_id, login, &login["shown_since"])?);
  }
  Ok(OpenItems { items, unreadable: stored.unreadable })
}

/// The `open_items` hook. No session reads, so the row of a failed derived source is held by the empty session id.
pub(crate) fn read_all(features: &FeatureContext) -> BoxFuture<'_, anyhow::Result<OpenItems>> {
  Box::pin(open_items(features, ""))
}
