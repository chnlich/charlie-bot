//! The speaker gate of one talk (`voice.talk.trial.enable_speaker_gate`): the relay gives it the page's frames, and it
//! answers what goes to the voice service. An utterance runs from the page's start mark to its end mark. Once the
//! talk has a match, the gate holds an utterance until [`DECIDE`] of speech or the end mark, then sends all of it or
//! none of it. An utterance whose first [`speaker::MIN_SPEECH`] scores [`speaker::SURE`] or more goes at once; no
//! utterance is dropped on so little.
//!
//! What the gate knows of a talk ([`TalkState`]) outlives the talk's relays, and with it a digest of the last dropped
//! audio: a page that lost its connection before it heard of the drop sends that utterance again, and the gate drops it
//! again without scoring it.
//!
//! Every doubt passes the utterance as the person's: under 1 s of speech, no profile, no model, an error, a slow
//! scorer. The person is never shut out: the gate holds nothing before an utterance of the talk has matched, and it
//! opens after [`DROPS_TO_OPEN`] drops with no match between them. While open it drops nothing, and the next match
//! closes it again. Of a dropped utterance the gate logs the score alone, and keeps beside it only that digest, in
//! memory.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use charliebot_compat::ws_client::Message;
use charliebot_core::logging::VOICE_LOG_TARGET;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde::de::IgnoredAny;
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::speaker::Heard;
use super::{profile, speaker};
use crate::resample::s16_le_to_f32;

/// The speech an utterance is scored on.
const DECIDE: usize = speaker::RATE as usize * 3 / 2;
/// The most audio one utterance is held for, speech or not.
const HOLD_LIMIT: usize = speaker::RATE as usize * 6;
/// The longest a score may take. A later one counts as no score.
const SCORE_BOUND: Duration = Duration::from_millis(300);
const DROPS_TO_OPEN: u32 = 3;
/// How long a dropped utterance's words are kept for the judge.
pub(super) const PASSENGER_KEPT: Duration = Duration::from_secs(20);
/// The most bytes of a dropped utterance that are transcribed: 30 s of 16 kHz PCM16.
const PASSENGER_BYTES: usize = speaker::RATE as usize * 2 * 30;
/// The longest a transcription of a dropped utterance may take.
const TRANSCRIBE_BOUND: Duration = Duration::from_secs(10);
/// What the relay sends the page for a dropped utterance.
pub(super) const DROPPED_FRAME: &str = r#"{"talkRelay":{"dropped":true}}"#;

/// Scores speech against the person's voice, or `None` when it cannot tell. It may block.
pub(super) trait Scorer: Send + Sync {
  fn score(&self, speech: &[f32]) -> Option<f32>;
}

/// Writes down the words of 16 kHz PCM16 speech. With passenger words on, the gate hands it each dropped utterance, for
/// the judge (`judge`), and keeps the text in memory alone, at most [`PASSENGER_KEPT`].
pub(super) trait Transcriber: Send + Sync {
  fn transcribe(&self, pcm: Vec<u8>) -> BoxFuture<'static, Result<String, String>>;
}

/// The host's model and the person's profile.
pub(super) struct HostScorer {
  pub(super) home: PathBuf,
}

impl Scorer for HostScorer {
  fn score(&self, speech: &[f32]) -> Option<f32> {
    let score = || -> anyhow::Result<Option<f32>> {
      let Some(person) = profile::read(&self.home)? else { return Ok(None) };
      let voice = speaker::model(&self.home)?.voice(speech)?;
      Ok(Some(speaker::similarity(&voice, &person)))
    };
    score().unwrap_or_else(|error| {
      tracing::warn!(target: VOICE_LOG_TARGET, error = %format!("{error:#}"), "talk_speaker_score_failed");
      None
    })
  }
}

/// What one talk knows about its speakers. It outlives the talk's relays, which reconnect.
#[derive(Default)]
pub(super) struct TalkState {
  matched: bool,
  open: bool,
  dropped_in_row: u32,
  /// The audio the last dropped utterance was judged on, until another utterance is judged.
  dropped: Option<AudioDigest>,
  passengers: Vec<Passenger>,
  passenger_count: u64,
}

/// One dropped utterance's words.
struct Passenger {
  id: u64,
  ended: Instant,
  /// `None` until the transcription has answered.
  words: Option<String>,
  /// The page's utterance whose judge has had it.
  judged: Option<u64>,
}

