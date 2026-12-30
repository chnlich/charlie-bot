//! The stored web status of a session: the `WebStatus` record, the keys it is stored under, and the write gate that
//! holds each `web_status` metadata write to that record's shape.
//!
//! `status.rs` sets the record. `read_stored` and `stored_goal` read it here, as a leaf that the reply's checks can
//! reach without the status module. `entry.rs` registers `validate_session_fields` with the metadata slot of the
//! `web_status` field, so every write to that field passes the gate.
//!
//! A session a chat thread opened keeps Waiting on you empty: it asks in its own thread instead. `read_stored` counts
//! its stored items as none for every reader, and the derived-items read keeps its rows out of every status read and
//! out of `login_marks`. The file keeps the items until the session's next status set.

use std::collections::HashSet;

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{OpenWaitingRow, StatusHolds};
use charliebot_services::thread_origin::platform_of;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
pub(crate) use charliebot_store::sidebar_state::{KEEP_IMPROVING, QUOTA_PACED};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::metadata::WaitingItem;

/// The key of the Goal text in the stored record and in the status payload.
pub(crate) const GOAL_FIELD: &str = "goal";
/// The key of the Now text.
pub(crate) const NOW_FIELD: &str = "now";
/// The key of the open milestones between the session and its Goal.
pub(crate) const REMAINING_FIELD: &str = "remaining";
/// The digest field of a `remaining` cold-read record: the SHA-256 of the lists the probe read. The store gate does
/// not key on it; a record's presence after the turn's last input is what counts.
pub(crate) const REMAINING_SHA256: &str = "remaining_sha256";
/// The digest field of a `now` cold-read record: the SHA-256 of the Now text that the read judged.
pub(crate) const NOW_SHA256: &str = "now_sha256";
/// The key of the Waiting on you items.
pub(crate) const WAITING_FIELD: &str = "waiting";
/// The key of the time the last set stored the record.
pub(crate) const UPDATED_AT_FIELD: &str = "updated_at";
/// The key of the time the stored items were last confirmed: by a confirm, or by a set that stored the record.
pub(crate) const CONFIRMED_AT_FIELD: &str = "confirmed_at";

/// The session status holds the improvement and quota_paced marks, the items, the time the last set stored them, and the time they
/// were last confirmed. Each field serializes under the key constant of its name, so a field keeps the name of its
/// constant.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebStatus {
  #[serde(default)]
  pub(crate) keep_improving: bool,
  #[serde(default)]
  pub(crate) quota_paced: bool,
  pub(crate) goal: Option<String>,
  pub(crate) now: Option<String>,
  pub(crate) waiting: Vec<WaitingItem>,
  /// The open milestones between the session and its Goal, in the order the work reaches them.
  #[serde(default)]
  pub(crate) remaining: Vec<String>,
  #[serde(default = "UtcDateTime::now")]
  pub(crate) updated_at: UtcDateTime,
  /// The last confirmation of every stored item. A record stored before the field existed reads `None` until its next
  /// confirm or set.
  #[serde(default)]
  pub(crate) confirmed_at: Option<UtcDateTime>,
}

/// The status's waiting items with `since` and `since_exact` filled in.
///
/// An item stored before the fields existed has no start time of its own; the status's `updated_at` is the lower
/// bound, so the item reads with `since_exact` false.
pub(crate) fn effective_waiting(status: &WebStatus) -> Vec<WaitingItem> {
  status
    .waiting
    .iter()
    .map(|item| match (item.since, item.since_exact) {
      (Some(_), Some(_)) => item.clone(),
      _ => WaitingItem {
        since: Some(item.since.unwrap_or(status.updated_at)),
        since_exact: Some(item.since_exact.unwrap_or(false)),
        ..item.clone()
      },
    })
    .collect()
}

