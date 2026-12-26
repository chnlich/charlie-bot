//! The `openai_realtime` transcription protocol: the OpenAI Realtime transcription format, spoken to any server that
//! implements it on `/v1/realtime`.
//!
//! A session connects with the key in the `Authorization` header and waits for `session.created`. It sends one
//! `session.update` that names the audio format, the transcription model, and the configured vocabulary and language
//! as the transcription prompt and language. The server decides whether to use them. The session then streams the
//! recording as 24 kHz PCM16 in `input_audio_buffer.append` events, and sends `input_audio_buffer.commit` when the
//! recording ends.
//!
//! The server sends one `conversation.item.input_audio_transcription.completed` per segment it cuts. Each segment
//! updates the preview with the text so far. A completed event before the commit contributes to that preview but does
//! not end the turn. The first completed event after the commit ends the turn and sends the joined transcript.
//!
//! The server cuts segments by its own voice activity detection, so after a pause at the end of a recording it has
//! completed the last segment before the commit and sends nothing after it. A session that holds a segment therefore
//! ends with the joined transcript when none follows within `TRAILING_SEGMENT_TIMEOUT` of the commit. A session with no
//! segment waits `END_TIMEOUT` and then fails with the observed event names.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine;
use charliebot_compat::ws_client::{
  self, Message, Options, Sender, Settings, WEBSOCKETS_16_DEFAULTS,
};
use charliebot_core::headers::{AUTHORIZATION, bearer_value};
use serde_json::{Value, json};
use tokio::sync::{mpsc::UnboundedSender, watch};
use tokio::time::Instant;

use crate::audio::{AudioQueue, SAMPLE_RATE};
use crate::resample::{StreamResampler, s16_le_to_f32, to_s16};
use crate::transcription_session::{
  AUDIO_BYTES_PER_SECOND, AudioPacer, AudioPacerConfig, Backend, TranscriptEvent, TranscriptKind,
  TranscriptionError, WS_CLIENT_CLOSE_TIMEOUT, abort_sender_task, close_sender, emit,
  language_spec, message_text, missing_credential, normalize_transcript, parse_json,
  receive_result, wait_cancelled,
};

/// The open timeout. It bounds the connection and the wait for `session.created`.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a session with no segment waits after the commit for a completed transcription before it fails.
const END_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a session that holds a segment waits after the commit for another one before it ends with those it has. The
/// longest delay of a completed event after the commit was 0.91 s in 115 measured runs. The browser waits at least 2 s
/// for the final, so this stays below that.
const TRAILING_SEGMENT_TIMEOUT: Duration = Duration::from_millis(1_500);
/// The sample rate of the `pcm16` audio the format carries.
const WIRE_RATE: u32 = 24_000;

/// The transcription hints a session sends. The server decides whether to use them.
#[derive(Debug, PartialEq)]
struct SessionHints {
  /// The vocabulary joined by commas, sent as the transcription prompt. Absent when the vocabulary is empty.
  prompt: Option<String>,
  /// The one language the transcription takes. Absent unless exactly one code is configured: the field takes one code,
  /// so with several the server detects the language.
  language: Option<&'static str>,
}

impl SessionHints {
  fn new(vocabulary: &[String], languages: &[String]) -> Self {
    let codes: Vec<&'static str> = languages
      .iter()
      .filter_map(|code| language_spec(code).map(|spec| spec.openai_code))
      .collect();
    Self {
      prompt: (!vocabulary.is_empty()).then(|| vocabulary.join(", ")),
      language: match codes.as_slice() {
        [code] => Some(*code),
        _ => None,
      },
    }
  }
}

/// What a session needs beyond its socket.
struct SessionConfig {
  model: String,
  hints: SessionHints,
  pacing: AudioPacerConfig,
  end_timeout: Duration,
}

