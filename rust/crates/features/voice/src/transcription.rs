use std::fmt;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use charliebot_compat::ws_client::{self, Message, Options, Sender, WEBSOCKETS_16_DEFAULTS};
use charliebot_compat::ws_client::{CloseFrame, Settings};
use charliebot_core::credentials::{Credentials, REDACTED};
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_core::str_methods;
use charliebot_core::text_repr::{self, DEFAULT_JSON};
use charliebot_services::service_task::cancel_and_wait;
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::Serializer;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::audio::{AudioQueue, SAMPLE_RATE};
use crate::openai_realtime;

pub(crate) const WS_CLIENT_CLOSE_TIMEOUT: Duration = Duration::from_millis(1_000);
const GEMINI_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const AUDIO_LEAD_CAP_SECONDS: f64 = 4.0;
pub(crate) const AUDIO_BYTES_PER_SECOND: f64 = SAMPLE_RATE as f64 * 2.0;

#[derive(Debug)]
pub(crate) enum TranscriptionError {
  Rejected(String),
  Failure(String),
}

impl Display for TranscriptionError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    match self {
      TranscriptionError::Rejected(message) | TranscriptionError::Failure(message) => formatter.write_str(message),
    }
  }
}

impl std::error::Error for TranscriptionError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TranscriptKind {
  Partial,
  Final,
}

pub(crate) struct TranscriptEvent {
  pub(crate) kind: TranscriptKind,
  pub(crate) text: String,
  pub(crate) samples: Option<usize>,
  pub(crate) acknowledged: oneshot::Sender<()>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackendKind {
  Gemini,
  Muse,
  OpenAiRealtime,
}

/// One transcription protocol the feature speaks, with its capability bits.
///
/// The catalog holds protocol kinds only. A `voice.backends.<id>` entry names a kind by its id and supplies the
/// label, model, endpoint and credential, so no model, endpoint or credential name is written in code.
#[derive(Debug)]
pub(crate) struct BackendSpec {
  /// The kind's name: the `voice.backends` key that selects it.
  pub(crate) id: &'static str,
  pub(crate) live_partials: bool,
  kind: BackendKind,
}

pub(crate) const BACKENDS: &[BackendSpec] = &[
  BackendSpec { id: "gemini", live_partials: true, kind: BackendKind::Gemini },
  BackendSpec { id: "muse", live_partials: true, kind: BackendKind::Muse },
  BackendSpec { id: "openai_realtime", live_partials: true, kind: BackendKind::OpenAiRealtime },
];

/// The protocol a `voice.backends` key names, or `None` when no protocol has that name.
pub(crate) fn protocol_spec(id: &str) -> Option<&'static BackendSpec> {
  BACKENDS.iter().find(|spec| spec.id == id)
}

/// The protocol names in catalog order, as the refusal messages list them.
pub(crate) fn known_ids() -> String {
  BACKENDS.iter().map(|spec| spec.id).collect::<Vec<_>>().join(", ")
}

/// A credentials.yaml value a backend reads, written `section.field` in the config.
#[derive(Clone, Debug)]
pub(crate) struct CredentialRef {
  pub(crate) section: String,
  pub(crate) field: String,
}

impl CredentialRef {
  /// The reference a config value names, or `None` when the value is not `section.field`.
  pub(crate) fn parse(text: &str) -> Option<Self> {
    let (section, field) = text.split_once('.')?;
    (!section.is_empty() && !field.is_empty()).then(|| Self { section: section.to_string(), field: field.to_string() })
  }
}

impl Serialize for CredentialRef {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("{}.{}", self.section, self.field))
  }
}

/// One complete `voice.backends.<id>` entry: the protocol its id names and every value the config gives it.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct BackendEntry {
  /// The name the chat page's voice menu shows for this backend.
  pub(crate) label: String,
  /// The protocol the entry's id names. The id selects it when the entry is parsed; no config key holds it.
  #[serde(skip)]
  pub(crate) protocol: &'static BackendSpec,
  /// The model id the session asks the service for: `setup.model` for Gemini, `model` in the handshake for Muse, and
  /// the `?model=` query for openai_realtime.
  pub(crate) model: String,
  /// The websocket URL the session connects to. Gemini gets `?key=<token>` appended to it. Muse gets the URL as
  /// written and receives the token in its handshake. openai_realtime gets `?model=<model>` appended and the token
  /// in its `Authorization` header.
  pub(crate) endpoint: String,
  /// The `section.field` in `credentials.yaml` that holds the token the session sends. While that value is unset, the
  /// voice menu lists the backend as unavailable with the reason `needs section.field`.
  pub(crate) credential: CredentialRef,
}

/// The message for a credential that is unset, as the config surface names it.
fn needed_credential(credential: &CredentialRef) -> String {
  format!("needs {}.{}", credential.section, credential.field)
}

/// The refusal for a credential that is unset when a session starts.
pub(crate) fn missing_credential(credential: &CredentialRef) -> String {
  format!("{}.{} is not set in credentials.yaml", credential.section, credential.field)
}

/// The credential's value when it is set: a numeric zero or boolean false counts as unset.
fn credential_token(credentials: &Credentials, credential: &CredentialRef) -> Option<String> {
  credentials
    .get(&credential.section, &credential.field)
    .filter(|value| value.is_truthy())
    .map(|value| value.value_str())
}

/// Why an entry cannot run yet, or `None` when its credential is set.
pub(crate) fn unavailable_reason(entry: &BackendEntry, credentials: &Credentials) -> Option<String> {
  credential_token(credentials, &entry.credential).is_none().then(|| needed_credential(&entry.credential))
}

/// One transcript language the feature offers.
///
/// The catalog below is the one home for a language's config code and its name in each backend's protocol.
/// Both setups read it.
struct LanguageSpec {
  code: &'static str,
  gemini_code: &'static str,
  muse_bias: &'static str,
}

const LANGUAGES: &[LanguageSpec] = &[
  LanguageSpec { code: "zh", gemini_code: "cmn-Hans-CN", muse_bias: "Mandarin Chinese" },
  LanguageSpec { code: "en", gemini_code: "en-US", muse_bias: "English" },
];

/// The catalog entry for a config language code, or `None` when the feature does not map it.
fn language_spec(code: &str) -> Option<&'static LanguageSpec> {
  LANGUAGES.iter().find(|spec| spec.code == code)
}

#[cfg(test)]
fn spec_of(kind: BackendKind) -> &'static BackendSpec {
  BACKENDS.iter().find(|spec| spec.kind == kind).expect("the catalog holds every backend kind")
}

pub(crate) struct Backend {
  spec: &'static BackendSpec,
  pub(crate) model: String,
  pub(crate) endpoint: String,
  pub(crate) credential: CredentialRef,
  pub(crate) token: Option<String>,
  pub(crate) clock: Arc<dyn Clock>,
  #[cfg(test)]
  muse_audio_bytes_per_second: f64,
}