/// The time the Status view counts a waiting item's age from: the later of its start and the status's last
/// confirmation, so each confirm or set restarts the age of every item it keeps. The start itself, which a click
/// carries, does not move. `item` carries its start time, as `effective_waiting` gives it.
pub(crate) fn shown_since(item: &WaitingItem, confirmed_at: Option<UtcDateTime>) -> UtcDateTime {
  let since = item.since.expect("an effective waiting item carries its start time");
  confirmed_at.map_or(since, |confirmed| confirmed.max(since))
}

/// The status a session stores, or `None` before its first set. An unreadable status is an error that names the session.
/// A session a chat thread opened counts its stored Waiting on you items as none: it asks in its own thread instead.
pub(crate) fn read_stored(meta: &SessionMetadata) -> anyhow::Result<Option<WebStatus>> {
  let mut status = decode_stored(meta)?;
  if let Some(status) = status.as_mut() {
    mask_thread_waiting(status, meta);
  }
  Ok(status)
}

/// The stored record with every field as the file holds it, for the one write that must keep the fields it does not
/// own: the confirm's stamp keeps a thread session's stored items while its reads count them as none.
pub(crate) fn read_stored_written(meta: &SessionMetadata) -> anyhow::Result<Option<WebStatus>> {
  decode_stored(meta)
}

/// The stored record decoded as the file holds it.
fn decode_stored(meta: &SessionMetadata) -> anyhow::Result<Option<WebStatus>> {
  match meta.extra.get(event_types::WEB_STATUS) {
    None | Some(Value::Null) => Ok(None),
    Some(value) => Ok(Some(serde_json::from_value(value.clone()).map_err(|error| {
      anyhow::anyhow!("session {} holds an unreadable web status: {error}", meta.id)
    })?)),
  }
}

/// A session a chat thread opened counts its stored Waiting on you items as none.
pub(crate) fn mask_thread_waiting(status: &mut WebStatus, meta: &SessionMetadata) {
  if platform_of(meta).is_some() {
    status.waiting.clear();
  }
}

/// The rows whose holder shows them: a session a chat thread opened asks in its own thread, so the rows it holds
/// stay out of every status read. A holder whose metadata cannot be read keeps its rows, as before this rule.
pub(crate) fn visible_rows(
  features: &FeatureContext,
  rows: Vec<OpenWaitingRow>,
) -> Vec<OpenWaitingRow> {
  let mut threads = HashSet::new();
  for session_id in rows.iter().map(|row| row.session_id.as_str()).collect::<HashSet<_>>() {
    match features.store.read_metadata_fresh(session_id) {
      Ok(Some(meta)) if platform_of(&meta).is_some() => {
        threads.insert(session_id.to_string());
      }
      Ok(_) => {}
      Err(error) => {
        tracing::warn!(
          session_id,
          error = %format!("{error:?}"),
          "derived_waiting_holder_metadata_unreadable"
        );
      }
    }
  }
  rows.into_iter().filter(|row| !threads.contains(&row.session_id)).collect()
}

/// The open work the session's stored status lists: whether a Waiting on you item of any kind stands, and the Remaining
/// items.
pub fn status_holds(meta: &SessionMetadata) -> anyhow::Result<StatusHolds> {
  let status = read_stored(meta)?;
  Ok(StatusHolds {
    waiting: status.as_ref().is_some_and(|status| !status.waiting.is_empty()),
    remaining: status.map(|status| status.remaining).unwrap_or_default(),
  })
}

/// The status Goal text the session stores, or `None` before it sets one. An unreadable status is an error that names
/// the session.
pub(crate) fn stored_goal(meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
  Ok(read_stored(meta)?.and_then(|status| status.goal))
}

/// The write gate of the web reply session fields. A `web_status` value that is neither null nor a stored status
/// returns the refusal message; a passing value is normalized in place, so the store keeps the record's shape. A
/// `status_checks` value must be a boolean.
pub(crate) fn validate_session_fields(values: &mut Map<String, Value>) -> Option<String> {
  if let Some(status) = values.get_mut(event_types::WEB_STATUS)
    && !normalize_web_status(status)
  {
    return Some("web_status must be a WebStatus or null".to_string());
  }
  if values.get(event_types::STATUS_CHECKS).is_some_and(|value| !value.is_boolean()) {
    return Some(format!("{} must be true or false", event_types::STATUS_CHECKS));
  }
  None
}