/// Transcribe `audio` through the server that `backend` names, with its model, its token and the hints the
/// configured `vocabulary` and `languages` give.
pub(crate) async fn transcribe(
  backend: &Backend,
  audio: Arc<AudioQueue>,
  cancelled: &mut watch::Receiver<bool>,
  events: UnboundedSender<TranscriptEvent>,
  vocabulary: &[String],
  languages: &[String],
) -> Result<(), TranscriptionError> {
  let token = backend
    .token
    .as_deref()
    .ok_or_else(|| TranscriptionError::Rejected(missing_credential(&backend.credential)))?;
  let url = format!("{}?model={}", backend.endpoint, backend.model);
  let authorization = bearer_value(token);
  let headers = [(AUTHORIZATION, authorization.as_str())];
  let options = Options {
    open_timeout: Some(OPEN_TIMEOUT),
    close_timeout: Some(WS_CLIENT_CLOSE_TIMEOUT),
    max_size: WEBSOCKETS_16_DEFAULTS.max_size,
    ping_interval: WEBSOCKETS_16_DEFAULTS.ping_interval,
    ping_timeout: WEBSOCKETS_16_DEFAULTS.ping_timeout,
  };
  let settings = Settings::from_env();
  let connected = tokio::select! {
    result = ws_client::connect_with_headers(&url, &headers, &options, &settings) => result,
    _ = wait_cancelled(cancelled) => return Ok(()),
  };
  let (sender, receiver) =
    connected.map_err(|error| TranscriptionError::Failure(error.to_string()))?;
  let pacing = AudioPacerConfig {
    clock: Arc::clone(&backend.clock),
    bytes_per_second: AUDIO_BYTES_PER_SECOND,
  };
  let session = SessionConfig {
    model: backend.model.clone(),
    hints: SessionHints::new(vocabulary, languages),
    pacing,
    end_timeout: END_TIMEOUT,
  };
  run_connected(sender, receiver, audio, cancelled, events, session).await
}

async fn run_connected(
  sender: Sender,
  mut receiver: ws_client::Receiver,
  audio: Arc<AudioQueue>,
  cancelled: &mut watch::Receiver<bool>,
  events: UnboundedSender<TranscriptEvent>,
  config: SessionConfig,
) -> Result<(), TranscriptionError> {
  let sender = Arc::new(sender);
  let result = run_session(&sender, &mut receiver, audio, cancelled, events, config).await;
  close_sender(&sender, result).await
}

