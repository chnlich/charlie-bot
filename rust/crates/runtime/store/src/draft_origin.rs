//! Which session holds the state of a draft that a log carries. A clone or elone log opens with a copy of its source's
//! events (`session_fork`), registrations included. The session that registered a draft holds its one state: every copy
//! reads, locks and writes there while that session is in the store.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use charliebot_cli_common::draft::{DRAFT_ID, REPLACES};
use charliebot_core::event_types::{
  CLONE_START, DRAFT_FAILED, DRAFT_HELD, DRAFT_REGISTERED, DRAFT_SENT, DRAFT_WITHDRAWN,
};

use crate::event_origin;
use crate::{ChatEvent, ChatEventHistory, CompactValue, Store, StoreResult};

/// The event types a draft log holds: a draft's state, and the fork markers that name its source.
const DRAFT_LOG_TYPES: [&str; 6] =
  [DRAFT_REGISTERED, DRAFT_HELD, DRAFT_SENT, DRAFT_FAILED, DRAFT_WITHDRAWN, CLONE_START];

/// The logs one caller has read, by session, each holding its draft events alone.
pub type DraftLogs = HashMap<String, Arc<ChatEventHistory>>;

impl Store {
  /// The session that holds the state of `draft_id` as `session_id` carries it, with that session's log. It is
  /// `session_id` itself unless its log copied the draft from a session that is still in the store. A draft that
  /// replaced a copied one after the copy was taken is in no line of the copy, and is found in its source.
  pub fn draft_log(
    &self,
    logs: &mut DraftLogs,
    session_id: &str,
    draft_id: &str,
  ) -> StoreResult<(String, Arc<ChatEventHistory>)> {
    let mut holder = session_id.to_string();
    let mut history = self.cached_log(logs, session_id)?;
    if registration(&history, draft_id).is_none()
      && let Some((source, source_history)) = self.replacement_source(logs, &history, draft_id)?
    {
      holder = source;
      history = source_history;
    }
    loop {
      let registers = |event: &ChatEvent| registers(event, draft_id);
      let source = match event_origin::copied_from(history.iter(), registers)? {
        Some(source) if self.metadata_path(source).is_file() => source.to_string(),
        _ => return Ok((holder, history)),
      };
      history = self.cached_log(logs, &source)?;
      holder = source;
    }
  }

  /// The `draft_held`, `draft_sent`, `draft_failed` and `draft_withdrawn` events that other sessions hold for the drafts that
  /// `history`, the log of `session_id`, copied. A list of open drafts read from one log adds these to it.
  pub fn copied_draft_outcomes(
    &self,
    session_id: &str,
    history: &ChatEventHistory,
  ) -> StoreResult<Vec<ChatEvent>> {
    let mut outcomes = Vec::new();
    if !history.iter().any(|event| kind(event) == Some(CLONE_START)) {
      return Ok(outcomes);
    }
    let events: Vec<&ChatEvent> = history.iter().collect();
    let writers = event_origin::writers(session_id, &events)?;
    let copied: HashSet<&str> = events
      .iter()
      .zip(writers)
      .filter(|(event, writer)| kind(event) == Some(DRAFT_REGISTERED) && *writer != session_id)
      .map(|(event, _)| text(event, DRAFT_ID))
      .collect();
    let mut logs = DraftLogs::new();
    for draft_id in copied {
      let (holder, held) = self.draft_log(&mut logs, session_id, draft_id)?;
      if holder == session_id {
        continue;
      }
      let outcome = |event: &&ChatEvent| {
        matches!(kind(event), Some(DRAFT_HELD | DRAFT_SENT | DRAFT_FAILED | DRAFT_WITHDRAWN))
          && text(event, DRAFT_ID) == draft_id
      };
      outcomes.extend(held.iter().filter(outcome).cloned());
    }
    Ok(outcomes)
  }

  /// The source of the copy `history` whose log registers `draft_id` as a replacement, direct or through others, of a
  /// draft that `history` holds.
  fn replacement_source(
    &self,
    logs: &mut DraftLogs,
    history: &ChatEventHistory,
    draft_id: &str,
  ) -> StoreResult<Option<(String, Arc<ChatEventHistory>)>> {
    for marker in history.iter().filter(|event| kind(event) == Some(CLONE_START)) {
      let source = event_origin::marker_source(marker)?;
      if !self.metadata_path(source).is_file() {
        continue;
      }
      let held = self.cached_log(logs, source)?;
      let mut current = draft_id;
      while let Some(event) = registration(&held, current) {
        current = text(event, REPLACES);
        if registration(history, current).is_some() {
          return Ok(Some((source.to_string(), held)));
        }
      }
    }
    Ok(None)
  }

  fn cached_log(
    &self,
    logs: &mut DraftLogs,
    session_id: &str,
  ) -> StoreResult<Arc<ChatEventHistory>> {
    if let Some(history) = logs.get(session_id) {
      return Ok(Arc::clone(history));
    }
    let history = Arc::new(self.load_typed_facts_view_sync(session_id, &DRAFT_LOG_TYPES)?);
    logs.insert(session_id.to_string(), Arc::clone(&history));
    Ok(history)
  }
}

fn kind(event: &ChatEvent) -> Option<&str> {
  event.get("type").and_then(CompactValue::as_str)
}

fn text<'a>(event: &'a ChatEvent, field: &str) -> &'a str {
  event.get(field).and_then(CompactValue::as_str).unwrap_or_default()
}

fn registers(event: &ChatEvent, draft_id: &str) -> bool {
  kind(event) == Some(DRAFT_REGISTERED) && text(event, DRAFT_ID) == draft_id
}

fn registration<'a>(history: &'a ChatEventHistory, draft_id: &str) -> Option<&'a ChatEvent> {
  history.iter().find(|event| registers(event, draft_id))
}