/// Normalizes a stored status in place: drops keys outside the record, fills each missing key with its default, and
/// checks each item's shape. Returns false when the value breaks the shape.
fn normalize_web_status(value: &mut Value) -> bool {
  if value.is_null() {
    return true;
  }
  let Some(status) = value.as_object_mut() else { return false };
  status.retain(|name, _| {
    [
      KEEP_IMPROVING,
      QUOTA_PACED,
      GOAL_FIELD,
      NOW_FIELD,
      REMAINING_FIELD,
      WAITING_FIELD,
      UPDATED_AT_FIELD,
      CONFIRMED_AT_FIELD,
    ]
    .contains(&name.as_str())
  });
  for name in [GOAL_FIELD, NOW_FIELD] {
    if status.get(name).is_some_and(|field| {
      !field.is_null()
        && (!field.is_string() || field.as_str().is_some_and(|text| text.trim().is_empty()))
    }) {
      return false;
    }
    status.entry(name.to_string()).or_insert(Value::Null);
  }
  for mark in [KEEP_IMPROVING, QUOTA_PACED] {
    if !status.entry(mark).or_insert(json!(false)).is_boolean() {
      return false;
    }
  }
  let remaining = status.entry(REMAINING_FIELD.to_string()).or_insert_with(|| json!([]));
  let Some(milestones) = remaining.as_array() else { return false };
  if milestones
    .iter()
    .any(|milestone| !milestone.as_str().is_some_and(|text| !text.trim().is_empty()))
  {
    return false;
  }
  let waiting = status.entry(WAITING_FIELD.to_string()).or_insert_with(|| json!([]));
  let Some(items) = waiting.as_array_mut() else { return false };
  for item in items {
    let Some(item) = item.as_object_mut() else { return false };
    if item.keys().any(|name| {
      !["text", "context", "link", "kind", "since", "since_exact"].contains(&name.as_str())
    }) {
      return false;
    }
    if !item.get("text").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty()) {
      return false;
    }
    if item.get("link").is_some_and(|link| !link.is_null() && !link.is_string()) {
      return false;
    }
    if item.get("kind").is_some_and(|kind| !kind.is_null() && !kind.is_string()) {
      return false;
    }
    match item.get("context") {
      None => {}
      Some(Value::Null) => {
        item.remove("context");
      }
      Some(Value::String(context)) if !context.trim().is_empty() => {}
      Some(_) => return false,
    }
    // `since` and `since_exact` are written by the server; an item stored before they existed carries neither, so a
    // null reads as absent, the same as a key the item leaves out.
    match item.get("since") {
      None => {}
      Some(Value::Null) => {
        item.remove("since");
      }
      Some(Value::String(value)) if UtcDateTime::parse(value).is_ok() => {}
      Some(_) => return false,
    }
    match item.get("since_exact") {
      None => {}
      Some(Value::Null) => {
        item.remove("since_exact");
      }
      Some(Value::Bool(_)) => {}
      Some(_) => return false,
    }
    item.entry("link".to_string()).or_insert(Value::Null);
  }
  let confirmed_at = status.entry(CONFIRMED_AT_FIELD.to_string()).or_insert(Value::Null);
  if !confirmed_at.is_null()
    && !confirmed_at.as_str().is_some_and(|value| UtcDateTime::parse(value).is_ok())
  {
    return false;
  }
  let updated_at = status
    .entry(UPDATED_AT_FIELD.to_string())
    .or_insert_with(|| Value::String(UtcDateTime::now().to_str()));
  updated_at.as_str().is_some_and(|value| UtcDateTime::parse(value).is_ok())
}
