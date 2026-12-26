//! The `gemini` protocol's session: the setup, the recording's turn and the silent turns after it.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use charliebot_compat::ws_client::Message;
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_core::text_repr;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch::Receiver;
use tokio::time::Instant;

use crate::audio::{AudioQueue, SAMPLE_RATE};
use crate::transcription_session::{
  AudioPacer, AudioPacerConfig, TranscriptEvent, TranscriptKind, TranscriptionError, VoiceSocket,
  abort_sender_task, dumps_default, emit, join_segments, language_spec, message_text,
  normalize_transcript, parse_json, receive_result, send_json, wait_cancelled,
};

pub(super) const GEMINI_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounds all silent turns together, from the client's `activityEnd` of the first one, and every other wait once a
/// transcription of the fully sent recording is held. On 2026-12-26, over 198 recordings, the last answer came at most
/// 0.89 s after the end of the recording. Keep it below the browser's final budget (`voice-input.js`).
const GEMINI_SILENT_TURN_LIMIT: Duration = Duration::from_millis(1_500);
/// 0.3 s of 16-bit mono PCM at `SAMPLE_RATE`.
const GEMINI_SILENT_TURN_BYTES: usize = SAMPLE_RATE * 3 / 10 * 2;

/// The turn whose end the Gemini session waits for.
enum GeminiTurn {
  Recording,
  Silent {
    brought_text: bool,
  },
  /// No turn brought text: the session stays without a final transcript until the server closes or the caller cancels.
  Unanswered,
}

pub(super) struct GeminiSessionConfig {
  pub(super) model: String,
  pub(super) vocabulary: Vec<String>,
  pub(super) languages: Vec<String>,
  pub(super) pacing: AudioPacerConfig,
}

