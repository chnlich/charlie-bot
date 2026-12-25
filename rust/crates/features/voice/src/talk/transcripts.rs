//! The trial talk's second ear (`voice.talk.trial.transcriber`): each utterance the page marks on the relay is also
//! transcribed by a `voice.backends` entry, because the back reads only the text and the live model's own transcript
//! drops words. The page gets one `talkTranscript` frame for each utterance it ended, in the order they ended. The
//! text is empty when the backend heard no words or gave none in time, and the page then keeps the live model's.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use charliebot_core::credentials::Credentials;
use charliebot_core::logging::VOICE_LOG_TARGET;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::audio::AudioQueue;
use crate::config::VoiceSettings;
use crate::transcription::{Backend, TranscriptKind};

/// How long after an utterance's end its text is waited for. A sound without words gets no answer at all, so this
/// stays under the 2 s of quiet after which the page sends its lines (talk-trial-outbox.js): such a sound then delays
/// no send. The words of an utterance came within 0.3 s (measured 2026-12-24).
const FINAL_BOUND: Duration = Duration::from_millis(1500);

/// The backend that transcribes the utterances, with the words it is told to expect. It gets no language codes: with
/// them and a long vocabulary, the Gemini transcriber wrote 「万分之一」 as 「1/1000」 (measured 2026-12-24).
pub(crate) struct Transcripts {
  backend: Arc<Backend>,
  vocabulary: Vec<String>,
}

impl Transcripts {
  /// The `voice.backends` entry `id`, or why it cannot be used.
  pub(crate) fn build(
    id: &str,
    voice: &VoiceSettings,
    credentials: &Credentials,
  ) -> Result<Self, String> {
    let backend = Backend::build(voice.backend(id)?, credentials);
    if let Some(reason) = backend.unavailable_reason() {
      return Err(format!("voice.talk.trial.transcriber {id} is unavailable: {reason}"));
    }
    Ok(Self { backend: Arc::new(backend), vocabulary: voice.vocabulary.clone() })
  }

  /// The two ends of one relay's transcription: the one that hears the page and the one that answers it.
  pub(crate) fn start(self) -> (Feed, Lines) {
    let (ended, waiting) = mpsc::unbounded_channel();
    let feed = Feed { source: self, current: None, ended, tasks: JoinSet::new() };
    (feed, Lines { waiting, queue: VecDeque::new() })
  }
}

struct Utterance {
  audio: Arc<AudioQueue>,
  text: oneshot::Receiver<String>,
}

/// Hears the page's frames. Dropping it ends the transcriptions still running.
pub(crate) struct Feed {
  source: Transcripts,
  current: Option<Utterance>,
  ended: mpsc::UnboundedSender<oneshot::Receiver<String>>,
  tasks: JoinSet<()>,
}

impl Feed {
  /// Takes one text frame of the page: an activity start, audio or an activity end. Other frames pass by.
  pub(crate) async fn frame(&mut self, text: &str) {
    let Ok(frame) = serde_json::from_str::<Value>(text) else { return };
    let input = &frame["realtimeInput"];
    if input.get("activityStart").is_some() {
      self.current = Some(self.open());
    } else if let Some(data) = input["audio"]["data"].as_str() {
      let Some(current) = &self.current else { return };
      match base64::engine::general_purpose::STANDARD.decode(data) {
        Ok(pcm) => {
          // A full queue means the backend stopped taking audio; the utterance then ends with no text.
          if !current.audio.put(pcm).await {
            tracing::warn!(target: VOICE_LOG_TARGET, "talk_transcript_audio_dropped");
          }
        }
        Err(error) => {
          tracing::warn!(target: VOICE_LOG_TARGET, error = %error, "talk_transcript_bad_audio");
        }
      }
    } else if input.get("activityEnd").is_some() {
      // Every end gets its frame, one with no start before it too: the page counts them.
      let utterance = self.current.take().unwrap_or_else(|| self.open());
      utterance.audio.end(None).await;
      let (bounded, text) = oneshot::channel();
      self.tasks.spawn(async move {
        let heard = match timeout(FINAL_BOUND, utterance.text).await {
          Ok(heard) => heard.unwrap_or_default(),
          Err(_) => String::new(),
        };
        // The relay may be gone by now.
        let _ = bounded.send(heard);
      });
      let _ = self.ended.send(text);
    }
  }