impl Backend {
  pub(crate) fn build(entry: &BackendEntry, credentials: &Credentials) -> Self {
    Self {
      spec: entry.protocol,
      model: entry.model.clone(),
      endpoint: entry.endpoint.clone(),
      credential: entry.credential.clone(),
      token: credential_token(credentials, &entry.credential),
      clock: Arc::new(EventLoopClock),
      #[cfg(test)]
      muse_audio_bytes_per_second: AUDIO_BYTES_PER_SECOND,
    }
  }

  #[cfg(test)]
  pub(crate) fn gemini_for_test(token: &str, endpoint_url: &str) -> Self {
    Self::for_test(
      BackendKind::Gemini,
      "models/gemini-3.5-transcribe-live",
      token,
      endpoint_url,
      Arc::new(EventLoopClock),
      AUDIO_BYTES_PER_SECOND,
    )
  }

  #[cfg(test)]
  fn muse_for_test(token: &str, endpoint_url: &str, clock: Arc<dyn Clock>, audio_bytes_per_second: f64) -> Self {
    Self::for_test(BackendKind::Muse, "muse-voice-transcribe-1.0", token, endpoint_url, clock, audio_bytes_per_second)
  }

  #[cfg(test)]
  pub(crate) fn for_test(
    kind: BackendKind,
    model: &str,
    token: &str,
    endpoint_url: &str,
    clock: Arc<dyn Clock>,
    muse_audio_bytes_per_second: f64,
  ) -> Self {
    Self {
      spec: spec_of(kind),
      model: model.to_string(),
      endpoint: endpoint_url.to_string(),
      credential: CredentialRef { section: "synthetic".to_string(), field: "api_key".to_string() },
      token: Some(token.to_string()),
      clock,
      muse_audio_bytes_per_second,
    }
  }

  pub(crate) fn id(&self) -> &'static str {
    self.spec.id
  }

  pub(crate) fn unavailable_reason(&self) -> Option<String> {
    self.token.is_none().then(|| needed_credential(&self.credential))
  }

  #[cfg(test)]
  fn muse_audio_bytes_per_second(&self) -> f64 {
    self.muse_audio_bytes_per_second
  }

  #[cfg(not(test))]
  fn muse_audio_bytes_per_second(&self) -> f64 {
    AUDIO_BYTES_PER_SECOND
  }

  pub(crate) async fn transcribe(
    &self,
    audio: Arc<AudioQueue>,
    mut cancelled: watch::Receiver<bool>,
    events: UnboundedSender<TranscriptEvent>,
    vocabulary: Vec<String>,
    languages: Vec<String>,
  ) -> Result<(), TranscriptionError> {
    match self.spec.kind {
      BackendKind::Gemini => {
        let token =
          self.token.as_deref().ok_or_else(|| TranscriptionError::Rejected(missing_credential(&self.credential)))?;
        let url = format!("{}?key={token}", self.endpoint);
        let options = Options {
          open_timeout: Some(GEMINI_OPEN_TIMEOUT),
          close_timeout: Some(WS_CLIENT_CLOSE_TIMEOUT),
          max_size: None,
          ping_interval: WEBSOCKETS_16_DEFAULTS.ping_interval,
          ping_timeout: WEBSOCKETS_16_DEFAULTS.ping_timeout,
        };
        let settings = Settings::from_env();
        let connected = tokio::select! {
          result = ws_client::connect(&url, &options, &settings) => result,
          _ = wait_cancelled(&mut cancelled) => return Ok(()),
        };
        let (sender, receiver) =
          connected.map_err(|error| TranscriptionError::Failure(error.to_string().replace(token, REDACTED)))?;
        run_gemini(
          sender,
          receiver,
          audio,
          &mut cancelled,
          events,
          GeminiSessionConfig {
            model: self.model.clone(),
            vocabulary,
            languages,
            pacing: AudioPacerConfig { clock: Arc::clone(&self.clock), bytes_per_second: AUDIO_BYTES_PER_SECOND },
          },
        )
        .await
      }
      BackendKind::Muse => {
        let token =
          self.token.as_deref().ok_or_else(|| TranscriptionError::Rejected(missing_credential(&self.credential)))?;
        let options = Options {
          open_timeout: WEBSOCKETS_16_DEFAULTS.open_timeout,
          close_timeout: Some(WS_CLIENT_CLOSE_TIMEOUT),
          max_size: WEBSOCKETS_16_DEFAULTS.max_size,
          ping_interval: WEBSOCKETS_16_DEFAULTS.ping_interval,
          ping_timeout: WEBSOCKETS_16_DEFAULTS.ping_timeout,
        };
        let settings = Settings::from_env();
        let connected = tokio::select! {
          result = ws_client::connect(&self.endpoint, &options, &settings) => result,
          _ = wait_cancelled(&mut cancelled) => return Ok(()),
        };
        let (sender, receiver) = connected.map_err(|error| TranscriptionError::Failure(error.to_string()))?;
        run_muse(
          sender,
          receiver,
          &mut cancelled,
          MuseSession {
            token: token.to_string(),
            model: self.model.clone(),
            audio,
            events,
            vocabulary,
            languages,
            clock: Arc::clone(&self.clock),
            audio_bytes_per_second: self.muse_audio_bytes_per_second(),
          },
        )
        .await
      }
      BackendKind::OpenAiRealtime => openai_realtime::transcribe(self, audio, &mut cancelled, events).await,
    }
  }
}

pub(crate) trait Clock: Send + Sync {
  fn monotonic(&self) -> f64;
  fn sleep<'a>(&'a self, seconds: f64) -> BoxFuture<'a, ()>;
}

pub(crate) struct EventLoopClock;

impl Clock for EventLoopClock {
  fn monotonic(&self) -> f64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
  }

  fn sleep<'a>(&'a self, seconds: f64) -> BoxFuture<'a, ()> {
    Box::pin(tokio::time::sleep(Duration::from_secs_f64(seconds)))
  }
}

async fn run_gemini(
  sender: Sender,
  receiver: ws_client::Receiver,
  audio: Arc<AudioQueue>,
  cancelled: &mut watch::Receiver<bool>,
  events: UnboundedSender<TranscriptEvent>,
  config: GeminiSessionConfig,
) -> Result<(), TranscriptionError> {
  let sender = Arc::new(sender);
  let socket = Arc::new(WebSocketVoiceSocket { sender: Arc::clone(&sender), receiver: AsyncMutex::new(receiver) });
  let result = run_gemini_session(socket, audio, cancelled, events, config).await;
  close_sender(&sender, result).await
}