async fn run_session(
  sender: &Arc<Sender>,
  receiver: &mut ws_client::Receiver,
  audio: Arc<AudioQueue>,
  cancelled: &mut watch::Receiver<bool>,
  events: UnboundedSender<TranscriptEvent>,
  config: SessionConfig,
) -> Result<(), TranscriptionError> {
  let created = tokio::select! {
    incoming = tokio::time::timeout(OPEN_TIMEOUT, receiver.recv()) => incoming
      .map_err(|_| TranscriptionError::Failure("timed out waiting for session.created".to_string()))?,
    _ = wait_cancelled(cancelled) => return Ok(()),
  };
  let Some(message) = receive_result(created)? else {
    return Err(TranscriptionError::Failure(
      "connection closed before session.created".to_string(),
    ));
  };
  let first = event_of(message)?;
  match event_type(&first) {
    "session.created" => {}
    "error" => {
      return Err(TranscriptionError::Rejected(format!(
        "session rejected: {}",
        error_text(&first)
      )));
    }
    _ => {
      return Err(TranscriptionError::Rejected(format!(
        "the first event was not session.created: {first}"
      )));
    }
  }
  send_json(sender, session_update(&config.model, &config.hints))
    .await
    .map_err(TranscriptionError::Failure)?;

  let committed = Arc::new(OnceLock::new());
  let mut sender_task = Some(tokio::spawn(send_audio(
    Arc::clone(sender),
    Arc::clone(&audio),
    cancelled.clone(),
    config.pacing,
    Arc::clone(&committed),
  )));
  let mut segments: Vec<String> = Vec::new();
  let mut observed_event_types = vec![event_type(&first).to_string()];
  let end_timer = tokio::time::sleep(config.end_timeout);
  tokio::pin!(end_timer);
  let mut awaiting_end = false;
  let result = loop {
    tokio::select! {
      biased;
      result = async { sender_task.as_mut().expect("sender task is present").await }, if sender_task.is_some() => {
        sender_task = None;
        match result {
          Ok(Ok(())) => {
            // The sender can commit while the relay is acknowledging a preview.
            let Some(&sent_at) = committed.get() else { break Ok(()) };
            awaiting_end = true;
            let timeout = if segments.is_empty() { config.end_timeout } else { TRAILING_SEGMENT_TIMEOUT };
            end_timer.as_mut().reset(sent_at + timeout);
          }
          Ok(Err(error)) => break Err(TranscriptionError::Failure(error)),
          Err(error) if error.is_cancelled() => {}
          Err(error) => break Err(TranscriptionError::Failure(error.to_string())),
        }
      }
      incoming = receiver.recv() => {
        let message = match receive_result(incoming) {
          Ok(Some(message)) => message,
          Ok(None) => break Err(TranscriptionError::Failure("connection closed before a final transcription".to_string())),
          Err(error) => break Err(error),
        };
        let event = match event_of(message) {
          Ok(event) => event,
          Err(error) => break Err(error),
        };
        let event_name = event_type(&event);
        observed_event_types.push(event_name.to_string());
        match event_name {
          "conversation.item.input_audio_transcription.completed" => {
            let Some(text) = event.get("transcript").and_then(Value::as_str) else {
              break Err(TranscriptionError::Failure(format!("transcription event has no transcript: {event}")));
            };
            segments.push(text.to_string());
            let transcript = join_segments(&segments);
            if committed.get().is_some() {
              emit(&events, TranscriptKind::Final, transcript, None).await;
              break Ok(());
            }
            if !emit(&events, TranscriptKind::Partial, transcript, Some(audio.sent_samples())).await {
              break Ok(());
            }
          }
          "error" => break Err(TranscriptionError::Failure(format!("server error: {}", error_text(&event)))),
          _ => {}
        }
      }
      _ = &mut end_timer, if awaiting_end => {
        // A completed event after the commit ends the loop, so any segment held here arrived before it.
        if !segments.is_empty() {
          emit(&events, TranscriptKind::Final, join_segments(&segments), None).await;
          break Ok(());
        }
        break Err(TranscriptionError::Failure(format!(
          "no conversation.item.input_audio_transcription.completed within {:?} after the commit; last observed events: {:?}",
          config.end_timeout, observed_event_types
        )));
      }
      _ = wait_cancelled(cancelled) => break Ok(()),
    }
  };
  if let Some(task) = sender_task {
    abort_sender_task(task).await?;
  }
  result
}

/// Stream the recording: each chunk is resampled to 24 kHz and appended, and the commit follows the last chunk. The
/// commit is marked only after the websocket send succeeds.
async fn send_audio(
  sender: Arc<Sender>,
  audio: Arc<AudioQueue>,
  mut cancelled: watch::Receiver<bool>,
  pacing: AudioPacerConfig,
  committed: Arc<OnceLock<Instant>>,
) -> Result<(), String> {
  let mut pacer = AudioPacer::new(Arc::clone(&audio), pacing);
  let mut resampler = StreamResampler::new(SAMPLE_RATE as u32, WIRE_RATE)?;
  while let Some(chunk) = pacer.next_audio(&mut cancelled).await {
    let chunk_bytes = chunk.len();
    append_audio(&sender, &resampler.push(&s16_le_to_f32(&chunk)?)?).await?;
    pacer.mark_sent(chunk_bytes);
  }
  if !*cancelled.borrow() {
    append_audio(&sender, &resampler.finish()?).await?;
    send_json(&sender, json!({ "type": "input_audio_buffer.commit" })).await?;
    committed.set(Instant::now()).expect("the sender commits once");
  }
  Ok(())
}

async fn append_audio(sender: &Sender, samples: &[f32]) -> Result<(), String> {
  if samples.is_empty() {
    return Ok(());
  }
  let pcm: Vec<u8> = samples.iter().flat_map(|sample| to_s16(*sample).to_le_bytes()).collect();
  let audio = base64::engine::general_purpose::STANDARD.encode(pcm);
  send_json(sender, json!({ "type": "input_audio_buffer.append", "audio": audio })).await
}