  fn open(&mut self) -> Utterance {
    let audio = AudioQueue::new();
    let (send_text, text) = oneshot::channel();
    let backend = Arc::clone(&self.source.backend);
    let vocabulary = self.source.vocabulary.clone();
    let queue = Arc::clone(&audio);
    self.tasks.spawn(async move {
      let (events, mut received) = mpsc::unbounded_channel();
      let (_cancel, cancelled) = watch::channel(false);
      let mut worker =
        std::pin::pin!(backend.transcribe(queue, cancelled, events, vocabulary, Vec::new()));
      let mut send_text = Some(send_text);
      loop {
        tokio::select! {
          Some(event) = received.recv() => {
            if event.kind == TranscriptKind::Final && let Some(send) = send_text.take() {
              let _ = send.send(event.text);
            }
            let _ = event.acknowledged.send(());
          }
          result = &mut worker => {
            if let Err(error) = result {
              tracing::warn!(target: VOICE_LOG_TARGET, error = %error, "talk_transcript_failed");
            }
            break;
          }
        }
      }
    });
    Utterance { audio, text }
  }
}

/// Answers the page: the frames of the ended utterances, in order.
pub(crate) struct Lines {
  waiting: mpsc::UnboundedReceiver<oneshot::Receiver<String>>,
  queue: VecDeque<oneshot::Receiver<String>>,
}

impl Lines {
  /// The next frame. Cancel safe: an utterance stays queued until its text is in.
  pub(crate) async fn next(&mut self) -> String {
    if self.queue.is_empty() {
      match self.waiting.recv().await {
        Some(text) => self.queue.push_back(text),
        // The feed is gone, so no frame follows.
        None => std::future::pending().await,
      }
    }
    let text = (&mut self.queue[0]).await.unwrap_or_default();
    self.queue.pop_front();
    json!({"talkTranscript": {"text": text}}).to_string()
  }
}

#[cfg(test)]
mod tests {
  use futures_util::{SinkExt, StreamExt};
  use tokio::net::TcpListener;
  use tokio_tungstenite::accept_async;
  use tokio_tungstenite::tungstenite::Message;

  use charliebot_core::credentials::load_credentials;

  use super::*;

  /// A fake Gemini transcriber: a session whose audio is all ones hears words, any other hears none.
  async fn fake_backend() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the fake backend");
    let url = format!("ws://{}", listener.local_addr().expect("the address"));
    tokio::spawn(async move {
      while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(async move {
          let mut socket = accept_async(stream).await.expect("the handshake");
          let mut words = false;
          while let Some(Ok(Message::Text(text))) = socket.next().await {
            if text.contains("\"setup\"") {
              socket.send(Message::Text(r#"{"setupComplete":{}}"#.into())).await.expect("ready");
            } else if text.contains("AQEB") {
              words = true;
            } else if text.contains("activityEnd") && words {
              let heard = r#"{"serverContent":{"inputTranscription":{"text":"旧数据"}}}"#;
              socket.send(Message::Text(heard.into())).await.expect("the transcript");
            }
          }
        });
      }
    });
    url
  }

  #[tokio::test]
  async fn every_ended_utterance_gets_one_frame_in_order_with_or_without_words() {
    let voice: VoiceSettings = serde_json::from_value(json!({"backends": {"gemini": {
      "label": "g", "model": "m", "endpoint": fake_backend().await, "credential": "s.k"}}}))
    .expect("the voice section");
    let home = tempfile::tempdir().expect("a home");
    std::fs::write(home.path().join("credentials.yaml"), "s:\n  k: synthetic\n").expect("write");
    let credentials = load_credentials(home.path()).expect("the credentials");
    let (mut feed, mut lines) =
      Transcripts::build("gemini", &voice, &credentials).expect("usable").start();
    let audio = |byte: u8| {
      let data = base64::engine::general_purpose::STANDARD.encode([byte; 12]);
      json!({"realtimeInput": {"audio": {"data": data}}}).to_string()
    };
    // A sound without words, then speech.
    for byte in [0, 1] {
      feed.frame(r#"{"realtimeInput":{"activityStart":{}}}"#).await;
      feed.frame(&audio(byte)).await;
      feed.frame(r#"{"realtimeInput":{"activityEnd":{}}}"#).await;
    }
    for heard in ["", "旧数据"] {
      let line = timeout(FINAL_BOUND * 2, lines.next()).await.expect("a frame");
      assert_eq!(line, json!({"talkTranscript": {"text": heard}}).to_string());
    }
  }
}