async fn run_gemini_session<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  audio: Arc<AudioQueue>,
  cancelled: &mut watch::Receiver<bool>,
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

  let sender_task =
    tokio::spawn(gemini_send_audio(Arc::clone(&socket), Arc::clone(&audio), cancelled.clone(), config.pacing));
  let mut sender_task = Some(sender_task);
  let result = loop {
    tokio::select! {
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
          if !emit(&events, TranscriptKind::Partial, normalize_transcript(text.to_string()), Some(audio.sent_samples())).await {
            break Ok(());
          }
          continue;
        }
        if let Some(text) = content.get("inputTranscription").and_then(|value| value.get("text")).and_then(Value::as_str) {
          if !emit(&events, TranscriptKind::Final, normalize_transcript(text.to_string()), None).await {
            break Ok(());
          }
          if let Some(task) = sender_task.take() {
            abort_sender_task(task).await?;
          }
          break Ok(());
        }
      }
      result = async { sender_task.as_mut().expect("sender task is present").await }, if sender_task.is_some() => {
        sender_task = None;
        match result {
          Ok(Ok(())) => {}
          Ok(Err(error)) => break Err(TranscriptionError::Failure(error)),
          Err(error) if error.is_cancelled() => {}
          Err(error) => break Err(TranscriptionError::Failure(error.to_string())),
        }
      }
      _ = wait_cancelled(cancelled) => {
        if let Some(task) = sender_task.take() {
          abort_sender_task(task).await?;
        }
        break Ok(());
      }
    }
  };
  if let Some(task) = sender_task {
    abort_sender_task(task).await?;
  }
  result
}

async fn gemini_send_audio<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  audio: Arc<AudioQueue>,
  mut cancelled: watch::Receiver<bool>,
  pacing: AudioPacerConfig,
) -> Result<(), String> {
  send_json(socket.as_ref(), json!({ "realtimeInput": { "activityStart": {} } })).await?;
  let mut pacer = AudioPacer::new(audio, pacing);
  while let Some(chunk) = pacer.next_audio(&mut cancelled).await {
    let chunk_bytes = chunk.len();
    let frame = json!({
      "realtimeInput": {
        "audio": {
          "data": base64::engine::general_purpose::STANDARD.encode(chunk),
          "mimeType": format!("audio/pcm;rate={SAMPLE_RATE}")
        }
      }
    });
    send_json(socket.as_ref(), frame).await?;
    pacer.mark_sent(chunk_bytes);
  }
  if !*cancelled.borrow() {
    send_json(socket.as_ref(), json!({ "realtimeInput": { "activityEnd": {} } })).await?;
  }
  Ok(())
}

fn gemini_setup(model: &str, vocabulary: &[String], languages: &[String]) -> Value {
  let language_codes: Vec<&str> =
    languages.iter().filter_map(|code| language_spec(code).map(|spec| spec.gemini_code)).collect();
  json!({
    "setup": {
      "model": model,
      "generationConfig": { "responseModalities": ["TEXT"] },
      "inputAudioTranscription": {
        "languageCodes": language_codes,
        "customVocabulary": vocabulary,
        "mode": "VERBATIM"
      },
      "realtimeInputConfig": {
        "automaticActivityDetection": { "disabled": true }
      }
    }
  })
}

struct MuseSession {
  token: String,
  model: String,
  audio: Arc<AudioQueue>,
  events: UnboundedSender<TranscriptEvent>,
  vocabulary: Vec<String>,
  languages: Vec<String>,
  clock: Arc<dyn Clock>,
  audio_bytes_per_second: f64,
}

async fn run_muse(
  sender: Sender,
  receiver: ws_client::Receiver,
  cancelled: &mut watch::Receiver<bool>,
  session: MuseSession,
) -> Result<(), TranscriptionError> {
  let sender = Arc::new(sender);
  let socket = Arc::new(WebSocketVoiceSocket { sender: Arc::clone(&sender), receiver: AsyncMutex::new(receiver) });
  let result = run_muse_session(socket, cancelled, session).await;
  close_sender(&sender, result).await
}

trait VoiceSocket: Send + Sync {
  fn send(&self, message: Message) -> BoxFuture<'_, Result<(), String>>;
  fn recv(&self) -> BoxFuture<'_, Option<Result<Message, ws_client::Error>>>;
}

struct WebSocketVoiceSocket {
  sender: Arc<Sender>,
  receiver: AsyncMutex<ws_client::Receiver>,
}

impl VoiceSocket for WebSocketVoiceSocket {
  fn send(&self, message: Message) -> BoxFuture<'_, Result<(), String>> {
    Box::pin(async move { self.sender.send(message).await.map_err(|error| error.to_string()) })
  }

  fn recv(&self) -> BoxFuture<'_, Option<Result<Message, ws_client::Error>>> {
    Box::pin(async move { self.receiver.lock().await.recv().await })
  }
}