type AudioDigest = [u8; 32];

fn digest_of(samples: &[f32]) -> AudioDigest {
  let mut hash = Sha256::new();
  samples.iter().for_each(|sample| hash.update(sample.to_le_bytes()));
  hash.finalize().into()
}

impl TalkState {
  fn armed(&self) -> bool {
    self.matched && !self.open
  }

  /// The words of the dropped utterances for the judge of the page's utterance `utterance`, which may be asked again
  /// as the person goes on. What the judge of an earlier utterance has had is gone.
  pub(super) fn passenger_words(&mut self, utterance: u64) -> Option<String> {
    self.passengers.retain(|passenger| {
      passenger.ended.elapsed() < PASSENGER_KEPT
        && passenger.judged.is_none_or(|judged| judged == utterance)
    });
    let mut words = Vec::new();
    for passenger in &mut self.passengers {
      passenger.judged = Some(utterance);
      words.extend(passenger.words.as_deref());
    }
    (!words.is_empty()).then(|| words.join(" "))
  }

  fn apply(&mut self, score: Option<f32>) {
    if score.is_some_and(|score| score >= speaker::THRESHOLD) {
      self.matched = true;
      self.open = false;
      self.dropped_in_row = 0;
    }
  }
}

type NamedTalk = (String, Arc<Mutex<TalkState>>);
static LAST_TALK: Mutex<Option<NamedTalk>> = Mutex::new(None);

/// The state of the talk the page names `talk`, if it is the one kept.
pub(super) fn known_talk(talk: &str) -> Option<Arc<Mutex<TalkState>>> {
  let last = LAST_TALK.lock().expect("the talk state lock");
  last.as_ref().filter(|(name, _)| name == talk).map(|(_, state)| state.clone())
}

/// The state of the talk the page names `talk`. The server relays one talk at a time, so one is kept.
pub(super) fn talk_state(talk: &str) -> Arc<Mutex<TalkState>> {
  let mut last = LAST_TALK.lock().expect("the talk state lock");
  match last.as_ref() {
    Some((name, state)) if name == talk && !talk.is_empty() => state.clone(),
    _ => {
      let state = Arc::default();
      *last = Some((talk.to_string(), Arc::clone(&state)));
      state
    }
  }
}

#[derive(Deserialize)]
struct Frame {
  #[serde(rename = "realtimeInput")]
  input: Option<Input>,
}

#[derive(Deserialize)]
struct Input {
  #[serde(rename = "activityStart")]
  start: Option<IgnoredAny>,
  #[serde(rename = "activityEnd")]
  end: Option<IgnoredAny>,
  audio: Option<Audio>,
}

#[derive(Deserialize)]
struct Audio {
  data: String,
}

fn samples_of(data: &str) -> Vec<f32> {
  let bytes = BASE64.decode(data).unwrap_or_default();
  s16_le_to_f32(&bytes).unwrap_or_default()
}

struct Utterance {
  /// The frames not yet sent, or `None` once the utterance streams.
  held: Option<Vec<Message>>,
  heard: Heard,
  /// The gate has asked whether the utterance is clearly the person's.
  asked_early: bool,
  scored: bool,
  dropped: bool,
  /// The utterance's audio, kept only while it may be dropped and passenger words are on.
  pcm: Option<Vec<u8>>,
}

impl Utterance {
  fn keep_pcm(&mut self, data: &str) {
    if let Some(pcm) = self.pcm.as_mut()
      && pcm.len() < PASSENGER_BYTES
    {
      pcm.extend(BASE64.decode(data).unwrap_or_default());
    }
  }
}

/// What one frame of the page's gives.
#[derive(Default)]
pub(super) struct Step {
  /// The frames for the voice service, in order.
  pub(super) send: Vec<Message>,
  /// The utterance in progress, or just ended, was dropped.
  pub(super) dropped: bool,
}

pub(super) struct Gate {
  scorer: Arc<dyn Scorer>,
  talk: Arc<Mutex<TalkState>>,
  utterance: Option<Utterance>,
  /// This relay has judged no utterance yet: its first may be the dropped one, sent again.
  first: bool,
  /// The scoring of an utterance that already went to the service. It writes its match to the talk itself, so the match
  /// stays when this relay ends first.
  pending: Option<JoinHandle<()>>,
  /// Set exactly when passenger words are on: no dropped audio leaves the host without it.
  words: Option<Arc<dyn Transcriber>>,
}

