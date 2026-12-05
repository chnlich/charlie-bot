//! The status click lines of a user message: each one marks done the Waiting on you item whose id it names. The task
//! fold reads them into a session's click facts, and an append reads them to mark the session's sidebar row for a fresh
//! probe.

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::waiting_item_id::valid_item_id;

/// The item id named by each matching status click line.
pub(crate) fn status_waiting_clicks(event: &ChatEvent, session_id: &str) -> Vec<String> {
  const HEADER: &str = "[Status · Waiting on you]";

  let Some(content) = event.get("content").and_then(CompactValue::as_str) else {
    return Vec::new();
  };
  let mut lines = content.lines();
  if lines.next() != Some(HEADER) {
    return Vec::new();
  }
  let mut clicks = Vec::new();
  for line in lines {
    let Some((number, reference)) = line.split_once(". ▸ Waiting on you · session ") else {
      continue;
    };
    if number.parse::<usize>().ok().is_none_or(|number| number == 0) {
      continue;
    }
    let Some((owner, reference)) = reference.split_once(" · item ") else {
      continue;
    };
    if owner != session_id {
      continue;
    }
    let Some((item_id, since)) = reference.split_once(" · since ") else {
      continue;
    };
    if valid_item_id(item_id) && !since.is_empty() {
      clicks.push(item_id.to_string());
    }
  }
  clicks
}