async fn run_muse_session<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  cancelled: &mut watch::Receiver<bool>,
  session: MuseSession,
) -> Result<(), TranscriptionError> {
  let handshake = muse_handshake(&session.token, &session.model, &session.vocabulary, &session.languages);
  let handshake_send = tokio::select! {
    result = socket.send(Message::Text(dumps_default(&handshake))) => result,
    _ = wait_cancelled(cancelled) => return Ok(()),
  };
  handshake_send.map_err(|error| TranscriptionError::Failure(error.to_string()))?;
  let raw_handshake = tokio::select! {
    result = socket.recv() => result,
    _ = wait_cancelled(cancelled) => return Ok(()),
  };
  let handshake_message = receive_result(raw_handshake).map_err(|error| match error {
    TranscriptionError::Failure(message) => {
      TranscriptionError::Rejected(format!("handshake reply is not JSON: {message}"))
    }
    rejected => rejected,
  })?;
  let Some(raw) = handshake_message else {
    return Err(TranscriptionError::Rejected("handshake reply is not JSON: connection closed".to_string()));
  };
  let raw = message_text(raw).map_err(|error| match error {
    TranscriptionError::Failure(message) => {
      TranscriptionError::Rejected(format!("handshake reply is not JSON: {message}"))
    }
    rejected => rejected,
  })?;
  let reply: Value =
    parse_json(&raw).map_err(|error| TranscriptionError::Rejected(format!("handshake reply is not JSON: {error}")))?;
  if reply.get("type").and_then(Value::as_str) == Some("error") || reply.get("error").is_some() {
    let message = match reply.get("message") {
      Some(Value::String(message)) => message.clone(),
      Some(value) => text_repr::value_repr(value),
      None => text_repr::value_repr(&reply),
    };
    return Err(TranscriptionError::Rejected(format!("handshake rejected: {message}")));
  }

  let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<Result<Value, TranscriptionError>>();
  let reader = tokio::spawn(muse_read_events(Arc::clone(&socket), inbound_tx));
  let sent_audio = Arc::clone(&session.audio);
  let sender_task = tokio::spawn(muse_send_audio(
    Arc::clone(&socket),
    Arc::clone(&session.audio),
    cancelled.clone(),
    session.clock,
    session.audio_bytes_per_second,
  ));
  let mut reader = Some(reader);
  let mut sender_task = Some(sender_task);
  let mut pending_final: Option<String> = None;
  let result = loop {
    tokio::select! {
      incoming = inbound_rx.recv() => {
        match incoming {
          Some(Ok(message)) => match message.get("type").and_then(Value::as_str) {
            Some("transcript") if message.get("final").and_then(Value::as_bool) == Some(true) => {
              pending_final = Some(message.get("text").and_then(Value::as_str).unwrap_or("").to_string());
            }
            Some("transcript") => {
              let text = message.get("text").and_then(Value::as_str).unwrap_or("").to_string();
              if !emit(&session.events, TranscriptKind::Partial, text, Some(sent_audio.sent_samples())).await {
                break Ok(());
              }
            }
            Some("speechComplete") => {
              let text = message.get("transcript").and_then(Value::as_str).filter(|text| !text.is_empty())
                .or(pending_final.as_deref()).unwrap_or("").to_string();
              if !emit(&session.events, TranscriptKind::Final, text, None).await {
                break Ok(());
              }
              break Ok(());
            }
            _ => {}
          },
          Some(Err(error)) => break Err(error),
          None => {
            if let Some(text) = pending_final.take() {
              if !emit(&session.events, TranscriptKind::Final, text, None).await {
                break Ok(());
              }
              break Ok(());
            }
            break Err(TranscriptionError::Failure("stream closed without a final transcript".to_string()));
          }
        }
      }
      result = async { sender_task.as_mut().expect("sender task is present").await }, if sender_task.is_some() => {
        sender_task = None;
        match result {
          Ok(Ok(())) => {}
          Ok(Err(error)) => break Err(TranscriptionError::Failure(error)),
          Err(error) if error.is_cancelled() => {}
          Err(error) => break Err(TranscriptionError::Failure(error.to_string())),
        }
      }
      _ = wait_cancelled(cancelled) => break Ok(()),
    }
  };
  if let Some(task) = sender_task {
    abort_sender_task(task).await?;
  }
  if let Some(task) = reader.take() {
    cancel_and_wait(task).await.map_err(|error| TranscriptionError::Failure(error.to_string()))?;
  }
  result
}

async fn muse_read_events<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  events: UnboundedSender<Result<Value, TranscriptionError>>,
) {
  while let Some(message) = socket.recv().await {
    match message {
      Ok(Message::Text(raw)) => {
        let parsed = parse_json(&raw).map_err(TranscriptionError::Failure);
        if events.send(parsed).is_err() {
          return;
        }
      }
      Ok(Message::Binary(raw)) => {
        let parsed = String::from_utf8(raw)
          .map_err(|error| TranscriptionError::Failure(error.to_string()))
          .and_then(|raw| parse_json(&raw).map_err(TranscriptionError::Failure));
        if events.send(parsed).is_err() {
          return;
        }
      }
      Ok(Message::Close(frame)) => {
        let result = close_error(frame.as_ref());
        if let Some(error) = result {
          let _ = events.send(Err(error));
        }
        return;
      }
      Err(error) => {
        let result = match &error {
          ws_client::Error::ConnectionClosed { received, .. } => close_error(received.as_ref()),
          _ => Some(TranscriptionError::Failure(error.to_string())),
        };
        if let Some(error) = result {
          let _ = events.send(Err(error));
        }
        return;
      }
    }
  }
}

async fn muse_send_audio<S: VoiceSocket + 'static>(
  socket: Arc<S>,
  audio: Arc<AudioQueue>,
  mut cancelled: watch::Receiver<bool>,
  clock: Arc<dyn Clock>,
  audio_bytes_per_second: f64,
) -> Result<(), String> {
  let mut pacer = AudioPacer::new(audio, AudioPacerConfig { clock, bytes_per_second: audio_bytes_per_second });
  while let Some(chunk) = pacer.next_audio(&mut cancelled).await {
    let chunk_bytes = chunk.len();
    socket.send(Message::Binary(chunk)).await?;
    pacer.mark_sent(chunk_bytes);
  }
  if !*cancelled.borrow() {
    send_json(socket.as_ref(), json!({ "type": "endStream" })).await?;
  }
  Ok(())
}

fn muse_handshake(token: &str, model: &str, vocabulary: &[String], languages: &[String]) -> Value {
  let mut handshake = json!({
    "mode": "PUSH_TO_TALK",
    "authorization": { "accessToken": token },
    "audioEncoding": "PCM_16KHZ",
    "model": model,
    "partialMode": "CUMULATIVE",
    "emitAudioProgress": false
  });
  if !vocabulary.is_empty() {
    handshake["keywords"] = json!(vocabulary);
  }
  let language_bias: Vec<&str> =
    languages.iter().filter_map(|language| language_spec(language).map(|spec| spec.muse_bias)).collect();
  if !language_bias.is_empty() {
    handshake["languageBias"] = json!(language_bias);
  }
  handshake
}

async fn send_json<S: VoiceSocket>(socket: &S, value: Value) -> Result<(), String> {
  socket.send(Message::Text(dumps_default(&value))).await
}

fn dumps_default(value: &Value) -> String {
  text_repr::json_dumps(value, &DEFAULT_JSON)
}

pub(crate) fn parse_json(raw: &str) -> Result<Value, String> {
  serde_json::from_str(raw).map_err(|error| error.to_string())
}

pub(crate) fn message_text(message: Message) -> Result<String, TranscriptionError> {
  match message {
    Message::Text(text) => Ok(text),
    Message::Binary(bytes) => String::from_utf8(bytes).map_err(|error| TranscriptionError::Failure(error.to_string())),
    Message::Close(frame) => Err(
      close_error(frame.as_ref())
        .unwrap_or_else(|| TranscriptionError::Failure("connection closed before a final transcription".to_string())),
    ),
  }
}

pub(crate) fn receive_result(
  incoming: Option<Result<Message, ws_client::Error>>,
) -> Result<Option<Message>, TranscriptionError> {
  match incoming {
    Some(Ok(Message::Close(frame))) => match close_error(frame.as_ref()) {
      Some(error) => Err(error),
      None => Ok(None),
    },
    Some(Ok(message)) => Ok(Some(message)),
    Some(Err(ws_client::Error::ConnectionClosed { received, .. })) => match close_error(received.as_ref()) {
      Some(error) => Err(error),
      None => Ok(None),
    },
    Some(Err(error)) => Err(TranscriptionError::Failure(error.to_string())),
    None => Ok(None),
  }
}

fn close_error(frame: Option<&CloseFrame>) -> Option<TranscriptionError> {
  match frame {
    Some(frame) if matches!(frame.code, 1000 | 1001 | 1005) => None,
    Some(frame) => {
      Some(TranscriptionError::Failure(format!("connection closed mid-stream (code {}: {})", frame.code, frame.reason)))
    }
    None => Some(TranscriptionError::Failure("connection closed mid-stream (code None: )".to_string())),
  }
}

