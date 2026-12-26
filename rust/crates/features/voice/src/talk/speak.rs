//! `POST /api/voice/talk/speak`: the speech of a message that waits for a yes. The body's `text` is the message as the
//! page holds it; the server adds the lead before it and the short request to say yes after it, and has `voice.talk.speech_model` at
//! `voice.talk.endpoint` say the three, so the words the person hears come from no model that may change them. The answer
//! is raw PCM (16 bit, little-endian, mono, 24 kHz), sent on as the model makes it. A failure before the first audio
//! answers 502 with its cause; a failure after it aborts the body, so the page never takes a cut-off sentence for a
//! whole one. The key travels only in the request header, and every error text leaves through [`scrub`].

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_compat::responses;
use charliebot_core::headers::X_GOOG_API_KEY;
use charliebot_services::FeatureContext;
use futures_util::stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::languages::{self, TalkTexts};
use super::live_shared::{scrub, talk_key};
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};

/// The speech model's voice.
const SPEECH_VOICE: &str = "Kore";
/// The longest message the route speaks, in characters: several minutes of speech, far above a spoken message.
const MAX_TEXT_CHARS: usize = 2000;
/// The wait for the first audio, which takes about half a second in a healthy answer.
const FIRST_AUDIO_TIMEOUT: Duration = Duration::from_secs(8);
/// The longest silence of the model's answer once audio has started.
const GAP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeakRequest {
  text: String,
}

pub(crate) async fn speak(
  State(features): State<Arc<FeatureContext>>,
  ValidatedJson(request): ValidatedJson<SpeakRequest>,
) -> Response {
  match open(&features, &request.text).await {
    Ok(speech) => speech.into_response(),
    Err((status, message)) => {
      tracing::warn!(%status, error = %message, "talk speech failed");
      responses::fast_json(status, &json!({"error": message}))
    }
  }
}

async fn open(features: &FeatureContext, text: &str) -> Result<Speech, (StatusCode, String)> {
  check_text(text)?;
  let cfg = features
    .config
    .get()
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
  let settings = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let Some(talk) = &settings.talk else {
    return Err((
      StatusCode::BAD_REQUEST,
      format!("voice.talk is not set in {}", cfg.config_file_name()),
    ));
  };
  let Some(model) = &talk.speech_model else {
    return Err((
      StatusCode::BAD_REQUEST,
      format!("voice.talk.speech_model is not set in {}", cfg.config_file_name()),
    ));
  };
  let key = talk_key(features, talk)?;
  let spoken = spoken_text(languages::texts(&settings.languages), text);
  synthesize(&talk.endpoint, model, &key, &spoken)
    .await
    .map_err(|message| (StatusCode::BAD_GATEWAY, scrub(&message, &key)))
}

/// What the speech model says for the waiting message `text`.
fn spoken_text(set: &TalkTexts, text: &str) -> String {
  format!("{}{text}\n{}", set.lead, set.confirm)
}

fn check_text(text: &str) -> Result<(), (StatusCode, String)> {
  if text.trim().is_empty() {
    return Err((StatusCode::BAD_REQUEST, "text is empty".to_string()));
  }
  if text.chars().count() > MAX_TEXT_CHARS {
    return Err((
      StatusCode::PAYLOAD_TOO_LARGE,
      format!("text is longer than {MAX_TEXT_CHARS} characters"),
    ));
  }
  Ok(())
}

/// The model's streamed answer: server-sent events whose `data` lines carry base64 audio.
struct Speech {
  answer: reqwest::Response,
  key: String,
  /// The bytes of the answer not yet split into lines.
  pending: Vec<u8>,
  /// Audio read and not yet sent on.
  audio: Vec<u8>,
  /// Whether the model reported that it finished the sentence.
  finished: bool,
}