pub(super) async fn run_gemini_session<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  audio: Arc<AudioQueue>,
  cancelled: &mut Receiver<bool>,
  events: UnboundedSender<TranscriptEvent>,
  config: GeminiSessionConfig,
) -> Result<(), TranscriptionError> {
  let setup_send = tokio::select! {
    result = socket.send(Message::Text(dumps_default(&gemini_setup(&config.model, &config.vocabulary, &config.languages)))) => result,
    _ = wait_cancelled(cancelled) => return Ok(()),
  };
  setup_send.map_err(|error| TranscriptionError::Failure(error.to_string()))?;
  let setup_reply = tokio::select! {
    result = tokio::time::timeout(GEMINI_OPEN_TIMEOUT, socket.recv()) => result
      .map_err(|_| TranscriptionError::Failure("timed out waiting for setup reply".to_string()))?,
    _ = wait_cancelled(cancelled) => return Ok(()),
  };
  let setup_reply = receive_result(setup_reply)?;
  let Some(raw) = setup_reply else {
    return Err(TranscriptionError::Failure("connection closed during setup".to_string()));
  };
  let reply_text = message_text(raw)?;
  let reply: Value = parse_json(&reply_text).map_err(TranscriptionError::Rejected)?;
  if reply.get("setupComplete").is_none() {
    return Err(TranscriptionError::Rejected(format!(
      "setup reply was not setupComplete: {}",
      sorted_object_keys(&reply)
    )));
  }

  let sender_task = tokio::spawn(gemini_send_audio(
    Arc::clone(&socket),
    Arc::clone(&audio),
    cancelled.clone(),
    config.pacing,
  ));
  let mut sender_task = Some(sender_task);
  // The server can end a turn's transcription at the speaker's first pause and hand over the rest as the next turn's.
  // Silent turns after the recording's turn collect that rest.
  let mut turn = GeminiTurn::Recording;
  let mut texts: Vec<String> = Vec::new();
  let mut recording_sent = false;
  let mut deadline: Option<Instant> = None;
  let result = loop {
    if recording_sent && !texts.is_empty() {
      deadline.get_or_insert_with(|| Instant::now() + GEMINI_SILENT_TURN_LIMIT);
    }
    tokio::select! {
      // The sender comes before the socket, so a close that follows the recording's end finds it marked as sent.
      biased;
      _ = wait_cancelled(cancelled) => break Ok(()),
      result = async { sender_task.as_mut().expect("sender task is present").await }, if sender_task.is_some() => {
        sender_task = None;
        match result {
          Ok(Ok(())) => recording_sent = true,
          Ok(Err(error)) => break Err(TranscriptionError::Failure(error)),
          Err(error) if error.is_cancelled() => {}
          Err(error) => break Err(TranscriptionError::Failure(error.to_string())),
        }
      }
      _ = async { tokio::time::sleep_until(deadline.expect("the deadline is set")).await }, if deadline.is_some() => {
        break Ok(());
      }
      incoming = socket.recv() => {
        let incoming = match receive_result(incoming) {
          Ok(incoming) => incoming,
          Err(error) => break Err(error),
        };
        let Some(raw) = incoming else {
          break Err(TranscriptionError::Failure("connection closed before a final transcription".to_string()));
        };
        let raw = match message_text(raw) {
          Ok(raw) => raw,
          Err(error) => break Err(error),
        };
        let message = match parse_json(&raw) {
          Ok(message) => message,
          Err(error) => break Err(TranscriptionError::Failure(error)),
        };
        let content = message.get("serverContent").unwrap_or(&Value::Null);
        if let Some(text) = content.get("interimInputTranscription").and_then(|value| value.get("text")).and_then(Value::as_str) {
          // A silent turn's preview lacks the earlier turns' text, so it would shrink the shown text.
          if matches!(turn, GeminiTurn::Recording)
            && !emit(&events, TranscriptKind::Partial, normalize_transcript(text.to_string()), Some(audio.sent_samples())).await
          {
            break Ok(());
          }
          continue;
        }
        if let Some(text) = content.get("inputTranscription").and_then(|value| value.get("text")).and_then(Value::as_str)
          && !text.is_empty()
        {
          texts.push(text.to_string());
          if let GeminiTurn::Silent { brought_text } = &mut turn {
            *brought_text = true;
          }
        }
        if message.get("voiceActivity").and_then(|value| value.get("type")).and_then(Value::as_str) != Some("ACTIVITY_END") {
          continue;
        }
        match turn {
          GeminiTurn::Recording => {
            // The server ends the recording's turn only after it has the client's `activityEnd`.
            recording_sent = true;
            if let Some(task) = sender_task.take() {
              abort_sender_task(task).await?;
            }
          }
          GeminiTurn::Silent { brought_text: true } => {}
          GeminiTurn::Silent { brought_text: false } => {
            if !texts.is_empty() {
              break Ok(());
            }
            turn = GeminiTurn::Unanswered;
            deadline = None;
            continue;
          }
          GeminiTurn::Unanswered => continue,
        }
        turn = GeminiTurn::Silent { brought_text: false };
        let limit = *deadline.get_or_insert_with(|| Instant::now() + GEMINI_SILENT_TURN_LIMIT);
        let sent = tokio::select! {
          sent = tokio::time::timeout_at(limit, gemini_send_silent_turn(socket.as_ref())) => sent,
          _ = wait_cancelled(cancelled) => break Ok(()),
        };
        match sent {
          Ok(Ok(())) => {}
          Ok(Err(error)) => break Err(TranscriptionError::Failure(error)),
          Err(_) => break Ok(()),
        }
      }
    }
  };
  if let Some(task) = sender_task {
    abort_sender_task(task).await?;
  }
  if *cancelled.borrow() || !recording_sent || texts.is_empty() {
    return result;
  }
  // A silent turn can only add text, so its failure keeps what is held.
  if let Err(error) = result {
    tracing::warn!(target: VOICE_LOG_TARGET, reason = %error, "voice_silent_turn_failed");
  }
  emit(&events, TranscriptKind::Final, join_segments(&texts), None).await;
  Ok(())
}

async fn gemini_send_audio<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  audio: Arc<AudioQueue>,
  mut cancelled: Receiver<bool>,
  pacing: AudioPacerConfig,
) -> Result<(), String> {
  send_json(socket.as_ref(), gemini_activity("activityStart")).await?;
  let mut pacer = AudioPacer::new(audio, pacing);
  while let Some(chunk) = pacer.next_audio(&mut cancelled).await {
    let chunk_bytes = chunk.len();
    send_json(socket.as_ref(), gemini_audio(&chunk)).await?;
    pacer.mark_sent(chunk_bytes);
  }
  if !*cancelled.borrow() {
    send_json(socket.as_ref(), gemini_activity("activityEnd")).await?;
  }
  Ok(())
}

