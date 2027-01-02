use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::HeaderMap;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use charliebot_compat::ws_client::Message;
use charliebot_core::test_support::LogCapture;
use tokio::net::TcpListener;

use super::*;
use crate::recording::RecordingBackend;
use crate::talk::gate::{Gate, Scorer, talk_state};
use crate::talk::speaker;
use crate::transcription::{BackendEntry, CredentialRef, protocol_spec};

/// What the fake model was asked: the request body and its headers.
#[derive(Default)]
struct Seen {
  body: String,
  headers: Vec<(String, String)>,
}

/// Serves one fixed reply and counts what it is asked.
async fn model(status: u16, answer: &'static str) -> (JudgeSettings, Arc<std::sync::Mutex<Seen>>) {
  let asked = Arc::new(std::sync::Mutex::new(Seen::default()));
  let seen = asked.clone();
  let app = Router::new().route(
    "/v1/chat/completions",
    post(move |headers: HeaderMap, body: String| async move {
      *seen.lock().unwrap() = Seen {
        body,
        headers: headers
          .iter()
          .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or_default().to_string()))
          .collect(),
      };
      let reply = json!({"choices": [{"message": {"content": answer}}]});
      (StatusCode::from_u16(status).unwrap(), reply.to_string())
    }),
  );
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
  tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
  (settings(endpoint, true).judge.unwrap(), asked)
}