impl Speech {
  /// The next block of audio, `None` at the whole sentence's end. An answer that ends early is an error.
  async fn next(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, String> {
    loop {
      self.take_lines()?;
      if !self.audio.is_empty() {
        return Ok(Some(std::mem::take(&mut self.audio)));
      }
      let chunk = timeout(wait, self.answer.chunk())
        .await
        .map_err(|_| "the speech service stopped answering".to_string())?
        .map_err(|error| scrub(&error.to_string(), &self.key))?;
      match chunk {
        Some(chunk) => self.pending.extend_from_slice(&chunk),
        None if self.finished => return Ok(None),
        None => return Err("the speech service ended before the sentence did".to_string()),
      }
    }
  }

  fn take_lines(&mut self) -> Result<(), String> {
    while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
      let line: Vec<u8> = self.pending.drain(..=end).collect();
      let Some(data) = line.strip_prefix(b"data:") else {
        continue;
      };
      let event: Value = serde_json::from_slice(data)
        .map_err(|error| format!("the speech service sent an unreadable event: {error}"))?;
      let candidate = &event["candidates"][0];
      for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
        if let Some(data) = part["inlineData"]["data"].as_str() {
          let block = STANDARD
            .decode(data)
            .map_err(|error| format!("the speech service sent unreadable audio: {error}"))?;
          self.audio.extend_from_slice(&block);
        }
      }
      self.finished |= candidate["finishReason"] == "STOP";
    }
    Ok(())
  }

  /// The answer to the page: the first block, which `synthesize` read, then each block as it arrives.
  fn into_response(mut self) -> Response {
    let first = std::mem::take(&mut self.audio);
    let body = stream::unfold((Some(first), Some(self)), |(first, speech)| async move {
      if let Some(block) = first {
        return Some((Ok(block), (None, speech)));
      }
      let mut speech = speech?;
      match speech.next(GAP_TIMEOUT).await {
        Ok(Some(block)) => Some((Ok(block), (None, Some(speech)))),
        Ok(None) => None,
        Err(message) => {
          tracing::warn!(error = %message, "talk speech cut off");
          Some((Err(std::io::Error::other(message)), (None, None)))
        }
      }
    });
    Response::builder()
      .header(CONTENT_TYPE, "audio/pcm;rate=24000")
      .body(Body::from_stream(body))
      .expect("a fixed audio response builds")
  }
}

/// Asks `model` at `endpoint` to say `text` and waits for its first audio, so a refusal or a silent answer fails here.
async fn synthesize(endpoint: &str, model: &str, key: &str, text: &str) -> Result<Speech, String> {
  let base = endpoint.trim_end_matches('/');
  let body = json!({
    "contents": [{"role": "user", "parts": [{"text": text}]}],
    "generationConfig": {
      "responseModalities": ["AUDIO"],
      "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": SPEECH_VOICE}}},
    },
  });
  let client = http_client::client(&Settings::from_env())
    .map_err(|error| format!("cannot build the HTTP client: {error}"))?;
  let send = client
    .post(format!("{base}/models/{model}:streamGenerateContent?alt=sse"))
    .header(X_GOOG_API_KEY, key)
    .header(CONTENT_TYPE.as_str(), APPLICATION_JSON)
    .body(serde_json::to_vec(&body).map_err(|error| error.to_string())?)
    .send();
  let answer = async {
    let answer = send.await.map_err(|error| scrub(&error.to_string(), key))?;
    let status = answer.status();
    if !status.is_success() {
      let text = answer.text().await.map_err(|error| scrub(&error.to_string(), key))?;
      let shown: String = scrub(&text, key).chars().take(300).collect();
      return Err(format!("the speech service answered {status}: {shown}"));
    }
    let mut speech = Speech {
      answer,
      key: key.to_string(),
      pending: Vec::new(),
      audio: Vec::new(),
      finished: false,
    };
    speech.audio =
      speech.next(FIRST_AUDIO_TIMEOUT).await?.ok_or("the speech service sent no audio")?;
    Ok(speech)
  };
  timeout(FIRST_AUDIO_TIMEOUT, answer)
    .await
    .map_err(|_| "the speech service gave no audio in time".to_string())?
}

#[cfg(test)]
mod tests {
  use std::io::{Read, Write};
  use std::net::TcpListener;
  use std::thread::JoinHandle;

  use super::*;

  const KEY: &str = "synthetic-key-value";
  const MODEL: &str = "synthetic-speech";