pub(crate) async fn emit(
  events: &UnboundedSender<TranscriptEvent>,
  kind: TranscriptKind,
  text: String,
  samples: Option<usize>,
) -> bool {
  let (acknowledged, wait) = oneshot::channel();
  if events.send(TranscriptEvent { kind, text, samples, acknowledged }).is_err() {
    return false;
  }
  wait.await.is_ok()
}

async fn audio_or_cancel(audio: &AudioQueue, cancelled: &mut watch::Receiver<bool>) -> Option<Vec<u8>> {
  if *cancelled.borrow() {
    return None;
  }
  tokio::select! {
    frame = audio.next_audio() => frame,
    _ = wait_cancelled(cancelled) => None,
  }
}

pub(crate) struct AudioPacer {
  audio: Arc<AudioQueue>,
  config: AudioPacerConfig,
  started_at: Option<f64>,
  sent_bytes: usize,
}

pub(crate) struct AudioPacerConfig {
  pub(crate) clock: Arc<dyn Clock>,
  pub(crate) bytes_per_second: f64,
}

struct GeminiSessionConfig {
  model: String,
  vocabulary: Vec<String>,
  languages: Vec<String>,
  pacing: AudioPacerConfig,
}

impl AudioPacer {
  pub(crate) fn new(audio: Arc<AudioQueue>, config: AudioPacerConfig) -> Self {
    Self { audio, config, started_at: None, sent_bytes: 0 }
  }

  pub(crate) async fn next_audio(&mut self, cancelled: &mut watch::Receiver<bool>) -> Option<Vec<u8>> {
    let chunk = audio_or_cancel(&self.audio, cancelled).await?;
    let started_at = *self.started_at.get_or_insert_with(|| self.config.clock.monotonic());
    let target = started_at + (self.sent_bytes as f64 / self.config.bytes_per_second - AUDIO_LEAD_CAP_SECONDS).max(0.0);
    let delay = target - self.config.clock.monotonic();
    if delay > 0.0 {
      tokio::select! {
        _ = self.config.clock.sleep(delay) => {}
        _ = wait_cancelled(cancelled) => return None,
      }
    }
    if *cancelled.borrow() { None } else { Some(chunk) }
  }

  pub(crate) fn mark_sent(&mut self, bytes: usize) {
    self.sent_bytes += bytes;
    self.audio.mark_sent(bytes);
  }
}

pub(crate) async fn wait_cancelled(cancelled: &mut watch::Receiver<bool>) {
  if *cancelled.borrow() {
    return;
  }
  let _ = cancelled.changed().await;
}

pub(crate) async fn abort_sender_task(task: JoinHandle<Result<(), String>>) -> Result<(), TranscriptionError> {
  task.abort();
  match task.await {
    Ok(Ok(())) => Ok(()),
    Ok(Err(error)) => Err(TranscriptionError::Failure(error)),
    Err(error) if error.is_cancelled() => Ok(()),
    Err(error) => Err(TranscriptionError::Failure(error.to_string())),
  }
}

pub(crate) async fn close_sender(
  sender: &Sender,
  result: Result<(), TranscriptionError>,
) -> Result<(), TranscriptionError> {
  let close = match sender.close().await {
    Ok(()) | Err(ws_client::Error::ConnectionClosed { .. }) => Ok(()),
    Err(ws_client::Error::Protocol(message))
      if message == "WebSocket protocol error: Connection reset without closing handshake" =>
    {
      Ok(())
    }
    Err(error) => Err(TranscriptionError::Failure(error.to_string())),
  };
  match (result, close) {
    (Ok(()), Ok(())) => Ok(()),
    (Err(error), Ok(())) => Err(error),
    (Ok(()), Err(error)) => Err(error),
    (Err(error), Err(close_error)) => {
      tracing::debug!(target: VOICE_LOG_TARGET, error = %close_error, "voice_preview_close_failed");
      Err(error)
    }
  }
}

fn sorted_object_keys(value: &Value) -> String {
  let mut keys: Vec<&str> =
    value.as_object().map(|object| object.keys().map(String::as_str).collect()).unwrap_or_default();
  keys.sort_unstable();
  format!("[{}]", keys.iter().map(|key| text_repr::str_repr(key)).collect::<Vec<_>>().join(", "))
}

fn is_cjk(char: char) -> bool {
  let code = char as u32;
  [
    (0x3000, 0x303f),
    (0x3040, 0x30ff),
    (0x3400, 0x4dbf),
    (0x4e00, 0x9fff),
    (0xf900, 0xfaff),
    (0xff00, 0xffef),
    (0x20000, 0x2fa1f),
  ]
  .iter()
  .any(|(low, high)| (*low..=*high).contains(&code))
}

pub(crate) fn normalize_transcript(text: String) -> String {
  let source: Vec<char> = text.chars().collect();
  let mut compact = Vec::with_capacity(source.len());
  let indexed_source = source.iter().copied().enumerate();
  for (index, char) in indexed_source {
    if char == ' '
      && compact.last().is_some_and(|previous| is_cjk(*previous))
      && source.get(index + 1).is_some_and(|next| is_cjk(*next))
    {
      continue;
    }
    compact.push(char);
  }

  let mut before_marks_removed = Vec::with_capacity(compact.len());
  let mut index = 0;
  while index < compact.len() {
    if compact[index] == ' ' {
      let start = index;
      while index < compact.len() && compact[index] == ' ' {
        index += 1;
      }
      if let Some(mark) = compact.get(index).copied() {
        let closes_clause = is_clause_mark(mark)
          && compact.get(index + 1).is_none_or(|next| str_methods::is_whitespace(*next) || !next.is_ascii());
        if closes_clause {
          continue;
        }
      }
      before_marks_removed.extend_from_slice(&compact[start..index]);
      continue;
    }
    before_marks_removed.push(compact[index]);
    index += 1;
  }

  let mut out = Vec::with_capacity(before_marks_removed.len());
  let indexed_before_marks_removed = before_marks_removed.iter().copied().enumerate();
  for (index, char) in indexed_before_marks_removed {
    if char == ' '
      && index > 0
      && is_ascii_clause_mark(before_marks_removed[index - 1])
      && before_marks_removed.get(index + 1).is_some_and(|next| !next.is_ascii())
    {
      continue;
    }
    out.push(char);
  }
  for index in 0..out.len() {
    if index == 0 || !is_cjk(out[index - 1]) {
      continue;
    }
    out[index] = match out[index] {
      ',' => '，',
      '?' => '？',
      '!' => '！',
      ';' => '；',
      ':' => '：',
      char => char,
    };
  }
  out.into_iter().collect()
}

