//! `POST /api/voice/talk/trial/judge`: whom the driver's utterance is for, after another voice spoke
//! (`voice.talk.trial.judge`). The page asks while it holds the front's answer (talk-trial-judge.js), and a small text
//! model answers by the rules of `prompts/talk_judge.md`. Every doubt is the talk's: an error, a refusal, a slow or
//! empty answer. A first call with no verdict after 800 ms gets one identical second call; the first verdict wins and
//! both calls share the bound. The log holds the verdict, its time, whether a second call went out and why it fell
//! back, and no words. With passenger words on, the relay's gate transcribes the dropped utterance through
//! [`passenger_transcriber`] and the judge reads its text.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_compat::{http_client, responses, routing::post_only};
use charliebot_core::credentials::Credentials;
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_services::FeatureContext;
use charliebot_tasks::prompts::prompt_doc_path;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use super::block::{JudgeSettings, TrialSettings};
use super::gate::{Transcriber, known_talk};
use super::settings::trial_of;
use crate::config::VoiceSettings;
use crate::recording::{RecordingBackend, RecordingBackendFactory, VOICE_CHUNK_SAMPLES};

pub(crate) const JUDGE_PATH: &str = "/api/voice/talk/trial/judge";
const RULES: &str = "talk_judge.md";
/// The page waits 1.0 s from the moment the answer could sound, which may be a while after the call starts.
const CALL_BOUND: Duration = Duration::from_millis(2_500);
/// A first call with no verdict after this gets one identical second call beside it.
const SECOND_CALL_AFTER: Duration = Duration::from_millis(800);
/// The most calls one question sends.
const MAX_CALLS: usize = 2;
/// The judge answers one word; `low` was the fastest effort whose verdicts held.
const REASONING_EFFORT: &str = "low";
const MAX_TOKENS: u32 = 200;

struct Passengers {
  backend: Box<dyn RecordingBackend>,
  vocabulary: Vec<String>,
  languages: Vec<String>,
}

impl Transcriber for Arc<Passengers> {
  fn transcribe(&self, pcm: Vec<u8>) -> BoxFuture<'static, Result<String, String>> {
    let this = Arc::clone(self);
    Box::pin(async move {
      let chunks = pcm.chunks(VOICE_CHUNK_SAMPLES * 2).map(<[u8]>::to_vec).collect();
      this.backend.transcribe(chunks, &this.vocabulary, &this.languages).await
    })
  }
}

/// What transcribes a dropped utterance: the default voice backend, and only with passenger words on.
pub(super) fn passenger_transcriber(
  trial: &TrialSettings,
  factory: &dyn RecordingBackendFactory,
  voice: &VoiceSettings,
  credentials: &Credentials,
) -> Result<Option<Arc<dyn Transcriber>>, String> {
  if !trial.judge.as_ref().is_some_and(|judge| judge.enable_passenger_words) {
    return Ok(None);
  }
  let backend = factory.build(voice.backend(voice.default_backend_id()?)?, credentials);
  if let Some(reason) = backend.unavailable_reason() {
    return Err(format!("the default voice backend is unavailable: {reason}"));
  }
  let (vocabulary, languages) = (voice.vocabulary.clone(), voice.languages.clone());
  Ok(Some(Arc::new(Arc::new(Passengers { backend, vocabulary, languages }))))
}

#[derive(Deserialize)]
struct Line {
  driver: String,
  talk: String,
}

#[derive(Deserialize)]
struct Question {
  /// The talk's name at the relay.
  talk: String,
  /// The page's number of the utterance, the same each time it is asked about again.
  utterance: u64,
  /// The seconds from the passenger's words to the utterance.
  since: f64,
  words: String,
  history: Vec<Line>,
}

/// The question as the judge reads it.
fn content(question: &Question, passenger: Option<&str>) -> String {
  let mut history: Vec<String> = Vec::new();
  for line in &question.history {
    let talk = if line.talk.is_empty() { "（没出声）" } else { &line.talk };
    history.push(format!("司机：{}\n助手：{talk}", line.driver));
  }
  let history = if history.is_empty() { "（还没有）".to_string() } else { history.join("\n") };
  let mut text =
    format!("之前司机和助手的对话：\n{history}\n\n乘客大约 {} 秒前说过话。", question.since);
  if let Some(passenger) = passenger {
    text.push_str(&format!("\n乘客刚才说的是：“{passenger}”"));
  }
  text.push_str(&format!("\n司机现在说：“{}”", question.words));
  text
}

/// The verdict in the model's answer: `true` for another person.
fn verdict_of(answer: &str) -> Option<bool> {
  let upper = answer.to_ascii_uppercase();
  match (upper.find("OTHER"), upper.find("TALK")) {
    (Some(other), talk) => Some(talk.is_none_or(|talk| other < talk)),
    (None, Some(_)) => Some(false),
    (None, None) => None,
  }
}