/// Answers `replies` in arrival order and keeps every request it saw.
async fn scripted(
  replies: [(u16, &'static str); 2],
) -> (JudgeSettings, Arc<std::sync::Mutex<Vec<String>>>) {
  let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
  let log = Arc::clone(&seen);
  let app = Router::new().route(
    "/v1/chat/completions",
    post(move |body: String| async move {
      let mut log = log.lock().unwrap();
      log.push(body);
      let (status, answer) = replies[(log.len() - 1).min(1)];
      let reply = json!({"choices": [{"message": {"content": answer}}]});
      (StatusCode::from_u16(status).unwrap(), reply.to_string())
    }),
  );
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
  tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
  (settings(endpoint, true).judge.unwrap(), seen)
}

/// Races stand-in calls on the paused clock: the n-th call sent ends after `steps[n]`'s milliseconds with its result.
/// Answers what [`first_verdict`] answered, the calls sent and the time it took. A third call panics.
async fn race(
  steps: [(u64, Result<bool, &'static str>); 2],
) -> ((Result<bool, String>, bool), usize, Duration) {
  let sent = AtomicUsize::new(0);
  let asked = tokio::time::Instant::now();
  let out = first_verdict(|| {
    let (ms, result) = steps[sent.fetch_add(1, Ordering::SeqCst)];
    async move {
      tokio::time::sleep(Duration::from_millis(ms)).await;
      result.map_err(str::to_string)
    }
  })
  .await;
  (out, sent.load(Ordering::SeqCst), asked.elapsed())
}

/// `elapsed` is `ms`, within the timer's granularity.
fn took(elapsed: Duration, ms: u64) -> bool {
  (Duration::from_millis(ms)..Duration::from_millis(ms + 5)).contains(&elapsed)
}

/// A call that never ends.
const NEVER: u64 = 3_600_000;

fn settings(endpoint: String, enable_passenger_words: bool) -> TrialSettings {
  TrialSettings {
    session: "s".into(),
    model: "m".into(),
    endpoint: "wss://synthetic.invalid/live".into(),
    credential: CredentialRef::parse("synthetic.api_key").unwrap(),
    enable_speaker_gate: true,
    judge: Some(JudgeSettings {
      model: "judge".into(),
      endpoint,
      enable_passenger_words,
      litellm_tags: None,
    }),
  }
}

fn question(talk: &str) -> Question {
  Question {
    talk: talk.into(),
    utterance: 1,
    since: 2.5,
    words: "driver words".into(),
    history: Vec::new(),
  }
}

#[tokio::test]
async fn a_reply_is_other_only_on_the_models_word_and_every_failure_answers_the_driver() {
  let log = LogCapture::default();
  let _capture = log.install();
  let (other, _) = model(200, "OTHER").await;
  assert_eq!(judge_question(&other, "k", "r", &question("t")).await, (true, None, false));
  for (status, answer, reason) in [
    (401, "OTHER", "http_401"),
    (429, "OTHER", "http_429"),
    (500, "OTHER", "http_500"),
    (200, "hm", "no_verdict"),
  ] {
    let (judge, _) = model(status, answer).await;
    let fell = judge_question(&judge, "k", "r", &question("t")).await;
    assert_eq!(fell, (false, Some(reason.to_string()), true));
  }
  let gone = settings("http://127.0.0.1:1/none".into(), false).judge.unwrap();
  assert_eq!(
    judge_question(&gone, "k", "r", &question("t")).await,
    (false, Some("error".into()), true)
  );
}

#[tokio::test(start_paused = true)]
async fn a_slow_first_call_is_joined_by_a_second_whose_verdict_comes_first() {
  for first in [2_000, NEVER] {
    let (out, sent, elapsed) = race([(first, Ok(true)), (0, Ok(false))]).await;
    assert_eq!((out, sent), ((Ok(false), true), 2));
    assert!(took(elapsed, 800), "{elapsed:?}");
  }
}

#[tokio::test(start_paused = true)]
async fn a_first_call_that_fails_sends_the_second_at_once() {
  let (out, sent, elapsed) = race([(100, Err("no_verdict")), (100, Ok(true))]).await;
  assert_eq!((out, sent), ((Ok(true), true), 2));
  assert!(took(elapsed, 200), "{elapsed:?}");
}

#[tokio::test(start_paused = true)]
async fn a_quick_first_call_sends_no_second() {
  let (out, sent, elapsed) = race([(700, Ok(true)), (0, Ok(false))]).await;
  assert_eq!((out, sent), ((Ok(true), false), 1));
  assert!(took(elapsed, 700), "{elapsed:?}");
}

#[tokio::test(start_paused = true)]
async fn two_calls_that_never_answer_end_at_the_bound() {
  let (out, sent, elapsed) = race([(NEVER, Ok(true)), (NEVER, Ok(true))]).await;
  assert_eq!((out, sent), ((Err("timeout".to_string()), true), 2));
  assert!(took(elapsed, 2_500), "{elapsed:?}");
}

#[tokio::test(start_paused = true)]
async fn a_first_call_ending_after_the_second_went_out_sends_nothing_more() {
  let (out, sent, elapsed) = race([(900, Err("http_500")), (1_000, Ok(true))]).await;
  assert_eq!((out, sent), ((Ok(true), true), 2));
  assert!(took(elapsed, 1_800), "{elapsed:?}");
}

#[tokio::test]
async fn the_second_call_over_http_is_the_same_call() {
  let (judge, seen) = scripted([(500, "OTHER"), (200, "OTHER")]).await;
  assert_eq!(judge_question(&judge, "k", "r", &question("t")).await, (true, None, true));
  let seen = seen.lock().unwrap();
  assert_eq!(seen.len(), 2);
  assert_eq!(seen[0], seen[1]);
}

#[tokio::test]
async fn two_failed_calls_answer_the_driver_with_the_last_reason() {
  let (judge, seen) = scripted([(500, "OTHER"), (200, "hm")]).await;
  assert_eq!(
    judge_question(&judge, "k", "r", &question("t")).await,
    (false, Some("no_verdict".into()), true)
  );
  assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn the_litellm_tags_field_sends_its_header_only_when_set() {
  let tags = |seen: &Seen| {
    seen
      .headers
      .iter()
      .find(|(name, _)| name.eq_ignore_ascii_case("x-litellm-tags"))
      .map(|(_, value)| value.clone())
  };
  let (judge, asked) = model(200, "TALK").await;
  judge_question(&judge, "k", "r", &question("t")).await;
  assert_eq!(tags(&asked.lock().unwrap()), None);

  let mut tagged = judge.clone();
  tagged.litellm_tags = Some("first-party".into());
  judge_question(&tagged, "k", "r", &question("t")).await;
  assert_eq!(tags(&asked.lock().unwrap()).as_deref(), Some("first-party"));
}

/// Counts the audio it is handed.
struct Heard(Arc<AtomicUsize>);

impl RecordingBackend for Heard {
  fn id(&self) -> &str {
    "gemini"
  }

  fn unavailable_reason(&self) -> Option<String> {
    None
  }

  fn transcribe<'a>(
    &'a self,
    chunks: Vec<Vec<u8>>,
    _: &'a [String],
    _: &'a [String],
  ) -> BoxFuture<'a, Result<String, String>> {
    self.0.fetch_add(chunks.iter().map(Vec::len).sum(), Ordering::SeqCst);
    Box::pin(async { Ok("passenger words".to_string()) })
  }
}

impl RecordingBackendFactory for Heard {
  fn build(&self, _: &BackendEntry, _: &Credentials) -> Box<dyn RecordingBackend> {
    Box::new(Heard(self.0.clone()))
  }
}

/// The person first, then another voice.
struct PersonThenOther(AtomicUsize);

impl Scorer for PersonThenOther {
  fn score(&self, speech: &[f32]) -> Option<f32> {
    if speech.len() == speaker::MIN_SPEECH {
      return None;
    }
    Some(if self.0.fetch_add(1, Ordering::SeqCst) == 0 { 0.8 } else { 0.05 })
  }
}

async fn say(gate: &mut Gate) {
  let loud: Vec<u8> = (0..speaker::RATE as usize / 10)
    .flat_map(|i| (((i as f32 * 0.4).sin() * 8000.0) as i16).to_le_bytes())
    .collect();
  let audio = json!({"realtimeInput": {"audio": {"data": BASE64.encode(loud)}}});
  let mut frames = vec![json!({"realtimeInput": {"activityStart": {}}})];
  frames.extend(std::iter::repeat_n(audio, 20));
  frames.push(json!({"realtimeInput": {"activityEnd": {}}}));
  for frame in frames {
    gate.take(Message::Text(frame.to_string())).await;
  }
}

/// A person's utterance and another voice's, through a gate built from the settings. Answers the bytes that left for
/// transcription, and what the judge then read.
async fn a_dropped_utterance(talk: &str, enable_passenger_words: bool) -> (usize, String) {
  let bytes = Arc::new(AtomicUsize::new(0));
  let voice: VoiceSettings = serde_json::from_value(json!({
    "default_backend": "gemini",
    "backends": {"gemini": {"label": "G", "model": "m", "endpoint": "wss://synthetic.invalid",
      "credential": "synthetic.api_key"}},
  }))
  .unwrap();
  assert!(protocol_spec("gemini").is_some());
  let home = tempfile::tempdir().unwrap();
  let credentials = charliebot_core::credentials::load_credentials_form(home.path()).unwrap();
  let trial = settings("unused".into(), enable_passenger_words);
  let words = passenger_transcriber(&trial, &Heard(bytes.clone()), &voice, &credentials).unwrap();
  let scorer = Arc::new(PersonThenOther(AtomicUsize::new(0)));
  let mut gate = Gate::new(scorer, talk_state(talk)).with_passenger_words(words);
  say(&mut gate).await;
  say(&mut gate).await;
  for _ in 0..20 {
    tokio::task::yield_now().await;
  }
  let (mut judge, asked) = model(200, "OTHER").await;
  judge.enable_passenger_words = enable_passenger_words;
  judge_question(&judge, "k", "r", &question(talk)).await;
  let read = asked.lock().unwrap().body.clone();
  (bytes.load(Ordering::SeqCst), read)
}

// One test for both settings: the talk state is one for the process.
#[tokio::test]
async fn a_dropped_utterance_leaves_the_host_only_with_passenger_words_on() {
  let log = LogCapture::default();
  let _capture = log.install();
  let (bytes, read) = a_dropped_utterance("off", false).await;
  assert_eq!(bytes, 0);
  assert!(!read.contains("passenger words"));

  let (bytes, read) = a_dropped_utterance("on", true).await;
  assert_eq!(bytes, 20 * speaker::RATE as usize / 10 * 2);
  assert!(read.contains("passenger words"));
  assert!(!log.text().contains("passenger words"), "the log holds words");
}