fn is_clause_mark(char: char) -> bool {
  matches!(char, ',' | '?' | '!' | ';' | ':' | '.' | '、' | '。' | '，' | '？' | '！' | '；' | '：')
}

fn is_ascii_clause_mark(char: char) -> bool {
  matches!(char, ',' | '?' | '!' | ';' | ':' | '.')
}

#[cfg(test)]
mod tests {
  use super::*;
  use futures_util::{SinkExt, StreamExt};
  use std::sync::Mutex as StdMutex;
  use tokio::net::{TcpListener, TcpStream};
  use tokio_tungstenite::tungstenite::Message as ServerMessage;
  use tokio_tungstenite::tungstenite::protocol::CloseFrame as ServerCloseFrame;
  use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
  use tokio_tungstenite::{WebSocketStream, accept_async};

  type FakeSocket = WebSocketStream<TcpStream>;

  struct VirtualClock {
    state: StdMutex<(f64, Vec<f64>)>,
  }

  struct FakeVoiceSocket {
    outgoing: mpsc::UnboundedSender<Message>,
    incoming: AsyncMutex<mpsc::UnboundedReceiver<Result<Message, ws_client::Error>>>,
  }

  impl VoiceSocket for FakeVoiceSocket {
    fn send(&self, message: Message) -> BoxFuture<'_, Result<(), String>> {
      Box::pin(async move { self.outgoing.send(message).map_err(|_| "the fake voice peer is closed".to_string()) })
    }