/// One call to the judge's model: `true` for another person, or why there is no verdict.
async fn call(
  judge: &JudgeSettings,
  key: &str,
  rules: &str,
  content: &str,
) -> Result<bool, String> {
  let body = json!({
    "model": judge.model,
    "messages": [{"role": "system", "content": rules}, {"role": "user", "content": content}],
    "max_tokens": MAX_TOKENS,
    "temperature": 0,
    "reasoning_effort": REASONING_EFFORT,
  });
  let client = http_client::shared_client().map_err(|_| "error".to_string())?;
  let mut request =
    client.post(&judge.endpoint).bearer_auth(key).header("content-type", APPLICATION_JSON);
  if let Some(tags) = judge.litellm_tags.as_deref() {
    request = request.header("x-litellm-tags", tags);
  }
  let response = request.body(body.to_string()).send().await.map_err(|_| "error".to_string())?;
  if !response.status().is_success() {
    return Err(format!("http_{}", response.status().as_u16()));
  }
  let text = response.text().await.map_err(|_| "error".to_string())?;
  let reply: Value = serde_json::from_str(&text).map_err(|_| "error".to_string())?;
  let answer = reply["choices"][0]["message"]["content"].as_str().unwrap_or_default();
  verdict_of(answer).ok_or_else(|| "no_verdict".to_string())
}

/// What the race saw: a call's answer, the moment for the next call, or the bound.
enum Event {
  Answer(Result<bool, String>),
  Next,
  Bound,
}

/// A question's verdict, and whether a second call went out.
async fn ask(
  judge: &JudgeSettings,
  key: &str,
  rules: &str,
  content: &str,
) -> (Result<bool, String>, bool) {
  first_verdict(|| call(judge, key, rules, content)).await
}

/// The verdict of one `call`, and whether a second one went out. The first call answers, or the second identical call
/// when the first has no verdict within [`SECOND_CALL_AFTER`] or ends without one sooner; the first verdict wins and
/// [`CALL_BOUND`] covers both calls together.
async fn first_verdict<F, Fut>(call: F) -> (Result<bool, String>, bool)
where
  F: Fn() -> Fut,
  Fut: Future<Output = Result<bool, String>>,
{
  let mut calls = FuturesUnordered::new();
  calls.push(call());
  let mut sent = 1;
  let retry = tokio::time::sleep(SECOND_CALL_AFTER);
  let bound = tokio::time::sleep(CALL_BOUND);
  tokio::pin!(retry);
  tokio::pin!(bound);
  loop {
    let event = tokio::select! {
      out = calls.next(), if !calls.is_empty() => Event::Answer(out.expect("a call is pending")),
      _ = &mut retry, if sent == 1 => Event::Next,
      _ = &mut bound => Event::Bound,
    };
    match event {
      Event::Answer(Ok(verdict)) => return (Ok(verdict), sent > 1),
      Event::Answer(Err(reason)) => {
        if sent < MAX_CALLS {
          calls.push(call());
          sent += 1;
        } else if calls.is_empty() {
          return (Err(reason), sent > 1);
        }
      }
      Event::Next => {
        calls.push(call());
        sent += 1;
      }
      Event::Bound => return (Err("timeout".to_string()), sent > 1),
    }
  }
}

/// The verdict and, when it is a fallback, why; and whether a second call went out.
async fn judge_question(
  judge: &JudgeSettings,
  key: &str,
  rules: &str,
  question: &Question,
) -> (bool, Option<String>, bool) {
  if question.words.trim().is_empty() {
    return (false, Some("empty_words".to_string()), false);
  }
  let passenger =
    judge.enable_passenger_words.then(|| known_talk(&question.talk)).flatten().and_then(|talk| {
      talk.lock().expect("the talk state lock").passenger_words(question.utterance)
    });
  let (answer, second) = ask(judge, key, rules, &content(question, passenger.as_deref())).await;
  match answer {
    Ok(other) => (other, None, second),
    Err(reason) => (false, Some(reason), second),
  }
}

async fn post_judge(
  State(features): State<Arc<FeatureContext>>,
  Json(question): Json<Question>,
) -> Response {
  let answer =
    |status: StatusCode, message: String| responses::fast_json(status, &json!({"error": message}));
  let trial = match features.config.get() {
    Ok(cfg) => trial_of(&cfg),
    Err(error) => return answer(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
  };
  let Some(TrialSettings { judge: Some(judge), credential, enable_speaker_gate: true, .. }) = trial
  else {
    return StatusCode::NOT_FOUND.into_response();
  };
  let key = match features.credentials.get() {
    Ok(credentials) => {
      credentials.require(&credential.section, &credential.field).map_err(|error| error.to_string())
    }
    Err(error) => Err(error.to_string()),
  };
  let path = features.services.repo_root.served_path(&prompt_doc_path(RULES));
  let rules =
    std::fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()));
  let (key, rules) = match (key, rules) {
    (Ok(key), Ok(rules)) => (key, rules),
    (Err(message), _) | (_, Err(message)) => {
      return answer(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
  };
  let asked = Instant::now();
  let (other, fallback, second) = judge_question(&judge, &key, rules.trim_end(), &question).await;
  let verdict = if other { "other" } else { "talk" };
  let ms = asked.elapsed().as_millis() as u64;
  tracing::info!(target: VOICE_LOG_TARGET, verdict, ms, fallback = fallback.as_deref(), second, "talk_judge");
  responses::fast_json(StatusCode::OK, &json!({"verdict": verdict, "fallback": fallback}))
}

pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new().route(JUDGE_PATH, post_only(post_judge)).with_state(Arc::clone(features))
}

pub(crate) fn matches(path: &str) -> bool {
  path == JUDGE_PATH
}

#[cfg(test)]
mod tests;
