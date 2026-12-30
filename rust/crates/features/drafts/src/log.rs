//! One draft's state, derived from the session log.
//!
//! The log is the only truth the send path reads: a registered draft with no `draft_sent`, no `draft_withdrawn` and no
//! later draft that names it in `replaces` can be sent. Nothing else is stored.
//! A copied draft is read from the log of the session that registered it (`charliebot_store::draft_origin`).

use charliebot_core::event_types;
use charliebot_services::draft::DraftFailureOutcome;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use serde_json::Value;

/// The event field names the drafts package owns.
pub const TARGET_LABEL: &str = "target_label";
pub const SHA256: &str = "sha256";
pub const CREATED_AT: &str = "created_at";
pub const SENDER: &str = "sender";
pub const URL: &str = "url";
pub const SENT_AT: &str = "sent_at";
pub const ERROR: &str = "error";
pub const OUTCOME: &str = "outcome";

pub const DRAFT_ID: &str = charliebot_cli_common::draft::DRAFT_ID;
pub const PLATFORM: &str = charliebot_cli_common::draft::PLATFORM;
pub const TARGET: &str = charliebot_cli_common::draft::TARGET;
pub const BODY: &str = charliebot_cli_common::draft::BODY;
pub const REPLACES: &str = charliebot_cli_common::draft::REPLACES;
pub const REPLY_TO: &str = charliebot_cli_common::draft::REPLY_TO;
pub const ASKED_BY: &str = charliebot_cli_common::draft::ASKED_BY;

pub use charliebot_services::draft::RegisteredDraft;

/// What the log says about one draft id.
#[derive(Debug, Clone, PartialEq)]
pub enum Sendability {
  /// No `draft_sent`, no `draft_withdrawn` and no replacing draft: the send route may send it. Boxed, so that the variant is no larger than
  /// the others: a draft carries its reply, and `large_enum_variant` refuses the difference under `-D warnings`.
  Sendable(Box<RegisteredDraft>),
  /// A `draft_sent` for this draft is already logged.
  AlreadySent,
  /// A later registered draft names this one in `replaces`.
  Replaced,
  /// A `draft_withdrawn` for this draft is logged.
  Withdrawn,
  /// The log holds no `draft_registered` with this id.
  Missing,
}

/// What a card shows of a registered draft's state.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DraftState {
  Sendable,
  Sent {
    #[serde(skip)]
    sender: String,
    sent_at: String,
    url: String,
  },
  /// Every send so far was refused, so nothing was posted.
  Failed {
    detail: String,
  },
  /// A send's result is unknown: the target may hold the message.
  Unknown {
    detail: String,
  },
  Replaced {
    replaced_by: String,
  },
  Withdrawn,
}

/// `draft_id`'s registration and state, or `None` when the log holds no registration.
pub fn state<'a>(
  events: impl Iterator<Item = &'a ChatEvent>,
  draft_id: &str,
) -> Option<(RegisteredDraft, DraftState)> {
  let mut registered = None;
  let mut sent = None;
  let mut failed = None;
  let mut replaced_by = None;
  let mut withdrawn = false;
  for event in events {
    match event.get("type").and_then(CompactValue::as_str) {
      Some(event_types::DRAFT_REGISTERED) => {
        if text(event, DRAFT_ID) == draft_id {
          registered = Some(registered_draft(event));
        } else if text(event, REPLACES) == draft_id {
          replaced_by = Some(text(event, DRAFT_ID).to_string());
        }
      }
      Some(event_types::DRAFT_HELD) if text(event, DRAFT_ID) == draft_id => {
        take_held_text(&mut registered, event);
      }
      Some(event_types::DRAFT_SENT) if text(event, DRAFT_ID) == draft_id => {
        sent = Some(DraftState::Sent {
          sender: text(event, SENDER).to_string(),
          sent_at: text(event, SENT_AT).to_string(),
          url: text(event, URL).to_string(),
        });
      }
      // A later refusal says nothing about an earlier post that may be out, so an unknown outcome stays.
      Some(event_types::DRAFT_FAILED)
        if text(event, DRAFT_ID) == draft_id
          && !matches!(failed, Some(DraftState::Unknown { .. })) =>
      {
        let detail = text(event, ERROR).to_string();
        failed = Some(if text(event, OUTCOME) == DraftFailureOutcome::Unknown.as_str() {
          DraftState::Unknown { detail }
        } else {
          DraftState::Failed { detail }
        });
      }
      Some(event_types::DRAFT_WITHDRAWN) if text(event, DRAFT_ID) == draft_id => withdrawn = true,
      _ => {}
    }
  }
  let state = sent
    .or_else(|| replaced_by.map(|replaced_by| DraftState::Replaced { replaced_by }))
    .or(withdrawn.then_some(DraftState::Withdrawn))
    .or(failed)
    .unwrap_or(DraftState::Sendable);
  registered.map(|draft| (draft, state))
}