    fn recv(&self) -> BoxFuture<'_, Option<Result<Message, ws_client::Error>>> {
      Box::pin(async move { self.incoming.lock().await.recv().await })
    }
  }

  impl VirtualClock {
    fn new() -> Self {
      Self { state: StdMutex::new((0.0, Vec::new())) }
    }

    fn sleeps(&self) -> Vec<f64> {
      self.state.lock().expect("virtual clock lock").1.clone()
    }
  }

  impl Clock for VirtualClock {
    fn monotonic(&self) -> f64 {
      self.state.lock().expect("virtual clock lock").0
    }

    fn sleep<'a>(&'a self, seconds: f64) -> BoxFuture<'a, ()> {
      Box::pin(async move {
        let mut state = self.state.lock().expect("virtual clock lock");
        state.1.push(seconds);
        state.0 += seconds;
      })
    }
  }

  async fn fake_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback fake WebSocket server");
    let endpoint = format!("ws://{}", listener.local_addr().expect("read the fake server address"));
    (listener, endpoint)
  }

  async fn accept_fake(listener: TcpListener) -> FakeSocket {
    let (stream, _) = listener.accept().await.expect("accept the backend connection");
    stream.set_nodelay(true).expect("disable Nagle on the fake backend socket");
    accept_async(stream).await.expect("complete the fake WebSocket handshake")
  }

  async fn next_text(socket: &mut FakeSocket) -> String {
    match socket.next().await.expect("backend sends the expected frame").expect("read backend frame") {
      ServerMessage::Text(text) => text.to_string(),
      message => panic!("expected a text frame, got {message:?}"),
    }
  }

  fn start_transcription(
    backend: Backend,
    audio: Arc<AudioQueue>,
  ) -> (JoinHandle<Result<(), String>>, mpsc::UnboundedReceiver<TranscriptEvent>, watch::Sender<bool>) {
    let (cancel, cancelled) = watch::channel(false);
    let (events, receiver) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
      backend
        .transcribe(audio, cancelled, events, vec!["Ada".to_string()], vec!["zh".to_string(), "fr".to_string()])
        .await
        .map_err(|error| error.to_string())
    });
    (task, receiver, cancel)
  }

  async fn next_event(receiver: &mut mpsc::UnboundedReceiver<TranscriptEvent>) -> TranscriptEvent {
    tokio::time::timeout(Duration::from_secs(3), receiver.recv())
      .await
      .expect("backend emits a transcript event")
      .expect("transcript event channel remains open")
  }

  #[test]
  fn normalization_matches_unicode_whitespace_rules() {
    let cases = [
      ("请 帮 我 查 一 下", "请帮我查一下"),
      ("等 一 下 ok ?", "等一下 ok?"),
      ("好 了  ?", "好了？"),
      ("第 一 , 下 一 个", "第一，下一个"),
      ("ok ， 好", "ok，好"),
      ("看 一 下 cd ./dir", "看一下 cd ./dir"),
      ("ok , 然后", "ok,然后"),
      ("第 一 行 . 结 束", "第一行.结束"),
      ("ok, jabra", "ok, jabra"),
      ("好 了 吗 ?", "好了吗？"),
      ("用 冒 号 : 分 隔", "用冒号：分隔"),
      ("值 是 1 : 2", "值是 1: 2"),
      ("下 一 行 .", "下一行."),
      ("cron job 的 session", "cron job 的 session"),
      ("x\u{1c} ,好", "x\u{1c},好"),
    ];
    for (input, expected) in cases {
      assert_eq!(normalize_transcript(input.to_string()), expected, "{input:?}");
    }
  }

  #[test]
  fn wire_json_uses_default_escaping_and_spacing() {
    assert_eq!(dumps_default(&json!({ "text": "语音" })), r#"{"text": "\u8bed\u97f3"}"#);
  }

  #[test]
  fn normalizer_matches_every_gemini_case() {
    let cases = [
      ("请 帮 我 查 一 下", "请帮我查一下"),
      ("等 一 下 ok ?", "等一下 ok?"),
      ("好 了  ?", "好了？"),
      ("第 一 , 下 一 个", "第一，下一个"),
      ("ok ， 好", "ok，好"),
      ("看 一 下 cd ./dir", "看一下 cd ./dir"),
      ("ok , 然后", "ok,然后"),
      ("第 一 行 . 结 束", "第一行.结束"),
      ("ok, jabra", "ok, jabra"),
      ("好 了 吗 ?", "好了吗？"),
      ("用 冒 号 : 分 隔", "用冒号：分隔"),
      ("值 是 1 : 2", "值是 1: 2"),
      ("下 一 行 .", "下一行."),
      ("cron job 的 session", "cron job 的 session"),
      ("今天不错，明天再见！", "今天不错，明天再见！"),
      ("跑 3.5 公里", "跑 3.5 公里"),
      ("x\u{1c} ,好", "x\u{1c},好"),
      ("", ""),
    ];
    for (input, expected) in cases {
      assert_eq!(normalize_transcript(input.to_string()), expected, "{input:?}");
    }
  }

  #[tokio::test]
  async fn gemini_session_preserves_setup_audio_partial_and_final_frames() {
    let chunks = [(10, 1), (2, 2)];
    let queued_bytes = chunks.iter().map(|(size, _)| *size).sum();
    let audio = AudioQueue::new_with_limits_for_test(queued_bytes, 0);
    let queued_chunks = chunks.iter().copied();
    for (size, value) in queued_chunks {
      assert!(audio.put(vec![value; size]).await);
    }
    audio.end(None).await;

    let (outgoing, mut fake_outgoing) = mpsc::unbounded_channel();
    let (fake_incoming, incoming) = mpsc::unbounded_channel();
    let socket = Arc::new(FakeVoiceSocket { outgoing, incoming: AsyncMutex::new(incoming) });
    let fake = tokio::spawn(async move {
      let setup = match fake_outgoing.recv().await.expect("Gemini sends its setup") {
        Message::Text(setup) => serde_json::from_str::<Value>(&setup).expect("Gemini setup is JSON"),
        message => panic!("expected Gemini setup, got {message:?}"),
      };
      fake_incoming.send(Ok(Message::Text(r#"{"setupComplete":{}}"#.into()))).expect("send the Gemini setup reply");

      let mut frames = Vec::new();
      for _ in 0..4 {
        let frame = match fake_outgoing.recv().await.expect("Gemini sends its audio frames") {
          Message::Text(frame) => serde_json::from_str::<Value>(&frame).expect("Gemini audio frame is JSON"),
          message => panic!("expected a Gemini text frame, got {message:?}"),
        };
        frames.push(frame);
      }
      fake_incoming
        .send(Ok(Message::Text(r#"{"serverContent":{"interimInputTranscription":{"text":"请 查 一 下"}}}"#.into())))
        .expect("send the Gemini partial");
      fake_incoming
        .send(Ok(Message::Text(r#"{"serverContent":{"inputTranscription":{"text":"任务完成"}}}"#.into())))
        .expect("send the Gemini final");
      (setup, frames)
    });

    let (events, mut event_receiver) = mpsc::unbounded_channel();
    let (cancel, cancelled) = watch::channel(false);
    let clock = Arc::new(VirtualClock::new());
    let session_clock = Arc::clone(&clock);
    let task = tokio::spawn(async move {
      let mut cancelled = cancelled;
      run_gemini_session(
        socket,
        audio,
        &mut cancelled,
        events,
        GeminiSessionConfig {
          model: "models/gemini-3.5-transcribe-live".to_string(),
          vocabulary: vec!["Ada".to_string()],
          languages: vec!["zh".to_string(), "fr".to_string()],
          pacing: AudioPacerConfig { clock: session_clock, bytes_per_second: 2.0 },
        },
      )
      .await
    });
    let mut transcript = Vec::new();
    for _ in 0..2 {
      let event = next_event(&mut event_receiver).await;
      transcript.push((event.kind, event.text.clone(), event.samples));
      event.acknowledged.send(()).expect("relay acknowledges the event");
    }
    assert_eq!(
      transcript,
      [
        (TranscriptKind::Partial, "请查一下".to_string(), Some(6)),
        (TranscriptKind::Final, "任务完成".to_string(), None)
      ]
    );
    tokio::time::timeout(Duration::from_secs(3), task)
      .await
      .expect("Gemini session completes")
      .expect("Gemini task succeeds")
      .expect("Gemini transcription succeeds");
    assert!(!*cancel.borrow());
    let (setup, frames) = tokio::time::timeout(Duration::from_secs(3), fake)
      .await
      .expect("fake Gemini server completes")
      .expect("fake Gemini task succeeds");
    assert_eq!(
      setup,
      json!({
        "setup": {
          "model": "models/gemini-3.5-transcribe-live",
          "generationConfig": {"responseModalities": ["TEXT"]},
          "inputAudioTranscription": {
            "languageCodes": ["cmn-Hans-CN"],
            "customVocabulary": ["Ada"],
            "mode": "VERBATIM"
          },
          "realtimeInputConfig": {"automaticActivityDetection": {"disabled": true}}
        }
      })
    );
    assert_eq!(
      frames,
      [
        json!({"realtimeInput": {"activityStart": {}}}),
        json!({"realtimeInput": {"audio": {"data": "AQEBAQEBAQEBAQ==", "mimeType": "audio/pcm;rate=16000"}}}),
        json!({"realtimeInput": {"audio": {"data": "AgI=", "mimeType": "audio/pcm;rate=16000"}}}),
        json!({"realtimeInput": {"activityEnd": {}}}),
      ]
    );
    let sleeps = clock.sleeps();
    assert_eq!(sleeps.len(), 1);
    assert!((sleeps[0] - 1.0).abs() < 1e-12);
  }

  #[tokio::test]
  async fn muse_session_streams_partial_and_final_with_a_four_second_lead_cap() {
    let muse_audio_bytes_per_second = 2.0;
    let chunks = [(10, 1), (2, 2)];
    let queued_bytes = chunks.iter().map(|(size, _)| *size).sum();
    let audio = AudioQueue::new_with_limits_for_test(queued_bytes, 0);
    let queued_chunks = chunks.iter().copied();
    for (size, value) in queued_chunks {
      assert!(audio.put(vec![value; size]).await);
    }
    audio.end(None).await;

    let (outgoing, mut fake_outgoing) = mpsc::unbounded_channel();
    let (fake_incoming, incoming) = mpsc::unbounded_channel();
    let socket = Arc::new(FakeVoiceSocket { outgoing, incoming: AsyncMutex::new(incoming) });
    let fake = tokio::spawn(async move {
      let mut expected_chunks = chunks.into_iter();
      let handshake = match fake_outgoing.recv().await.expect("Muse sends its handshake") {
        Message::Text(handshake) => serde_json::from_str::<Value>(&handshake).expect("Muse handshake is JSON"),
        message => panic!("expected a Muse handshake, got {message:?}"),
      };
      fake_incoming
        .send(Ok(Message::Text(r#"{"type":"sessionStarted"}"#.into())))
        .expect("send the Muse session reply");
      loop {
        match fake_outgoing.recv().await.expect("Muse sends the end of its audio stream") {
          Message::Binary(bytes) => {
            let (expected_size, expected_value) =
              expected_chunks.next().expect("Muse forwards every queued chunk once");
            assert_eq!(bytes.len(), expected_size);
            assert!(bytes.iter().all(|byte| *byte == expected_value));
          }
          Message::Text(text) if text == r#"{"type": "endStream"}"# => {
            assert!(expected_chunks.next().is_none(), "Muse forwards every queued chunk");
            fake_incoming
              .send(Ok(Message::Text(r#"{"type":"transcript","text":"synthetic partial"}"#.into())))
              .expect("send the Muse partial");
            fake_incoming
              .send(Ok(Message::Text(r#"{"type":"speechComplete","transcript":"synthetic final"}"#.into())))
              .expect("send the Muse final");
            break;
          }
          message => panic!("unexpected Muse frame: {message:?}"),
        }
      }
      handshake
    });

    let clock = Arc::new(VirtualClock::new());
    let session_clock = Arc::clone(&clock);
    let (events, mut event_receiver) = mpsc::unbounded_channel();
    let (cancel, cancelled) = watch::channel(false);
    let task = tokio::spawn(async move {
      let mut cancelled = cancelled;
      run_muse_session(
        socket,
        &mut cancelled,
        MuseSession {
          token: "synthetic-token".to_string(),
          model: "muse-voice-transcribe-1.0".to_string(),
          audio,
          events,
          vocabulary: vec!["Ada".to_string()],
          languages: vec!["zh".to_string(), "fr".to_string()],
          clock: session_clock,
          audio_bytes_per_second: muse_audio_bytes_per_second,
        },
      )
      .await
    });
    let mut transcript = Vec::new();
    for _ in 0..2 {
      let event = next_event(&mut event_receiver).await;
      transcript.push((event.kind, event.text.clone()));
      event.acknowledged.send(()).expect("relay acknowledges the event");
    }
    assert_eq!(
      transcript,
      [
        (TranscriptKind::Partial, "synthetic partial".to_string()),
        (TranscriptKind::Final, "synthetic final".to_string()),
      ]
    );
    tokio::time::timeout(Duration::from_secs(3), task)
      .await
      .expect("Muse session completes")
      .expect("Muse task succeeds")
      .expect("Muse transcription succeeds");
    assert!(!*cancel.borrow());
    let handshake = tokio::time::timeout(Duration::from_secs(3), fake)
      .await
      .expect("fake Muse server completes")
      .expect("fake Muse task succeeds");
    assert_eq!(
      handshake,
      json!({
        "mode": "PUSH_TO_TALK",
        "authorization": {"accessToken": "synthetic-token"},
        "audioEncoding": "PCM_16KHZ",
        "model": "muse-voice-transcribe-1.0",
        "partialMode": "CUMULATIVE",
        "emitAudioProgress": false,
        "keywords": ["Ada"],
        "languageBias": ["Mandarin Chinese"]
      })
    );
    let sleeps = clock.sleeps();
    assert_eq!(sleeps.len(), 1);
    assert!((sleeps[0] - 1.0).abs() < 1e-12);
  }

  #[tokio::test]
  async fn muse_abnormal_close_uses_mid_stream_text() {
    let (listener, endpoint) = fake_listener().await;
    let fake = tokio::spawn(async move {
      let mut socket = accept_fake(listener).await;
      let _ = next_text(&mut socket).await;
      socket
        .send(ServerMessage::Text(r#"{"type":"sessionStarted"}"#.into()))
        .await
        .expect("send the Muse session reply");
      socket
        .send(ServerMessage::Close(Some(ServerCloseFrame {
          code: CloseCode::from(1008),
          reason: "synthetic refusal".into(),
        })))
        .await
        .expect("send the abnormal close");
    });
    let backend =
      Backend::muse_for_test("synthetic-token", &endpoint, Arc::new(EventLoopClock), AUDIO_BYTES_PER_SECOND);
    let (task, _events, _cancel) = start_transcription(backend, AudioQueue::new());
    assert_eq!(
      tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("Muse close is handled")
        .expect("Muse task completes")
        .unwrap_err(),
      "connection closed mid-stream (code 1008: synthetic refusal)"
    );
    fake.abort();
  }

  #[tokio::test]
  async fn gemini_clean_close_without_final_has_text() {
    let (listener, endpoint) = fake_listener().await;
    let fake = tokio::spawn(async move {
      let mut socket = accept_fake(listener).await;
      let _ = next_text(&mut socket).await;
      socket.send(ServerMessage::Text(r#"{"setupComplete":{}}"#.into())).await.expect("send the setup reply");
      socket
        .send(ServerMessage::Close(Some(ServerCloseFrame { code: CloseCode::Normal, reason: String::new().into() })))
        .await
        .expect("send the clean close");
    });
    let backend = Backend::gemini_for_test("synthetic-key", &endpoint);
    let (task, _events, _cancel) = start_transcription(backend, AudioQueue::new());
    assert_eq!(
      tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("Gemini close is handled")
        .expect("Gemini task completes")
        .unwrap_err(),
      "connection closed before a final transcription"
    );
    fake.abort();
  }

  #[tokio::test]
  async fn gemini_cancellation_waits_for_the_one_second_close_timeout() {
    assert_backend_cancellation_waits_for_close_timeout(BackendKind::Gemini).await;
  }

  #[tokio::test]
  async fn muse_cancellation_waits_for_the_one_second_close_timeout() {
    assert_backend_cancellation_waits_for_close_timeout(BackendKind::Muse).await;
  }

  async fn assert_backend_cancellation_waits_for_close_timeout(backend_kind: BackendKind) {
    let (listener, endpoint) = fake_listener().await;
    let (ready, wait_until_open) = tokio::sync::oneshot::channel();
    let fake = tokio::spawn(async move {
      let mut socket = accept_fake(listener).await;
      let _ = next_text(&mut socket).await;
      let reply = match backend_kind {
        BackendKind::Gemini => r#"{"setupComplete":{}}"#,
        BackendKind::Muse => r#"{"type":"sessionStarted"}"#,
        BackendKind::OpenAiRealtime => unreachable!("openai_realtime cancellation is tested in its own module"),
      };
      socket.send(ServerMessage::Text(reply.into())).await.expect("send the session reply");
      if matches!(backend_kind, BackendKind::Gemini) {
        let activity_start = next_text(&mut socket).await;
        assert!(activity_start.contains("activityStart"));
      }
      let audio = socket.next().await.expect("client sends audio").expect("audio frame is valid");
      assert!(matches!(audio, ServerMessage::Text(_) | ServerMessage::Binary(_)));
      ready.send(()).expect("notify the test that the session is open");
      std::future::pending::<()>().await;
    });
    let backend = match backend_kind {
      BackendKind::Gemini => Backend::gemini_for_test("synthetic-key", &endpoint),
      BackendKind::Muse => {
        Backend::muse_for_test("synthetic-token", &endpoint, Arc::new(EventLoopClock), AUDIO_BYTES_PER_SECOND)
      }
      BackendKind::OpenAiRealtime => unreachable!("openai_realtime cancellation is tested in its own module"),
    };
    let audio = AudioQueue::new();
    assert!(audio.put(vec![0, 0]).await);
    let (task, _events, cancel) = start_transcription(backend, audio);
    tokio::time::timeout(Duration::from_secs(3), wait_until_open)
      .await
      .expect("backend connection opens")
      .expect("fake server reports open");
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    cancel.send_replace(true);
    tokio::time::timeout(Duration::from_secs(3), task)
      .await
      .expect("backend cancellation finishes")
      .expect("backend task completes")
      .expect("cancelled backend returns cleanly");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(800), "close wait was only {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "close wait exceeded its one-second limit: {elapsed:?}");
    fake.abort();
  }
}
