//! The usage fold's unnamed-type pass over the listener shapes the producers write, and over a type no arm names.

use charliebot_core::event_types;
use charliebot_core::test_support::LogCapture;
use charliebot_services::RuntimeHooks;
use charliebot_store::run_records::RunKind;
use serde_json::{Value, json};

use crate::usage::fold_usage;
use crate::usage::tests::event_refs;

/// One record of each listener shape: a `listener_moved` event, and a `listener` subtype event.
fn listener_shapes() -> Vec<Value> {
  vec![
    json!({
      "type": event_types::LISTENER_MOVED,
      event_types::LISTENER_KIND: event_types::LISTENER_MOVED_AWAY,
      event_types::INPUT_IDS: ["input-1"],
    }),
    json!({
      "type": event_types::SYSTEM,
      "subtype": event_types::LISTENER_SUBTYPE,
      event_types::LISTENER_KIND: event_types::LISTENER_MOVED_HERE,
      event_types::LISTENER_COUNT: 1,
    }),
  ]
}

#[test]
fn listener_shapes_fold_to_the_same_usage_and_log_no_unnamed_type() {
  let usage = vec![
    json!({"type": "assistant", "message": {"model": "synthetic-model", "usage": {"input_tokens": 1200}}}),
    json!({"type": "result", "total_cost_usd": 0.25}),
  ];
  let mut with_listeners = usage.clone();
  with_listeners.extend(listener_shapes());
  let log = LogCapture::default();
  let _capture = log.install();
  let folded =
    fold_usage(&event_refs(&with_listeners), RunKind::Work, &RuntimeHooks::new(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 0, "{text}");
  assert_eq!(
    folded,
    fold_usage(&event_refs(&usage), RunKind::Work, &RuntimeHooks::new(), None).unwrap()
  );
}

#[test]
fn a_sent_message_folds_to_the_same_usage_and_logs_no_unnamed_type() {
  let usage = vec![json!({"type": "result", "total_cost_usd": 0.25})];
  let mut with_send = usage.clone();
  with_send.push(json!({"type": event_types::MESSAGE_SENT, "text": "x"}));
  let log = LogCapture::default();
  let _capture = log.install();
  let folded =
    fold_usage(&event_refs(&with_send), RunKind::Work, &RuntimeHooks::new(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 0, "{text}");
  assert_eq!(
    folded,
    fold_usage(&event_refs(&usage), RunKind::Work, &RuntimeHooks::new(), None).unwrap()
  );
}

#[test]
fn an_unlisted_type_beside_listener_shapes_still_logs_once() {
  let mut events = listener_shapes();
  events.push(json!({"type": "a_type_a_newer_writer_added", "content": "x"}));
  let log = LogCapture::default();
  let _capture = log.install();
  fold_usage(&event_refs(&events), RunKind::Work, &RuntimeHooks::new(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
  assert!(text.contains("a_type_a_newer_writer_added"), "{text}");
}

/// A `system` subtype that a constant names carries no usage figure: the record of a refused turn that has no
/// fallback folds without an unnamed-type line.
#[test]
fn a_named_system_subtype_folds_without_an_unnamed_type_line() {
  let events = vec![
    json!({"type": "result", "total_cost_usd": 0.25}),
    json!({"type": event_types::SYSTEM, "subtype": event_types::MODEL_REFUSAL_NO_FALLBACK}),
  ];
  let log = LogCapture::default();
  let _capture = log.install();
  fold_usage(&event_refs(&events), RunKind::Work, &RuntimeHooks::new(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 0, "{text}");
}

/// A `subtype` value that no name covers still logs once for the pass.
#[test]
fn an_unnamed_system_subtype_still_logs_one_line() {
  let events = vec![json!({
    "type": event_types::SYSTEM,
    "subtype": "a_subtype_a_newer_writer_added",
  })];
  let log = LogCapture::default();
  let _capture = log.install();
  fold_usage(&event_refs(&events), RunKind::Work, &RuntimeHooks::new(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
  assert!(text.contains("a_subtype_a_newer_writer_added"), "{text}");
}