async fn gemini_send_silent_turn<S: VoiceSocket>(socket: &S) -> Result<(), String> {
  send_json(socket, gemini_activity("activityStart")).await?;
  send_json(socket, gemini_audio(&[0; GEMINI_SILENT_TURN_BYTES])).await?;
  send_json(socket, gemini_activity("activityEnd")).await
}

fn gemini_activity(signal: &str) -> Value {
  json!({ "realtimeInput": { signal: {} } })
}

fn gemini_audio(pcm: &[u8]) -> Value {
  json!({
    "realtimeInput": {
      "audio": {
        "data": base64::engine::general_purpose::STANDARD.encode(pcm),
        "mimeType": format!("audio/pcm;rate={SAMPLE_RATE}")
      }
    }
  })
}

/// The `inputAudioTranscription` hints a Gemini live setup takes from `voice.vocabulary` and `voice.languages`.
/// An empty list adds no key.
pub(crate) fn gemini_transcription_hints(vocabulary: &[String], languages: &[String]) -> Value {
  let language_codes: Vec<&str> =
    languages.iter().filter_map(|code| language_spec(code).map(|spec| spec.gemini_code)).collect();
  let mut hints = json!({});
  if !language_codes.is_empty() {
    hints["languageCodes"] = json!(language_codes);
  }
  if !vocabulary.is_empty() {
    hints["customVocabulary"] = json!(vocabulary);
  }
  hints
}

fn gemini_setup(model: &str, vocabulary: &[String], languages: &[String]) -> Value {
  let mut transcription = gemini_transcription_hints(vocabulary, languages);
  transcription["mode"] = json!("VERBATIM");
  json!({
    "setup": {
      "model": model,
      "generationConfig": { "responseModalities": ["TEXT"] },
      "inputAudioTranscription": transcription,
      "realtimeInputConfig": {
        "automaticActivityDetection": { "disabled": true }
      }
    }
  })
}