/// The session settings the protocol names: the audio format, the transcription settings and server-side turn detection.
/// The transcription `language` and `prompt` appear only when the hints set them.
fn session_update(model: &str, hints: &SessionHints) -> Value {
  let mut transcription = json!({ "model": model });
  if let Some(language) = hints.language {
    transcription["language"] = json!(language);
  }
  if let Some(prompt) = &hints.prompt {
    transcription["prompt"] = json!(prompt);
  }
  json!({
    "type": "session.update",
    "session": {
      "input_audio_format": "pcm16",
      "input_audio_transcription": transcription,
      "turn_detection": { "type": "server_vad" }
    }
  })
}

async fn send_json(sender: &Sender, value: Value) -> Result<(), String> {
  sender.send(Message::Text(value.to_string())).await.map_err(|error| error.to_string())
}

/// The segments joined by single spaces, normalized as the other protocols' transcripts are. An empty segment adds
/// no space.
fn join_segments(segments: &[String]) -> String {
  let parts: Vec<&str> =
    segments.iter().map(String::as_str).filter(|text| !text.is_empty()).collect();
  normalize_transcript(parts.join(" "))
}

/// The JSON event in a text frame. A frame that is not JSON fails the session.
fn event_of(message: Message) -> Result<Value, TranscriptionError> {
  parse_json(&message_text(message)?).map_err(TranscriptionError::Failure)
}

fn event_type(event: &Value) -> &str {
  event.get("type").and_then(Value::as_str).unwrap_or_default()
}

