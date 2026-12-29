//! Shared transcription protocol catalog, backend description, pacing, and WebSocket session helpers.

use std::fmt::{self, Display, Formatter};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use charliebot_compat::ws_client::{self, CloseFrame, Message, Sender};
use charliebot_core::credentials::{Credentials, Unreadable};
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_core::str_methods;
use charliebot_core::text_repr::{self, DEFAULT_JSON};
use futures_util::future::BoxFuture;
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{oneshot, watch::Receiver};
use tokio::task::JoinHandle;

use crate::audio::{AudioQueue, SAMPLE_RATE};

pub(crate) const WS_CLIENT_CLOSE_TIMEOUT: Duration = Duration::from_millis(1_000);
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
      TranscriptionError::Rejected(message) | TranscriptionError::Failure(message) => {
        formatter.write_str(message)
      }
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
  pub(crate) kind: BackendKind,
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

/// One transcript language the feature offers.
///
/// The catalog is the one home for a language's config code and its name in each backend's protocol. Each protocol's
/// setup reads its own name from it.
pub(crate) struct LanguageSpec {
  pub(crate) code: &'static str,
  pub(crate) gemini_code: &'static str,
  pub(crate) muse_bias: &'static str,
  pub(crate) openai_code: &'static str,
}

const LANGUAGES: &[LanguageSpec] = &[
  LanguageSpec {
    code: "zh",
    gemini_code: "cmn-Hans-CN",
    muse_bias: "Mandarin Chinese",
    openai_code: "zh",
  },
  LanguageSpec { code: "en", gemini_code: "en-US", muse_bias: "English", openai_code: "en" },
];

/// The catalog entry for a config language code, or `None` when the feature does not map it.
pub(crate) fn language_spec(code: &str) -> Option<&'static LanguageSpec> {
  LANGUAGES.iter().find(|spec| spec.code == code)
}

/// The config codes the catalog maps, in catalog order, as the refusal messages list them.
pub(crate) fn known_language_codes() -> String {
  LANGUAGES.iter().map(|spec| spec.code).collect::<Vec<_>>().join(", ")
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
    (!section.is_empty() && !field.is_empty())
      .then(|| Self { section: section.to_string(), field: field.to_string() })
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
  /// The websocket URL the session connects to. Gemini gets the URL as written and the token in its
  /// `x-goog-api-key` header. Muse gets the URL as written and receives the token in its handshake. openai_realtime
  /// gets `?model=<model>` appended and the token in its `Authorization` header.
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
fn credential_token(
  credentials: &Credentials,
  credential: &CredentialRef,
) -> Result<Option<String>, Unreadable> {
  Ok(
    credentials
      .get(&credential.section, &credential.field)?
      .filter(|value| value.is_truthy())
      .map(|value| value.value_str()),
  )
}

/// The refusal of a session start whose credential is unset or cannot be read.
pub(crate) fn refused_credential(backend: &Backend) -> String {
  match &backend.token {
    Err(unreadable) => unreadable.to_string(),
    Ok(_) => missing_credential(&backend.credential),
  }
}

/// Why an entry cannot run yet, or `None` when its credential is set.
pub(crate) fn unavailable_reason(
  entry: &BackendEntry,
  credentials: &Credentials,
) -> Option<String> {
  match credential_token(credentials, &entry.credential) {
    Ok(Some(_)) => None,
    Ok(None) => Some(needed_credential(&entry.credential)),
    Err(unreadable) => Some(unreadable.to_string()),
  }
}

#[cfg(test)]
fn spec_of(kind: BackendKind) -> &'static BackendSpec {
  BACKENDS.iter().find(|spec| spec.kind == kind).expect("the catalog holds every backend kind")
}

pub(crate) struct Backend {
  pub(crate) spec: &'static BackendSpec,
  pub(crate) model: String,
  pub(crate) endpoint: String,
  pub(crate) credential: CredentialRef,
  pub(crate) token: Result<Option<String>, Unreadable>,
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
  pub(crate) fn muse_for_test(
    token: &str,
    endpoint_url: &str,
    clock: Arc<dyn Clock>,
    audio_bytes_per_second: f64,
  ) -> Self {
    Self::for_test(
      BackendKind::Muse,
      "muse-voice-transcribe-1.0",
      token,
      endpoint_url,
      clock,
      audio_bytes_per_second,
    )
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
      token: Ok(Some(token.to_string())),
      clock,
      muse_audio_bytes_per_second,
    }
  }

  pub(crate) fn id(&self) -> &'static str {
    self.spec.id
  }

  pub(crate) fn unavailable_reason(&self) -> Option<String> {
    match &self.token {
      Ok(Some(_)) => None,
      Ok(None) => Some(needed_credential(&self.credential)),
      Err(unreadable) => Some(unreadable.to_string()),
    }
  }

  #[cfg(test)]
  pub(crate) fn muse_audio_bytes_per_second(&self) -> f64 {
    self.muse_audio_bytes_per_second
  }

  #[cfg(not(test))]
  pub(crate) fn muse_audio_bytes_per_second(&self) -> f64 {
    AUDIO_BYTES_PER_SECOND
  }
}