  /// A local server that answers one request with `status` and `body`, and returns its base URL and the request.
  fn stub(status: u16, body: String) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
    let address = listener.local_addr().expect("the local address");
    let handle = std::thread::spawn(move || {
      let (mut stream, _) = listener.accept().expect("accept a request");
      let mut data = Vec::new();
      let mut chunk = [0u8; 1024];
      // The request's body is one JSON object, so it ends with its closing braces.
      while !data.ends_with(b"}}}}}") && !data.ends_with(b"}]}") {
        let read = stream.read(&mut chunk).expect("read the request");
        assert_ne!(read, 0, "the request ended early");
        data.extend_from_slice(&chunk[..read]);
      }
      let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
      );
      stream.write_all(format!("{head}{body}").as_bytes()).expect("write the answer");
      String::from_utf8_lossy(&data).to_string()
    });
    (format!("http://{address}/v1beta"), handle)
  }

  fn event(audio: &[u8], finish: Option<&str>) -> String {
    let candidate = json!({
      "content": {"parts": [{"inlineData": {"data": STANDARD.encode(audio)}}]},
      "finishReason": finish,
    });
    format!("data: {}\r\n\r\n", json!({"candidates": [candidate]}))
  }

  #[tokio::test]
  async fn the_speech_holds_the_text_and_the_key_stays_in_the_request_header() {
    let (endpoint, handle) = stub(200, event(&[1, 2], None) + &event(&[3, 4], Some("STOP")));
    let mut speech =
      synthesize(&endpoint, MODEL, KEY, "昨晚跑完了没有").await.expect("speech starts");
    let mut audio = std::mem::take(&mut speech.audio);
    while let Some(block) = speech.next(GAP_TIMEOUT).await.expect("the speech is whole") {
      audio.extend(block);
    }
    assert_eq!(audio, [1, 2, 3, 4]);
    let request = handle.join().expect("the stub finished");
    assert!(
      request.starts_with("POST /v1beta/models/synthetic-speech:streamGenerateContent?alt=sse ")
    );
    assert!(request.to_lowercase().contains(&format!("x-goog-api-key: {KEY}")), "{request}");
    assert!(request.contains("昨晚跑完了没有"), "{request}");
  }

  #[tokio::test]
  async fn a_refusal_and_an_answer_without_audio_fail_with_a_cause_and_no_key() {
    for (status, body, cause) in [
      (403, format!("{KEY} refused"), "403"),
      (200, String::new(), "ended before"),
      (200, event(&[], Some("STOP")), "no audio"),
    ] {
      let (endpoint, handle) = stub(status, body);
      let error =
        synthesize(&endpoint, MODEL, KEY, "synthetic").await.err().expect("the speech fails");
      assert!(error.contains(cause), "{error}");
      assert!(!error.contains(KEY), "{error}");
      handle.join().expect("the stub finished");
    }
  }

  #[tokio::test]
  async fn an_answer_that_ends_early_is_an_error_after_its_audio() {
    let (endpoint, handle) = stub(200, event(&[1, 2], None));
    let mut speech = synthesize(&endpoint, MODEL, KEY, "synthetic").await.expect("speech starts");
    assert_eq!(std::mem::take(&mut speech.audio), [1, 2]);
    let error = speech.next(GAP_TIMEOUT).await.expect_err("a cut-off sentence fails");
    assert!(error.contains("ended before"), "{error}");
    handle.join().expect("the stub finished");
  }

  #[test]
  fn the_speech_leads_into_the_text() {
    for language in ["zh", "en"] {
      let set = languages::texts(&[language.to_string()]);
      let spoken = spoken_text(set, "synthetic");
      assert!(spoken.starts_with(&format!("{}synthetic\n", set.lead)), "{spoken}");
      assert!(!set.lead.is_empty());
    }
  }

  #[test]
  fn the_text_is_bounded_and_not_empty() {
    assert!(check_text(&"对".repeat(MAX_TEXT_CHARS)).is_ok());
    let long = check_text(&"对".repeat(MAX_TEXT_CHARS + 1)).expect_err("too long");
    assert_eq!(long.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(check_text("  ").expect_err("empty").0, StatusCode::BAD_REQUEST);
  }
}
