//! The plain sentence that the Recent recordings page puts in front of a recorded failure. The relay and the upload
//! record their error text in the run's `failure` part, and the browser's voice script records its own in the startup
//! report. Each rule below matches one of those texts. The page shows the raw text beside the sentence, and the list API
//! carries the raw text alone.

use serde_json::Value;

/// The rules for a relay or upload failure, as (a part of the recorded error, the sentence). The first match wins, so a
/// handshake error that also names a closed connection stands before the closed-connection rule.
const FAILURE_RULES: &[(&str, &str)] = &[
  ("connection lost", "The connection dropped while transcribing."),
  (
    "before the recording's end frame",
    "The transcription service finished before the recording ended.",
  ),
  ("is not set in credentials.yaml", "The transcription service has no API key configured."),
  ("handshake reply is not JSON", "Voice input could not read a startup reply."),
  ("handshake rejected", "The transcription service refused to start."),
  ("session rejected", "The transcription service refused to start."),
  ("was not session.created", "The transcription service did not start a session."),
  ("was not setupComplete", "The transcription service did not start a session."),
  ("timed out waiting for", "The transcription service did not respond in time."),
  (
    "input_audio_transcription.completed within",
    "The transcription service did not return the text in time.",
  ),
  (
    "connection closed",
    "The transcription service closed the connection before returning the text.",
  ),
  ("without a final transcript", "The transcription service ended without returning the text."),
  ("produced no final event", "The transcription service ended without returning the text."),
  ("has no transcript", "The transcription service ended without returning the text."),
  ("server error:", "The transcription service reported an error."),
  ("HTTP error:", "The transcription service refused the connection."),
  ("IO error:", "The connection failed while transcribing."),
];
const UNKNOWN_FAILURE: &str = "This recording hit an error.";

/// The same rules for the startup report's `error`.
const STARTUP_RULES: &[(&str, &str)] = &[
  ("mic: NotAllowedError", "The browser was not allowed to use the microphone."),
  ("mic: NotFoundError", "No microphone was found."),
  ("mic: NotReadableError", "The browser could not read from the microphone."),
  ("mic: ", "The microphone could not be opened."),
  ("graph: the audio engine did not start", "The browser's audio engine did not start."),
  ("graph: ", "The browser could not set up audio capture."),
  ("voice module did not load", "The voice input code did not load."),
  ("microphone did not open", "The microphone did not open in time."),
  ("worklet did not load", "The audio capture code did not load in time."),
  ("no chunks from microphone", "The microphone sent no audio."),
  ("all chunks zero", "The microphone sent only silence."),
  ("sound did not continue", "The microphone's sound stopped right after it began."),
  ("audio engine did not resume", "The browser's audio engine stopped and did not restart."),
];
const UNKNOWN_STARTUP: &str = "Voice input hit an error.";

/// Adds `failure_sentence` and `startup_sentence` to a recording row that records such an error.
pub(crate) fn add_sentences(mut row: Value) -> Value {
  let failure =
    row["failure"]["error"].as_str().map(|error| sentence(FAILURE_RULES, UNKNOWN_FAILURE, error));
  let startup =
    row["startup_error"].as_str().map(|error| sentence(STARTUP_RULES, UNKNOWN_STARTUP, error));
  if let Some(text) = failure {
    row["failure_sentence"] = text.into();
  }
  if let Some(text) = startup {
    row["startup_sentence"] = text.into();
  }
  row
}