pub(crate) trait Clock: Send + Sync {
  fn monotonic(&self) -> f64;
  fn sleep<'a>(&'a self, seconds: f64) -> BoxFuture<'a, ()>;
}

pub(crate) struct EventLoopClock;

impl Clock for EventLoopClock {
  fn monotonic(&self) -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
  }

  fn sleep<'a>(&'a self, seconds: f64) -> BoxFuture<'a, ()> {
    Box::pin(tokio::time::sleep(Duration::from_secs_f64(seconds)))
  }
}

/// The segments of one recording joined by single spaces and normalized. An empty segment adds no space.
pub(crate) fn join_segments(segments: &[String]) -> String {
  let parts: Vec<&str> =
    segments.iter().map(String::as_str).filter(|text| !text.is_empty()).collect();
  normalize_transcript(parts.join(" "))
}

/// The text-frame socket a protocol session drives.
pub(crate) trait VoiceSocket: Send + Sync {
  fn send(&self, message: Message) -> BoxFuture<'_, Result<(), String>>;
  fn recv(&self) -> BoxFuture<'_, Option<Result<Message, ws_client::Error>>>;
}

pub(crate) async fn send_json<S: VoiceSocket>(socket: &S, value: Value) -> Result<(), String> {
  socket.send(Message::Text(dumps_default(&value))).await
}

pub(crate) fn dumps_default(value: &Value) -> String {
  text_repr::json_dumps(value, &DEFAULT_JSON)
}

pub(crate) fn parse_json(raw: &str) -> Result<Value, String> {
  serde_json::from_str(raw).map_err(|error| error.to_string())
}

pub(crate) fn message_text(message: Message) -> Result<String, TranscriptionError> {
  match message {
    Message::Text(text) => Ok(text),
    Message::Binary(bytes) => {
      String::from_utf8(bytes).map_err(|error| TranscriptionError::Failure(error.to_string()))
    }
    Message::Close(frame) => Err(close_error(frame.as_ref()).unwrap_or_else(|| {
      TranscriptionError::Failure("connection closed before a final transcription".to_string())
    })),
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
    Some(Err(ws_client::Error::ConnectionClosed { received, .. })) => {
      match close_error(received.as_ref()) {
        Some(error) => Err(error),
        None => Ok(None),
      }
    }
    Some(Err(error)) => Err(TranscriptionError::Failure(error.to_string())),
    None => Ok(None),
  }
}

pub(crate) fn close_error(frame: Option<&CloseFrame>) -> Option<TranscriptionError> {
  match frame {
    Some(frame) if matches!(frame.code, 1000 | 1001 | 1005) => None,
    Some(frame) => Some(TranscriptionError::Failure(format!(
      "connection closed mid-stream (code {}: {})",
      frame.code, frame.reason
    ))),
    None => {
      Some(TranscriptionError::Failure("connection closed mid-stream (code None: )".to_string()))
    }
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

async fn audio_or_cancel(audio: &AudioQueue, cancelled: &mut Receiver<bool>) -> Option<Vec<u8>> {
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

impl AudioPacer {
  pub(crate) fn new(audio: Arc<AudioQueue>, config: AudioPacerConfig) -> Self {
    Self { audio, config, started_at: None, sent_bytes: 0 }
  }

  pub(crate) async fn next_audio(&mut self, cancelled: &mut Receiver<bool>) -> Option<Vec<u8>> {
    let chunk = audio_or_cancel(&self.audio, cancelled).await?;
    let started_at = *self.started_at.get_or_insert_with(|| self.config.clock.monotonic());
    let target = started_at
      + (self.sent_bytes as f64 / self.config.bytes_per_second - AUDIO_LEAD_CAP_SECONDS).max(0.0);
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

pub(crate) async fn wait_cancelled(cancelled: &mut Receiver<bool>) {
  if *cancelled.borrow() {
    return;
  }
  let _ = cancelled.changed().await;
}

pub(crate) async fn abort_sender_task(
  task: JoinHandle<Result<(), String>>,
) -> Result<(), TranscriptionError> {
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
          && compact
            .get(index + 1)
            .is_none_or(|next| str_methods::is_whitespace(*next) || !next.is_ascii());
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