impl Gate {
  pub(super) fn new(scorer: Arc<dyn Scorer>, talk: Arc<Mutex<TalkState>>) -> Self {
    Self { scorer, talk, utterance: None, first: true, pending: None, words: None }
  }

  pub(super) fn with_passenger_words(mut self, words: Option<Arc<dyn Transcriber>>) -> Self {
    self.words = words;
    self
  }

  /// Transcribes a dropped utterance that has ended, and forgets its words after [`PASSENGER_KEPT`].
  fn transcribe_dropped(&self, pcm: Vec<u8>) {
    let Some(words) = self.words.clone() else { return };
    let id = {
      let mut state = self.state();
      state.passenger_count += 1;
      let id = state.passenger_count;
      state.passengers.push(Passenger { id, ended: Instant::now(), words: None, judged: None });
      id
    };
    let talk = self.talk.clone();
    tokio::spawn(async move {
      let expires = tokio::time::Instant::now() + PASSENGER_KEPT;
      match timeout(TRANSCRIBE_BOUND, words.transcribe(pcm)).await {
        Ok(Ok(text)) => {
          let mut state = talk.lock().expect("the talk state lock");
          if let Some(passenger) = state.passengers.iter_mut().find(|passenger| passenger.id == id)
          {
            passenger.words = Some(text);
          }
        }
        // The error may quote the service, which may quote the words.
        Ok(Err(_)) => tracing::warn!(target: VOICE_LOG_TARGET, "talk_passenger_words_failed"),
        Err(_) => tracing::warn!(target: VOICE_LOG_TARGET, "talk_passenger_words_slow"),
      }
      tokio::time::sleep_until(expires).await;
      talk.lock().expect("the talk state lock").passengers.retain(|passenger| passenger.id != id);
    });
  }