/// The `error` object an error event carries, or the whole event when it carries none.
fn error_text(event: &Value) -> String {
  event.get("error").unwrap_or(event).to_string()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::transcription_session::{BackendKind, EventLoopClock};
  use futures_util::{SinkExt, StreamExt};
  use std::future::Future;
  use std::sync::Mutex as StdMutex;
  use tokio::net::{TcpListener, TcpStream};
  use tokio::task::JoinHandle;
  use tokio_tungstenite::tungstenite::Message as ServerMessage;
  use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request as ServerRequest, Response,
  };
  use tokio_tungstenite::{WebSocketStream, accept_hdr_async};

  type ServerSocket = WebSocketStream<TcpStream>;

  /// The opening request a loopback server received: its request target and its `Authorization` header.
  #[derive(Clone, Debug, PartialEq)]
  struct OpeningRequest {
    target: String,
    authorization: Option<String>,
  }

  /// A loopback server that accepts one session and runs `script` on it. The endpoint has no query.
  struct LoopbackServer {
    endpoint: String,
    opening: Arc<StdMutex<Option<OpeningRequest>>>,
    task: JoinHandle<Vec<Value>>,
  }

  // `accept_hdr_async` fixes its callback error to `ErrorResponse`, an HTTP response object.
  #[allow(clippy::result_large_err)]
  async fn loopback_server<F, Out>(script: F) -> LoopbackServer
  where
    F: FnOnce(ServerSocket) -> Out + Send + 'static,
    Out: Future<Output = Vec<Value>> + Send + 'static,
  {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback server");
    let endpoint =
      format!("ws://{}/v1/realtime", listener.local_addr().expect("read the server address"));
    let opening = Arc::new(StdMutex::new(None));
    let recorded = Arc::clone(&opening);
    let task = tokio::spawn(async move {
      let (stream, _) = listener.accept().await.expect("accept the session");
      let socket = accept_hdr_async(stream, move |request: &ServerRequest, response: Response| {
        let authorization =
          request.headers().get("authorization").and_then(|value| value.to_str().ok());
        *recorded.lock().expect("record the opening request") = Some(OpeningRequest {
          target: request.uri().to_string(),
          authorization: authorization.map(str::to_string),
        });
        Ok::<Response, ErrorResponse>(response)
      })
      .await
      .expect("complete the WebSocket handshake");
      script(socket).await
    });
    LoopbackServer { endpoint, opening, task }
  }

  async fn send_event(socket: &mut ServerSocket, event: Value) {
    socket.send(ServerMessage::Text(event.to_string().into())).await.expect("send a server event");
  }

  async fn next_event(socket: &mut ServerSocket) -> Value {
    match socket.next().await.expect("the client sends a frame").expect("read a client frame") {
      ServerMessage::Text(text) => serde_json::from_str(&text).expect("client frames are JSON"),
      message => panic!("expected a text frame, got {message:?}"),
    }
  }

  fn pcm_samples(samples: usize) -> Vec<u8> {
    (0..samples).flat_map(|index| (((index % 100) as i16) * 100).to_le_bytes()).collect()
  }

  fn pacing() -> AudioPacerConfig {
    AudioPacerConfig { clock: Arc::new(EventLoopClock), bytes_per_second: AUDIO_BYTES_PER_SECOND }
  }

  /// The `openai_realtime` backend for the synthetic model and token, dialing the loopback server at `endpoint`.
  fn openai_backend(endpoint: &str) -> Backend {
    Backend::for_test(
      BackendKind::OpenAiRealtime,
      "synthetic-model",
      "synthetic-token",
      endpoint,
      Arc::new(EventLoopClock),
      AUDIO_BYTES_PER_SECOND,
    )
  }

  #[test]
  fn segments_join_into_one_normalized_transcript() {
    let segments = ["先看一下网关", "再改配置"].map(str::to_string);
    assert_eq!(join_segments(&segments), "先看一下网关再改配置");
    let segments = ["Hello", "", "world"].map(str::to_string);
    assert_eq!(join_segments(&segments), "Hello world");
    assert_eq!(join_segments(&[]), "");
  }

  #[test]
  fn events_name_their_type_and_their_error() {
    let completed = json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": "好" });
    assert_eq!(event_type(&completed), "conversation.item.input_audio_transcription.completed");
    assert_eq!(event_type(&json!({ "no": "type" })), "");
    assert_eq!(
      error_text(&json!({ "type": "error", "error": { "message": "bad" } })),
      r#"{"message":"bad"}"#
    );
    assert_eq!(error_text(&json!({ "type": "error" })), r#"{"type":"error"}"#);
  }

  #[test]
  fn configured_hints_reach_the_transcription_settings() {
    let vocabulary = ["Ada", "Babbage"].map(str::to_string);
    let languages = ["zh"].map(str::to_string);
    let hints = SessionHints::new(&vocabulary, &languages);
    assert_eq!(
      hints,
      SessionHints { prompt: Some("Ada, Babbage".to_string()), language: Some("zh") }
    );
    assert_eq!(
      session_update("synthetic-model", &hints)["session"]["input_audio_transcription"],
      json!({ "model": "synthetic-model", "language": "zh", "prompt": "Ada, Babbage" })
    );
  }

  #[test]
  fn unset_hints_are_absent_from_the_transcription_settings() {
    let none = SessionHints::new(&[], &[]);
    assert_eq!(
      session_update("synthetic-model", &none)["session"]["input_audio_transcription"],
      json!({ "model": "synthetic-model" })
    );
    // The field takes one code, so two configured languages leave it to the server's own detection.
    let two = ["zh", "en"].map(str::to_string);
    assert_eq!(SessionHints::new(&[], &two).language, None);
    // A code the catalog does not map sends no language, and the English code maps to itself.
    assert_eq!(SessionHints::new(&[], &["fr".to_string()]).language, None);
    assert_eq!(SessionHints::new(&[], &["en".to_string()]).language, Some("en"));
  }

  #[tokio::test]
  async fn pre_commit_completed_is_partial_and_post_commit_completed_finishes_the_turn() {
    let (early_completed_sent, wait_for_early_completed) = tokio::sync::oneshot::channel();
    let server = loopback_server(|mut socket| async move {
      send_event(&mut socket, json!({ "type": "session.created" })).await;
      let mut frames = vec![next_event(&mut socket).await];
      frames.push(next_event(&mut socket).await);
      send_event(
        &mut socket,
        json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": "先看一下网关" }),
      )
      .await;
      early_completed_sent.send(()).expect("tell the test the pre-commit completion is out");
      loop {
        let frame = next_event(&mut socket).await;
        let commit = frame["type"] == "input_audio_buffer.commit";
        frames.push(frame);
        if commit {
          break;
        }
      }
      send_event(
        &mut socket,
        json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": "再改配置" }),
      )
      .await;
      frames
    })
    .await;

    let audio = AudioQueue::new();
    assert!(audio.put(pcm_samples(6_000)).await);
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, mut cancelled) = watch::channel(false);
    let backend = openai_backend(&server.endpoint);
    let feeder_audio = Arc::clone(&audio);
    let vocabulary = ["Ada", "Babbage"].map(str::to_string);
    let languages = ["zh"].map(str::to_string);
    let session = tokio::spawn(async move {
      transcribe(&backend, audio, &mut cancelled, events, &vocabulary, &languages).await
    });
    wait_for_early_completed.await.expect("the server sends a completed event before commit");
    let mut transcript = Vec::new();
    let early = received.recv().await.expect("the pre-commit event reaches the session");
    transcript.push((early.kind, early.text.clone(), early.samples));
    early.acknowledged.send(()).expect("the session waits for each event");
    assert!(feeder_audio.put(pcm_samples(6_000)).await);
    assert!(feeder_audio.put(pcm_samples(4_000)).await);
    feeder_audio.end(None).await;

    while let Some(event) = received.recv().await {
      transcript.push((event.kind, event.text.clone(), event.samples));
      event.acknowledged.send(()).expect("the session waits for each event");
    }
    session.await.expect("the session task completes").expect("the session succeeds");
    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[0].0, TranscriptKind::Partial);
    assert_eq!(transcript[0].1, "先看一下网关");
    assert!(transcript[0].2.is_some());
    assert_eq!(transcript[1], (TranscriptKind::Final, "先看一下网关再改配置".to_string(), None));

    assert_eq!(
      *server.opening.lock().expect("read the opening request"),
      Some(OpeningRequest {
        target: "/v1/realtime?model=synthetic-model".to_string(),
        authorization: Some("Bearer synthetic-token".to_string()),
      })
    );
    let frames = server.task.await.expect("the server completes");
    assert_eq!(
      frames[0],
      json!({
        "type": "session.update",
        "session": {
          "input_audio_format": "pcm16",
          "input_audio_transcription": {
            "model": "synthetic-model",
            "language": "zh",
            "prompt": "Ada, Babbage"
          },
          "turn_detection": { "type": "server_vad" }
        }
      })
    );
    assert_eq!(
      frames.last().expect("the server saw frames"),
      &json!({ "type": "input_audio_buffer.commit" })
    );
    let appended: usize = frames[1..frames.len() - 1]
      .iter()
      .map(|frame| {
        assert_eq!(frame["type"], "input_audio_buffer.append");
        let pcm = base64::engine::general_purpose::STANDARD
          .decode(frame["audio"].as_str().expect("an append carries base64 audio"))
          .expect("the audio is base64");
        pcm.len() / 2
      })
      .sum();
    assert_eq!(appended, 24_000, "16000 input samples leave as 24000 samples at 24 kHz");
  }

  /// Run a session whose server completes one segment before the commit and, when `late_segment` is set, one more 1 s
  /// after it. Returns the events after the preview and the time from the end of the recording to its last event.
  /// The wait after the commit runs on paused time.
  async fn finish_after_one_segment(
    late_segment: Option<&'static str>,
  ) -> (Vec<(TranscriptKind, String)>, Duration) {
    let (commit_seen, wait_for_commit) = tokio::sync::oneshot::channel();
    let (send_late, wait_to_send_late) = tokio::sync::oneshot::channel();
    let server = loopback_server(move |mut socket| async move {
      send_event(&mut socket, json!({ "type": "session.created" })).await;
      let _update = next_event(&mut socket).await;
      let _append = next_event(&mut socket).await;
      send_event(
        &mut socket,
        json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": "先看一下网关" }),
      )
      .await;
      while next_event(&mut socket).await["type"] != "input_audio_buffer.commit" {}
      commit_seen.send(()).expect("tell the test the commit arrived");
      if let Some(text) = late_segment {
        wait_to_send_late.await.expect("the test releases the late segment");
        send_event(
          &mut socket,
          json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": text }),
        )
        .await;
      }
      while socket.next().await.is_some() {}
      Vec::new()
    })
    .await;
    let audio = AudioQueue::new();
    assert!(audio.put(pcm_samples(6_000)).await);
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, mut cancelled) = watch::channel(false);
    let backend = openai_backend(&server.endpoint);
    let session_audio = Arc::clone(&audio);
    let session = tokio::spawn(async move {
      transcribe(&backend, session_audio, &mut cancelled, events, &[], &[]).await
    });
    let preview = received.recv().await.expect("the segment reaches the preview");
    // A speaker who pauses before stopping: the wait must count from the commit, not from the segment.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();

    let started = Instant::now();
    audio.end(None).await;
    wait_for_commit.await.expect("the server receives the commit");
    tokio::time::sleep(Duration::from_millis(5)).await;
    tokio::time::pause();
    // The relay may still be writing the preview when the audio sender commits.
    if late_segment.is_none() {
      tokio::time::advance(Duration::from_millis(700)).await;
    }
    preview.acknowledged.send(()).expect("the session waits for each event");
    if late_segment.is_some() {
      tokio::time::advance(Duration::from_secs(1)).await;
      send_late.send(()).expect("the server waits to send the late segment");
    }
    let mut finals = Vec::new();
    let mut elapsed = Duration::ZERO;
    while let Some(event) = received.recv().await {
      elapsed = started.elapsed();
      finals.push((event.kind, event.text.clone()));
      event.acknowledged.send(()).expect("the session waits for each event");
    }
    session.await.expect("the session task completes").expect("the session succeeds");
    server.task.abort();
    (finals, elapsed)
  }

  #[tokio::test]
  async fn silence_after_the_commit_ends_the_turn_with_the_segments_it_has() {
    let (finals, elapsed) = finish_after_one_segment(None).await;
    assert_eq!(finals, [(TranscriptKind::Final, "先看一下网关".to_string())]);
    assert!(elapsed >= TRAILING_SEGMENT_TIMEOUT, "ended after only {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "ended only after {elapsed:?}");
  }

  #[tokio::test]
  async fn a_segment_one_second_after_the_commit_joins_the_final() {
    let (finals, _elapsed) = finish_after_one_segment(Some("再改配置")).await;
    assert_eq!(finals, [(TranscriptKind::Final, "先看一下网关再改配置".to_string())]);
  }

  #[tokio::test]
  async fn timeout_after_commit_reports_the_last_observed_event_names() {
    let (events_delivered, wait_for_events_delivered) = tokio::sync::oneshot::channel();
    let server = loopback_server(|mut socket| async move {
      send_event(&mut socket, json!({ "type": "session.created" })).await;
      let _update = next_event(&mut socket).await;
      loop {
        if next_event(&mut socket).await["type"] == "input_audio_buffer.commit" {
          break;
        }
      }
      socket
        .feed(ServerMessage::Text(
          json!({ "type": "input_audio_buffer.committed" }).to_string().into(),
        ))
        .await
        .expect("queue committed");
      socket
        .feed(ServerMessage::Text(json!({ "type": "rate_limits.updated" }).to_string().into()))
        .await
        .expect("queue rate_limits.updated");
      socket.feed(ServerMessage::Ping(vec![1].into())).await.expect("queue ping");
      socket.flush().await.expect("flush post-commit events");
      while let Some(Ok(frame)) = socket.next().await {
        if matches!(frame, ServerMessage::Pong(_)) {
          let _ = events_delivered.send(());
          break;
        }
      }
      while socket.next().await.is_some() {}
      Vec::new()
    })
    .await;
    let audio = AudioQueue::new();
    assert!(audio.put(pcm_samples(1_600)).await);
    audio.end(None).await;
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, cancelled) = watch::channel(false);
    let connected = ws_client::connect_with_headers(
      &format!("{}?model=synthetic-model", server.endpoint),
      &[("Authorization", "Bearer synthetic-token")],
      &Options {
        open_timeout: Some(OPEN_TIMEOUT),
        close_timeout: Some(WS_CLIENT_CLOSE_TIMEOUT),
        max_size: None,
        ping_interval: None,
        ping_timeout: None,
      },
      &Settings::from_env(),
    )
    .await
    .expect("connect to the loopback server");
    let config = SessionConfig {
      model: "synthetic-model".to_string(),
      hints: SessionHints::new(&[], &[]),
      pacing: pacing(),
      end_timeout: Duration::from_millis(200),
    };
    let session = tokio::spawn(async move {
      let mut cancelled = cancelled;
      run_connected(connected.0, connected.1, audio, &mut cancelled, events, config).await
    });
    tokio::time::timeout(Duration::from_secs(3), wait_for_events_delivered)
      .await
      .expect("server delivers post-commit events")
      .expect("server signals event delivery");
    tokio::time::sleep(Duration::from_millis(5)).await;
    tokio::time::pause();
    let error = tokio::time::timeout(Duration::from_secs(3), session)
      .await
      .expect("timeout_after_commit finishes")
      .expect("session task completes")
      .expect_err("a session without completed transcription after commit must fail");
    let TranscriptionError::Failure(message) = error else {
      panic!("a missing end signal is a failure, got {error}");
    };
    assert!(
      message.starts_with(
        "no conversation.item.input_audio_transcription.completed within 200ms after the commit"
      ),
      "{message}"
    );
    assert!(message.contains("input_audio_buffer.committed"), "{message}");
    assert!(message.contains("rate_limits.updated"), "{message}");
    server.task.abort();
  }

  #[tokio::test]
  async fn an_error_before_session_created_rejects_the_session() {
    let server = loopback_server(|mut socket| async move {
      send_event(
        &mut socket,
        json!({ "type": "error", "error": { "message": "synthetic refusal" } }),
      )
      .await;
      Vec::new()
    })
    .await;
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, mut cancelled) = watch::channel(false);
    let backend = openai_backend(&server.endpoint);
    let error = transcribe(&backend, AudioQueue::new(), &mut cancelled, events, &[], &[])
      .await
      .expect_err("an error before session.created rejects the session");
    assert!(
      matches!(&error, TranscriptionError::Rejected(message) if message.contains("synthetic refusal")),
      "{error}"
    );
    server.task.await.expect("the server completes");
  }

  #[tokio::test]
  async fn cancellation_waits_for_the_one_second_close_timeout() {
    let (ready, wait_until_open) = tokio::sync::oneshot::channel();
    let server = loopback_server(|mut socket| async move {
      send_event(&mut socket, json!({ "type": "session.created" })).await;
      let _update = next_event(&mut socket).await;
      ready.send(()).expect("tell the test the session is open");
      std::future::pending::<()>().await;
      Vec::new()
    })
    .await;
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    let audio = AudioQueue::new();
    assert!(audio.put(pcm_samples(1_600)).await);
    let (cancel, cancelled) = watch::channel(false);
    let backend = openai_backend(&server.endpoint);
    let session = tokio::spawn(async move {
      let mut cancelled = cancelled;
      transcribe(&backend, audio, &mut cancelled, events, &[], &[]).await
    });
    tokio::time::timeout(Duration::from_secs(3), wait_until_open)
      .await
      .expect("the session opens")
      .expect("the server reports open");
    tokio::time::pause();
    let started = Instant::now();
    cancel.send_replace(true);
    tokio::time::timeout(Duration::from_secs(3), session)
      .await
      .expect("cancellation finishes")
      .expect("the session task completes")
      .expect("a cancelled session returns cleanly");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(800), "close wait was only {elapsed:?}");
    assert!(
      elapsed < Duration::from_secs(2),
      "close wait exceeded its one-second limit: {elapsed:?}"
    );
    server.task.abort();
  }
}