fn sorted_object_keys(value: &Value) -> String {
  let mut keys: Vec<&str> =
    value.as_object().map(|object| object.keys().map(String::as_str).collect()).unwrap_or_default();
  keys.sort_unstable();
  format!("[{}]", keys.iter().map(|key| text_repr::str_repr(key)).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
mod tests {
  use super::super::tests::{FakeVoiceSocket, VirtualClock};
  use super::*;
  use charliebot_compat::ws_client;
  use tokio::sync::Mutex as AsyncMutex;
  use tokio::sync::mpsc;
  use tokio::sync::mpsc::UnboundedReceiver;
  use tokio::sync::watch::{self, Sender};
  use tokio::task::JoinHandle;

  struct FakeGemini {
    frames: UnboundedReceiver<Message>,
    replies: UnboundedSender<Result<Message, ws_client::Error>>,
    events: UnboundedReceiver<TranscriptEvent>,
    session: JoinHandle<Result<(), TranscriptionError>>,
    _cancel: Sender<bool>,
  }

  impl FakeGemini {
    /// A session past its setup, whose recording of one chunk the fake server has received up to `activityEnd`.
    async fn after_recording() -> Self {
      let audio = AudioQueue::new_with_limits_for_test(2, 0);
      assert!(audio.put(vec![1; 2]).await);
      audio.end(None).await;
      let (outgoing, frames) = mpsc::unbounded_channel();
      let (replies, incoming) = mpsc::unbounded_channel();
      let socket = Arc::new(FakeVoiceSocket { outgoing, incoming: AsyncMutex::new(incoming) });
      let (events, event_receiver) = mpsc::unbounded_channel();
      let (cancel, mut cancelled) = watch::channel(false);
      let config = GeminiSessionConfig {
        model: "synthetic-model".to_string(),
        vocabulary: Vec::new(),
        languages: Vec::new(),
        pacing: AudioPacerConfig { clock: Arc::new(VirtualClock::new()), bytes_per_second: 2.0 },
      };
      let session = tokio::spawn(async move {
        run_gemini_session(socket, audio, &mut cancelled, events, config).await
      });
      let mut fake = Self { frames, replies, events: event_receiver, session, _cancel: cancel };
      fake.frame().await;
      fake.reply(json!({ "setupComplete": {} }));
      for _ in 0..3 {
        fake.frame().await;
      }
      fake
    }

    async fn frame(&mut self) -> Value {
      // A virtual-time limit: a client that sends nothing fails the test instead of hanging it.
      let frame = tokio::time::timeout(Duration::from_secs(10), self.frames.recv()).await;
      match frame.expect("the client sends in time").expect("the client sends a frame") {
        Message::Text(frame) => serde_json::from_str(&frame).expect("the frame is JSON"),
        message => panic!("expected a text frame, got {message:?}"),
      }
    }

    fn reply(&self, message: Value) {
      self.replies.send(Ok(Message::Text(message.to_string()))).expect("the session is open");
    }

    /// Answers the open turn in the server's order, after checking that the client waits for the turn's end.
    async fn end_turn(&mut self, text: Option<&str>) {
      if let Some(text) = text {
        self.reply(json!({ "serverContent": { "inputTranscription": { "text": text } } }));
      }
      self.reply(json!({ "serverContent": { "generationComplete": true } }));
      tokio::time::sleep(Duration::from_millis(1)).await;
      assert!(self.frames.try_recv().is_err(), "the client sends nothing before ACTIVITY_END");
      self.reply(json!({ "voiceActivity": { "type": "ACTIVITY_END" } }));
    }

    async fn silent_turn(&mut self) {
      assert_eq!(self.frame().await, gemini_activity("activityStart"));
      assert_eq!(self.frame().await, gemini_audio(&[0; 9_600]));
      assert_eq!(self.frame().await, gemini_activity("activityEnd"));
    }

    /// The session's one Final, after which it ends successfully without sending another frame.
    async fn final_text(mut self) -> String {
      let event = self.events.recv().await.expect("the session emits a Final");
      assert_eq!(event.kind, TranscriptKind::Final);
      event.acknowledged.send(()).expect("the session waits for the acknowledgement");
      self.session.await.expect("the session task completes").expect("the session succeeds");
      assert!(self.events.recv().await.is_none());
      assert!(self.frames.recv().await.is_none());
      event.text
    }
  }

  #[tokio::test(start_paused = true)]
  async fn gemini_silent_turn_text_follows_the_recording_text() {
    let mut fake = FakeGemini::after_recording().await;
    fake.end_turn(Some("第 一 句 .")).await;
    fake.silent_turn().await;
    fake.end_turn(Some("第 二 句")).await;
    fake.silent_turn().await;
    fake.end_turn(None).await;
    assert_eq!(fake.final_text().await, "第一句.第二句");
  }

  #[tokio::test(start_paused = true)]
  async fn gemini_empty_silent_turn_ends_the_session() {
    let mut fake = FakeGemini::after_recording().await;
    fake.end_turn(Some("first")).await;
    fake.silent_turn().await;
    fake.end_turn(None).await;
    assert_eq!(fake.final_text().await, "first");
  }

  #[tokio::test(start_paused = true)]
  async fn gemini_silent_turns_continue_while_they_bring_text() {
    let mut fake = FakeGemini::after_recording().await;
    fake.end_turn(None).await;
    for text in ["one", "two"] {
      fake.silent_turn().await;
      fake.end_turn(Some(text)).await;
    }
    fake.silent_turn().await;
    fake.end_turn(None).await;
    assert_eq!(fake.final_text().await, "one two");
  }

  #[tokio::test(start_paused = true)]
  async fn gemini_unanswered_silent_turn_ends_at_the_time_limit() {
    let mut fake = FakeGemini::after_recording().await;
    fake.end_turn(Some("first")).await;
    fake.silent_turn().await;
    let started = Instant::now();
    assert_eq!(fake.final_text().await, "first");
    let elapsed = started.elapsed();
    assert!(elapsed <= GEMINI_SILENT_TURN_LIMIT, "{elapsed:?}");
    assert!(elapsed >= GEMINI_SILENT_TURN_LIMIT - Duration::from_millis(5), "{elapsed:?}");
  }

  #[tokio::test(start_paused = true)]
  async fn gemini_close_during_a_silent_turn_keeps_the_text() {
    let mut fake = FakeGemini::after_recording().await;
    fake.end_turn(Some("first")).await;
    fake.silent_turn().await;
    fake.replies.send(Ok(Message::Close(None))).expect("the session is open");
    assert_eq!(fake.final_text().await, "first");
  }
}