  fn state(&self) -> MutexGuard<'_, TalkState> {
    self.talk.lock().expect("the talk state lock")
  }

  pub(super) async fn take(&mut self, message: Message) -> Step {
    let input = match &message {
      Message::Text(text) => serde_json::from_str::<Frame>(text).ok().and_then(|frame| frame.input),
      _ => None,
    };
    match input {
      Some(Input { start: Some(_), .. }) => self.start(message).await,
      Some(Input { end: Some(_), .. }) => self.end(message).await,
      Some(Input { audio: Some(audio), .. }) => self.audio(message, &audio.data).await,
      // Anything else, such as a changed instruction, is not speech: it goes at once, whatever becomes of the
      // utterance in progress.
      _ => Step { send: vec![message], dropped: false },
    }
  }

  async fn start(&mut self, message: Message) -> Step {
    if let Some(pending) = self.pending.take() {
      waited(pending).await;
    }
    let first = self.first;
    let hold = {
      let state = self.state();
      // An utterance that may be the dropped one sent again is held, though the gate has opened since.
      state.armed() || (first && state.dropped.is_some())
    };
    let mut step = Step::default();
    let held = if hold {
      Some(vec![message])
    } else {
      step.send.push(message);
      None
    };
    let heard = Heard::default();
    let pcm = (hold && self.words.is_some()).then(Vec::new);
    self.utterance =
      Some(Utterance { held, heard, asked_early: false, scored: false, dropped: false, pcm });
    step
  }

  async fn audio(&mut self, message: Message, data: &str) -> Step {
    let mut step = Step::default();
    let Some(utterance) = self.utterance.as_mut() else {
      // Silence between utterances keeps the service's session open.
      step.send.push(message);
      return step;
    };
    utterance.keep_pcm(data);
    if utterance.dropped {
      return step;
    }
    match utterance.held.as_mut() {
      Some(held) => held.push(message),
      None => step.send.push(message),
    }
    if utterance.scored {
      return step;
    }
    utterance.heard.push(&samples_of(data));
    let held = utterance.held.is_some();
    let speech = utterance.heard.speech_len();
    if speech >= DECIDE || (held && utterance.heard.samples().len() >= HOLD_LIMIT) {
      let speech = utterance.heard.speech();
      self.decide(speech, &mut step).await;
    } else if held && !utterance.asked_early && speech >= speaker::MIN_SPEECH {
      self.pass_if_sure(&mut step).await;
    }
    step
  }

  async fn end(&mut self, message: Message) -> Step {
    let mut step = Step::default();
    let Some(utterance) = self.utterance.as_mut() else {
      step.send.push(message);
      return step;
    };
    if utterance.dropped {
      self.finish();
      return step;
    }
    match utterance.held.as_mut() {
      Some(held) => held.push(message),
      None => step.send.push(message),
    }
    if !utterance.scored {
      let speech = utterance.heard.speech();
      self.decide(speech, &mut step).await;
    }
    self.finish();
    step
  }

  /// The utterance has ended.
  fn finish(&mut self) {
    if let Some(Utterance { dropped: true, pcm: Some(pcm), .. }) = self.utterance.take() {
      self.transcribe_dropped(pcm);
    }
  }

  /// Sends a held utterance whose first [`speaker::MIN_SPEECH`] is clearly the person's. Any other waits for
  /// [`Gate::decide`].
  async fn pass_if_sure(&mut self, step: &mut Step) {
    let Some(utterance) = self.utterance.as_mut() else { return };
    utterance.asked_early = true;
    // The first utterance of a relay may be the dropped one sent again, which only `decide` can tell.
    if self.first && self.talk.lock().expect("the talk state lock").dropped.is_some() {
      return;
    }
    let mut speech = utterance.heard.speech();
    speech.truncate(speaker::MIN_SPEECH);
    let scorer = self.scorer.clone();
    let score = waited(tokio::task::spawn_blocking(move || scorer.score(&speech))).await.flatten();
    if score.is_none_or(|score| score < speaker::SURE) {
      return;
    }
    utterance.scored = true;
    utterance.pcm = None;
    self.first = false;
    let mut state = self.talk.lock().expect("the talk state lock");
    state.dropped = None;
    state.apply(score);
    step.send.extend(utterance.held.take().unwrap_or_default());
  }

  /// Scores the utterance on `speech`. A held utterance is then sent or dropped.
  async fn decide(&mut self, mut speech: Vec<f32>, step: &mut Step) {
    let Some(utterance) = self.utterance.as_mut() else { return };
    utterance.scored = true;
    let digest = utterance.held.is_some().then(|| digest_of(utterance.heard.samples()));
    let first = std::mem::replace(&mut self.first, false);
    if first && digest.is_some() && self.talk.lock().expect("the talk state lock").dropped == digest
    {
      utterance.held = None;
      utterance.dropped = true;
      step.dropped = true;
      return;
    }
    let enough = speech.len() >= speaker::MIN_SPEECH;
    speech.truncate(DECIDE);
    let scorer = self.scorer.clone();
    if utterance.held.is_none() {
      let talk = self.talk.clone();
      self.pending = enough.then(|| {
        tokio::task::spawn_blocking(move || {
          let score = scorer.score(&speech);
          talk.lock().expect("the talk state lock").apply(score);
        })
      });
      return;
    }
    let score = if enough {
      waited(tokio::task::spawn_blocking(move || scorer.score(&speech))).await.flatten()
    } else {
      None
    };
    let mut state = self.talk.lock().expect("the talk state lock");
    state.dropped = None;
    match score {
      // A gate that has opened drops nothing more.
      Some(score) if score < speaker::THRESHOLD && state.armed() => {
        utterance.held = None;
        utterance.dropped = true;
        step.dropped = true;
        state.dropped_in_row += 1;
        state.dropped = digest;
        tracing::info!(target: VOICE_LOG_TARGET, score, "talk_speaker_dropped");
        if state.dropped_in_row >= DROPS_TO_OPEN {
          state.open = true;
          tracing::warn!(target: VOICE_LOG_TARGET, "talk_speaker_gate_opened");
        }
      }
      _ => {
        state.apply(score);
        utterance.pcm = None;
        step.send.extend(utterance.held.take().unwrap_or_default());
      }
    }
  }
}

/// The scorer's answer, or `None` when it failed or took longer than [`SCORE_BOUND`].
async fn waited<T>(job: JoinHandle<T>) -> Option<T> {
  match timeout(SCORE_BOUND, job).await {
    Ok(Ok(answer)) => Some(answer),
    Ok(Err(error)) => {
      tracing::warn!(target: VOICE_LOG_TARGET, error = %error, "talk_speaker_scorer_failed");
      None
    }
    Err(_) => {
      tracing::warn!(target: VOICE_LOG_TARGET, "talk_speaker_scorer_slow");
      None
    }
  }
}

#[cfg(test)]
mod tests;
