//! The phase timings a chat-page build or a bootstrap request reports in its phases event.
//!
//! The server route owns the spawn and response halves and the render, memo and compression fields the page
//! builder fills; the session store's listing and detail helpers fill the data-read fields their memos know.
//! Every field is `Option`: a phase the build never reached, or a memo state the path does not use, leaves its
//! field unset rather than zero, so the event tells "did not run" from "ran in under a millisecond".

use std::time::Instant;

use charliebot_core::timefmt::duration_millis;
use charliebot_store::request_probe::{self, RequestProbe};

/// The lap times, byte counts, memo states and the negotiated encoding of one chat-page build.
///
/// Times are whole milliseconds; counts and byte lengths are exact. The event carries no session text, row
/// names, keys, cookies, query strings or page content — only the numbers and states below, and the ids of the opened
/// session and the slowest probed session.
#[derive(Default)]
pub struct PagePhases {
  /// From `spawn_blocking` submit to the blocking closure's first instruction.
  pub spawn_queue_ms: Option<u64>,
  /// From the blocking closure's last instruction to the awaiting task's wake.
  pub blocking_return_ms: Option<u64>,
  /// The whole blocking closure, spawn queue excluded.
  pub total_blocking_ms: Option<u64>,

  /// The first sidebar row id lookup, when the request names no session.
  pub first_row_ms: Option<u64>,
  /// The session the page opens, when it opens one.
  pub session_id: Option<String>,
  /// The session metadata read for the named session.
  pub session_meta_ms: Option<u64>,
  /// The live-state fold over that session.
  pub live_state_ms: Option<u64>,
  // The parts of the live state, as `RequestProbe` records them.
  pub live_transcript_ms: Option<u64>,
  pub live_usage_fold_ms: Option<u64>,
  pub live_usage_resolver_ms: Option<u64>,
  pub live_usage_window_ms: Option<u64>,
  pub live_triggers_ms: Option<u64>,
  /// The bootstrap inputs evaluation before its memo is consulted.
  pub bootstrap_inputs_ms: Option<u64>,
  /// The part of that evaluation its status read spent waiting for the session's event-cache lock.
  pub bootstrap_status_lock_wait_ms: Option<u64>,
  /// The bootstrap memo mutex wait.
  pub bootstrap_memo_wait_ms: Option<u64>,
  /// Whether the bootstrap memo served the kept payload.
  pub bootstrap_memo_hit: Option<bool>,
  /// The bootstrap payload build on a memo miss.
  pub bootstrap_build_ms: Option<u64>,
  /// The payload's live-state insert, JSON serialization and entity tag on a memo miss.
  pub bootstrap_body_ms: Option<u64>,
  /// Byte length of the bootstrap text the page carries.
  pub bootstrap_bytes: Option<u64>,

  /// The active sidebar rows corpus build or memo wait.
  pub sidebar_rows_ms: Option<u64>,
  /// Whether the sidebar corpus memo served the kept corpus.
  pub corpus_memo_hit: Option<bool>,
  /// The parts of a sidebar resolve that missed its memo, as `RequestProbe` records them.
  pub sidebar_signatures_ms: Option<u64>,
  pub sidebar_probes_ms: Option<u64>,
  pub sidebar_rows_probed: Option<u64>,
  pub sidebar_history_bytes: Option<u64>,
  /// The resolve's record, whose slowest-row probe fields the event carries.
  pub sidebar_probe: RequestProbe,
  /// Whether the listing corpus memo under it served the kept rows.
  pub listing_corpus_memo_hit: Option<bool>,
  /// The sequence controllers' listing fields over the corpus rows.
  pub sequence_fields_ms: Option<u64>,
  /// The sidebar row count the page carries.
  pub sidebar_row_count: Option<u64>,
  /// The sidebar JSON text render or memo wait.
  pub sidebar_text_ms: Option<u64>,
  /// Whether the page-rows memo served the kept text.
  pub rows_memo_hit: Option<bool>,
  /// The per-row inputs evaluation on a rows-memo miss.
  pub sidebar_inputs_ms: Option<u64>,
  /// Byte length of the sidebar JSON text the page carries.
  pub sidebar_bytes: Option<u64>,

  /// The template globals evaluation that feeds the index answer memo's key.
  pub render_globals_ms: Option<u64>,
  /// The index answer memo mutex wait.
  pub index_memo_wait_ms: Option<u64>,
  /// Whether the index answer memo served the kept answer.
  pub index_memo_hit: Option<bool>,
  /// The whole index answer build on a memo miss, compression included.
  pub index_build_ms: Option<u64>,
  /// The page template render inside that build.
  pub template_render_ms: Option<u64>,
  /// The page body memo mutex wait.
  pub page_body_memo_wait_ms: Option<u64>,
  /// Whether the page body memo served the kept body.
  pub page_body_hit: Option<bool>,
  /// The substitution, body assembly and memo bookkeeping on a body miss.
  pub page_body_build_ms: Option<u64>,
  /// The placeholder substitution inside that build.
  pub substitution_ms: Option<u64>,
  /// The response-body compression, timed at its own site so it is never folded into a build total.
  pub compression_ms: Option<u64>,
  /// The negotiated response coding, spelled as `Content-Encoding` spells it.
  pub encoding: Option<&'static str>,
  /// Byte length of the uncompressed page body the response carries.
  pub identity_bytes: Option<u64>,
  /// Byte length of the compressed form the response carries, when it serves one.
  pub compressed_bytes: Option<u64>,

  /// The failure kind when the build fails; unset on success.
  pub error: Option<String>,
}

impl PagePhases {
  /// `field` becomes the milliseconds `started` took to reach this call.
  pub fn record(field: &mut Option<u64>, started: Instant) {
    *field = Some(duration_millis(started.elapsed()));
  }

  /// The sidebar resolve's parts from the request's record.
  pub(crate) fn note_sidebar_probe(&mut self, probe: RequestProbe) {
    self.sidebar_signatures_ms = probe.sidebar_signatures.map(duration_millis);
    self.sidebar_probes_ms = probe.sidebar_probes.map(duration_millis);
    self.sidebar_rows_probed = probe.sidebar_rows_probed.map(|rows| rows as u64);
    self.sidebar_history_bytes = probe.sidebar_history_bytes;
    self.sidebar_probe = probe;
  }

  /// Runs the bootstrap inputs evaluation, recording its lap and its status read's lock wait into the phases a
  /// caller carries.
  pub(crate) fn time_bootstrap_inputs<T>(
    phases: Option<&mut Self>,
    evaluate: impl FnOnce() -> T,
  ) -> T {
    let started = Instant::now();
    let (inputs, probe) = request_probe::collect(evaluate);
    if let Some(p) = phases {
      Self::record(&mut p.bootstrap_inputs_ms, started);
      p.bootstrap_status_lock_wait_ms = probe.status_lock_wait.map(duration_millis);
    }
    inputs
  }

  /// [`record`] against the phases a caller carries, when it carries them.
  ///
  /// `field` names the lap's own field, as in `|p| &mut p.sidebar_inputs_ms`.
  pub fn record_lap(
    phases: Option<&mut Self>,
    started: Instant,
    field: fn(&mut Self) -> &mut Option<u64>,
  ) {
    if let Some(p) = phases {
      Self::record(field(p), started);
    }
  }

  /// Runs `note` against the phases a caller carries, when it carries them.
  pub fn note(phases: Option<&mut Self>, note: impl FnOnce(&mut Self)) {
    if let Some(p) = phases {
      note(p);
    }
  }
}