fn sentence(rules: &[(&str, &'static str)], unknown: &'static str, error: &str) -> &'static str {
  rules.iter().find(|(part, _)| error.contains(part)).map_or(unknown, |(_, text)| text)
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;

  use axum::body::{Body, to_bytes};
  use axum::http::{Request, StatusCode};
  use charliebot_services::RuntimeHooks;
  use serde_json::json;
  use tower::ServiceExt;

  use super::*;
  use crate::api::{RECORDINGS_PAGE_PATH, routes};
  use crate::recordings::{self, RelayCapture};

  const SESSION_ID: &str = "session-a";

  #[test]
  fn a_closed_handshake_does_not_claim_a_reply_arrived() {
    let error = "voice transcription failed: handshake reply is not JSON: connection closed";
    let row = add_sentences(json!({"failure": {"stage": "upload", "error": error}}));
    assert_eq!(row["failure_sentence"], "Voice input could not read a startup reply.");
    assert_eq!(row["failure"]["error"], error);
  }

  /// The page puts a plain sentence in front of each recorded failure, keeps the raw text beside it and keeps every run
  /// detail.
  #[tokio::test]
  async fn the_recordings_page_reads_each_outcome_with_its_run_details() {
    let home = tempfile::tempdir().expect("make an isolated home");
    std::fs::write(home.path().join("config.yaml"), "").expect("write the synthetic config");
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.voice", crate::entry::register_alone)
      .expect("register the voice config section");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let features = charliebot_services::test_home::features_at(
      home.path(),
      &checkout,
      Default::default(),
      Arc::new(registry),
    );
    let cfg = features.config.get().expect("the config loads");
    let devices = json!({"input_device": "Synthetic Microphone"});
    let tone = [0_u8, 64].repeat(1_600);
    let silence = vec![0_u8; 3_200];
    let startup = |error: Value| json!({"reached": "no_frames", "end": "page_closed", "mic_permission": "granted", "error": error});

    let relay = RelayCapture {
      pcm_bytes: &tone,
      chunk_arrived_ms: &[],
      backend: "synthetic-relay",
      devices: Some(&devices),
    };
    recordings::store_relay_failure(&cfg, SESSION_ID, "00000001", relay, "connection lost")
      .expect("store the relay failure");
    recordings::store_upload_audio(
      &cfg,
      SESSION_ID,
      "00000002",
      &tone,
      Some("synthetic-upload"),
      None,
    )
    .expect("store the failed upload");
    recordings::write_upload_failure(&cfg, SESSION_ID, "00000002", "synthetic unforeseen error")
      .expect("store the upload failure");
    recordings::write_startup_part(&cfg, SESSION_ID, "00000003", startup(json!("all chunks zero")))
      .expect("store the startup error");
    recordings::store_upload_audio(&cfg, SESSION_ID, "00000004", &tone, None, None)
      .expect("store the transcribed audio");
    recordings::write_upload_transcript(&cfg, SESSION_ID, "00000004", "synthetic spoken words")
      .expect("store the transcript");
    recordings::write_startup_part(&cfg, SESSION_ID, "00000005", startup(Value::Null))
      .expect("store the run without audio");
    recordings::store_upload_audio(&cfg, SESSION_ID, "00000006", &silence, None, None)
      .expect("store the silent audio");

    let request = Request::get(RECORDINGS_PAGE_PATH).body(Body::empty()).unwrap();
    let response = ServiceExt::oneshot(routes(&features), request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page =
      String::from_utf8(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
        .unwrap();
    let text = page.split_whitespace().collect::<Vec<_>>().join(" ");

    for expected in [
      "The connection dropped while transcribing.",
      "relay: connection lost",
      "This recording hit an error.",
      "upload: synthetic unforeseen error",
      "The microphone sent only silence.",
      "startup: all chunks zero",
      "synthetic spoken words",
      "no transcript",
      "synthetic-relay",
      "synthetic-upload",
      "no_frames",
      "end page_closed",
      "mic granted",
      "Synthetic Microphone",
      "not recorded",
      "no player",
      "no audio",
      "digital silence",
      "peak -6.0 / RMS -6.0 dBFS",
      "unnamed",
      SESSION_ID,
      "data-time=",
    ] {
      assert!(text.contains(expected), "the page lacks {expected}: {text}");
    }
    assert_eq!(page.matches("<li class=\"rec\">").count(), 6);
    assert_eq!(page.matches("<audio ").count(), 4);
  }
}