/// `draft_id`'s sendability, derived from one session's log.
pub fn sendability<'a>(events: impl Iterator<Item = &'a ChatEvent>, draft_id: &str) -> Sendability {
  let mut registered: Option<RegisteredDraft> = None;
  let mut sent = false;
  let mut replaced = false;
  let mut withdrawn = false;
  for event in events {
    match event.get("type").and_then(CompactValue::as_str) {
      Some(event_types::DRAFT_REGISTERED) => {
        if text(event, DRAFT_ID) == draft_id {
          registered = Some(registered_draft(event));
        } else if text(event, REPLACES) == draft_id {
          replaced = true;
        }
      }
      Some(event_types::DRAFT_HELD) if text(event, DRAFT_ID) == draft_id => {
        take_held_text(&mut registered, event);
      }
      Some(event_types::DRAFT_SENT) if text(event, DRAFT_ID) == draft_id => sent = true,
      Some(event_types::DRAFT_WITHDRAWN) if text(event, DRAFT_ID) == draft_id => withdrawn = true,
      _ => {}
    }
  }
  match registered {
    None => Sendability::Missing,
    Some(_) if sent => Sendability::AlreadySent,
    Some(_) if replaced => Sendability::Replaced,
    Some(_) if withdrawn => Sendability::Withdrawn,
    Some(draft) => Sendability::Sendable(Box::new(draft)),
  }
}

/// Whether a send of `draft_id` ever ended without a known result, so that the target may hold the message.
pub fn may_be_out<'a>(mut events: impl Iterator<Item = &'a ChatEvent>, draft_id: &str) -> bool {
  events.any(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::DRAFT_FAILED)
      && text(event, DRAFT_ID) == draft_id
      && text(event, OUTCOME) == DraftFailureOutcome::Unknown.as_str()
  })
}

/// One event's string field, or `""` when it is absent or not a string.
pub fn text<'a>(event: &'a ChatEvent, field: &str) -> &'a str {
  event.get(field).and_then(CompactValue::as_str).unwrap_or_default()
}

/// [`text`] for an event in its JSON form.
pub fn value_text<'a>(event: &'a Value, field: &str) -> &'a str {
  event.get(field).and_then(Value::as_str).unwrap_or_default()
}

/// A hold's text takes the place of the registered one.
fn take_held_text(registered: &mut Option<RegisteredDraft>, held: &ChatEvent) {
  if let Some(draft) = registered {
    draft.body = text(held, BODY).to_string();
    draft.sha256 = text(held, SHA256).to_string();
  }
}

/// One `draft_registered` event's send-side fields.
fn registered_draft(event: &ChatEvent) -> RegisteredDraft {
  RegisteredDraft {
    draft_id: text(event, DRAFT_ID).to_string(),
    platform: text(event, PLATFORM).to_string(),
    target: event.get(TARGET).map(CompactValue::to_value).unwrap_or(Value::Null),
    body: text(event, BODY).to_string(),
    sha256: text(event, SHA256).to_string(),
    reply_to: event.get(REPLY_TO).map(CompactValue::to_value).filter(|value| !value.is_null()),
    asked_by: event.get(ASKED_BY).and_then(CompactValue::as_u64),
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn event(value: Value) -> ChatEvent {
    ChatEvent::from_value(&value)
  }

  fn registered(draft_id: &str, replaces: Option<&str>) -> ChatEvent {
    event(json!({
      "type": event_types::DRAFT_REGISTERED,
      "draft_id": draft_id,
      "platform": "synthetic",
      "target": {"channel": "C1"},
      "target_label": "Channel C1",
      "body": "the body",
      "replaces": replaces,
      "sha256": "abc",
    }))
  }

  #[test]
  fn a_lone_registration_is_sendable() {
    let events = [registered("d1", None)];
    assert_eq!(
      sendability(events.iter(), "d1"),
      Sendability::Sendable(Box::new(RegisteredDraft {
        draft_id: "d1".to_string(),
        platform: "synthetic".to_string(),
        target: json!({"channel": "C1"}),
        body: "the body".to_string(),
        sha256: "abc".to_string(),
        reply_to: None,
        asked_by: None,
      }))
    );
  }

  #[test]
  fn a_sent_draft_is_no_longer_sendable() {
    let events =
      [registered("d1", None), event(json!({"type": event_types::DRAFT_SENT, "draft_id": "d1"}))];
    assert_eq!(sendability(events.iter(), "d1"), Sendability::AlreadySent);
  }

  #[test]
  fn a_draft_named_by_a_later_replaces_is_superseded() {
    let events = [registered("d1", None), registered("d2", Some("d1"))];
    assert_eq!(sendability(events.iter(), "d1"), Sendability::Replaced);
    assert!(matches!(sendability(events.iter(), "d2"), Sendability::Sendable(_)));
  }

  #[test]
  fn an_unknown_id_is_missing() {
    let events = [registered("d1", None)];
    assert_eq!(sendability(events.iter(), "other"), Sendability::Missing);
  }

  #[test]
  fn a_sent_and_replaced_draft_reports_sent() {
    let events = [
      registered("d1", None),
      event(json!({"type": event_types::DRAFT_SENT, "draft_id": "d1"})),
      registered("d2", Some("d1")),
    ];
    assert_eq!(sendability(events.iter(), "d1"), Sendability::AlreadySent);
  }
}
