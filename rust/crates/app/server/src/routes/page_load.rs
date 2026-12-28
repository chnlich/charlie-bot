//! The `page_load_phases` event: one per chat-page build, carrying each phase's cost.
//!
//! A slow first home load cannot be split among queueing, the data reads, the memos, the render and the
//! compression from the request log alone, so every `GET /` build leaves this event whether it was fast or
//! slow. The event is counts, byte lengths, memo states, timings and the opened and slowest probed sessions' ids
//! only: it names no session text, row name, key, cookie, query string, credential or page content.

use charliebot_session_api::page_phases::PagePhases;
use tracing::Level;

/// Emits the one `page_load_phases` event of a finished chat-page build, success or failure.
///
/// The caller emits on the async side of the blocking build, so the event lands on the request's own task and a
/// test that drives the app captures it.
pub fn emit(phases: &PagePhases) {
  charliebot_session_api::event_with_sidebar_probe!(
    {Level::INFO,
    session_id = ?phases.session_id,
    spawn_queue_ms = ?phases.spawn_queue_ms,
    blocking_return_ms = ?phases.blocking_return_ms,
    total_blocking_ms = ?phases.total_blocking_ms,
    first_row_ms = ?phases.first_row_ms,
    session_meta_ms = ?phases.session_meta_ms,
    live_state_ms = ?phases.live_state_ms,
    live_transcript_ms = ?phases.live_transcript_ms,
    live_usage_fold_ms = ?phases.live_usage_fold_ms,
    live_usage_resolver_ms = ?phases.live_usage_resolver_ms,
    live_usage_window_ms = ?phases.live_usage_window_ms,
    live_triggers_ms = ?phases.live_triggers_ms,
    bootstrap_inputs_ms = ?phases.bootstrap_inputs_ms,
    bootstrap_status_lock_wait_ms = ?phases.bootstrap_status_lock_wait_ms,
    bootstrap_memo_wait_ms = ?phases.bootstrap_memo_wait_ms,
    bootstrap_memo_hit = ?phases.bootstrap_memo_hit,
    bootstrap_build_ms = ?phases.bootstrap_build_ms,
    bootstrap_bytes = ?phases.bootstrap_bytes,
    sidebar_rows_ms = ?phases.sidebar_rows_ms,
    sidebar_signatures_ms = ?phases.sidebar_signatures_ms,
    sidebar_probes_ms = ?phases.sidebar_probes_ms,
    },
    [?],
    phases.sidebar_probe,
    {
    sidebar_rows_probed = ?phases.sidebar_rows_probed,
    sidebar_history_bytes = ?phases.sidebar_history_bytes,
    corpus_memo_hit = ?phases.corpus_memo_hit,
    listing_corpus_memo_hit = ?phases.listing_corpus_memo_hit,
    sequence_fields_ms = ?phases.sequence_fields_ms,
    sidebar_row_count = ?phases.sidebar_row_count,
    sidebar_text_ms = ?phases.sidebar_text_ms,
    rows_memo_hit = ?phases.rows_memo_hit,
    sidebar_inputs_ms = ?phases.sidebar_inputs_ms,
    sidebar_bytes = ?phases.sidebar_bytes,
    render_globals_ms = ?phases.render_globals_ms,
    index_memo_wait_ms = ?phases.index_memo_wait_ms,
    index_memo_hit = ?phases.index_memo_hit,
    index_build_ms = ?phases.index_build_ms,
    template_render_ms = ?phases.template_render_ms,
    page_body_memo_wait_ms = ?phases.page_body_memo_wait_ms,
    page_body_hit = ?phases.page_body_hit,
    page_body_build_ms = ?phases.page_body_build_ms,
    substitution_ms = ?phases.substitution_ms,
    compression_ms = ?phases.compression_ms,
    encoding = ?phases.encoding,
    identity_bytes = ?phases.identity_bytes,
    compressed_bytes = ?phases.compressed_bytes,
    error = ?phases.error,
    "page_load_phases"
    }
  );
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::time::Duration;

  use charliebot_core::test_support::{RecordedEvents, install_events};
  use charliebot_session_api::page_phases::PagePhases;
  use charliebot_store::request_probe::RequestProbe;

  use super::emit;

  /// The event's field names: the counts, byte lengths, memo states, timings, encoding and error the spec names.
  const EVENT_FIELDS: &[&str] = &[
    "session_id",
    "spawn_queue_ms",
    "blocking_return_ms",
    "total_blocking_ms",
    "first_row_ms",
    "session_meta_ms",
    "live_state_ms",
    "live_transcript_ms",
    "live_usage_fold_ms",
    "live_usage_resolver_ms",
    "live_usage_window_ms",
    "live_triggers_ms",
    "bootstrap_inputs_ms",
    "bootstrap_status_lock_wait_ms",
    "bootstrap_memo_wait_ms",
    "bootstrap_memo_hit",
    "bootstrap_build_ms",
    "bootstrap_bytes",
    "sidebar_rows_ms",
    "sidebar_signatures_ms",
    "sidebar_probes_ms",
    "sidebar_probe_max_ms",
    "sidebar_probe_session",
    "sidebar_probe_led",
    "sidebar_probe_flight_wait_ms",
    "sidebar_probe_triggers_ms",
    "sidebar_probe_contributions_ms",
    "sidebar_probe_task_tree_ms",
    "sidebar_probe_cpu_ms",
    "sidebar_rows_probed",
    "sidebar_history_bytes",
    "corpus_memo_hit",
    "listing_corpus_memo_hit",
    "sequence_fields_ms",
    "sidebar_row_count",
    "sidebar_text_ms",
    "rows_memo_hit",
    "sidebar_inputs_ms",
    "sidebar_bytes",
    "render_globals_ms",
    "index_memo_wait_ms",
    "index_memo_hit",
    "index_build_ms",
    "template_render_ms",
    "page_body_memo_wait_ms",
    "page_body_hit",
    "page_body_build_ms",
    "substitution_ms",
    "compression_ms",
    "encoding",
    "identity_bytes",
    "compressed_bytes",
    "error",
  ];

  #[test]
  fn the_event_names_every_phase_field_and_carries_only_states_and_numbers() {
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));

    let phases = PagePhases {
      session_id: Some("synthetic".to_string()),
      spawn_queue_ms: Some(1),
      blocking_return_ms: Some(2),
      total_blocking_ms: Some(30_649),
      first_row_ms: Some(3),
      session_meta_ms: Some(4),
      live_state_ms: Some(5),
      live_transcript_ms: Some(1),
      live_usage_fold_ms: Some(1),
      live_usage_resolver_ms: Some(1),
      live_usage_window_ms: Some(1),
      live_triggers_ms: Some(1),
      bootstrap_inputs_ms: Some(6),
      bootstrap_status_lock_wait_ms: Some(6),
      bootstrap_memo_wait_ms: Some(7),
      bootstrap_memo_hit: Some(false),
      bootstrap_build_ms: Some(8),
      bootstrap_body_ms: Some(81),
      bootstrap_bytes: Some(9_001),
      sidebar_rows_ms: Some(10),
      sidebar_signatures_ms: Some(30),
      sidebar_probes_ms: Some(31),
      sidebar_probe: RequestProbe {
        sidebar_probe_max: Some(Duration::from_millis(32)),
        ..Default::default()
      },
      sidebar_rows_probed: Some(33),
      sidebar_history_bytes: Some(34),
      corpus_memo_hit: Some(false),
      listing_corpus_memo_hit: Some(true),
      sequence_fields_ms: Some(11),
      sidebar_row_count: Some(42),
      sidebar_text_ms: Some(12),
      rows_memo_hit: Some(false),
      sidebar_inputs_ms: Some(13),
      sidebar_bytes: Some(1_234_567),
      render_globals_ms: Some(14),
      index_memo_wait_ms: Some(15),
      index_memo_hit: Some(false),
      index_build_ms: Some(16),
      template_render_ms: Some(17),
      page_body_memo_wait_ms: Some(18),
      page_body_hit: Some(false),
      page_body_build_ms: Some(19),
      substitution_ms: Some(20),
      compression_ms: Some(21),
      encoding: Some("gzip"),
      identity_bytes: Some(2_000_000),
      compressed_bytes: Some(300_000),
      error: Some("OSError".to_string()),
    };
    emit(&phases);

    let events = recorded.events();
    assert_eq!(events.len(), 1, "one emit is one event: {events:?}");
    let event = &events[0];
    assert_eq!(event.get("message").map(String::as_str), Some("page_load_phases"));
    for name in EVENT_FIELDS {
      assert!(event.contains_key(*name), "the event has no {name} field: {event:?}");
    }
    assert_eq!(event["spawn_queue_ms"], "Some(1)");
    assert_eq!(event["total_blocking_ms"], "Some(30649)");
    assert_eq!(event["sidebar_row_count"], "Some(42)");
    assert_eq!(event["bootstrap_memo_hit"], "Some(false)");
    assert_eq!(event["corpus_memo_hit"], "Some(false)");
    assert_eq!(event["listing_corpus_memo_hit"], "Some(true)");
    assert_eq!(event["rows_memo_hit"], "Some(false)");
    assert_eq!(event["index_memo_hit"], "Some(false)");
    assert_eq!(event["page_body_hit"], "Some(false)");
    assert_eq!(event["encoding"], "Some(\"gzip\")");
    assert_eq!(event["identity_bytes"], "Some(2000000)");
    assert_eq!(event["compressed_bytes"], "Some(300000)");
    assert_eq!(event["error"], "Some(\"OSError\")");
  }

  #[test]
  fn an_unreached_phase_is_none_not_zero_and_a_success_carries_no_error() {
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));

    emit(&PagePhases::default());

    let events = recorded.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    for name in EVENT_FIELDS {
      assert_eq!(event[*name], "None", "{name} is unset: {event:?}");
    }
  }
}
