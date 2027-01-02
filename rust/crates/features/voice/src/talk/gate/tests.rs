use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};

use serde_json::Value;

use super::*;
use crate::talk::speaker;

/// Answers the scores of the decisions in order, and `None` once they run out. The early question, on
/// [`speaker::MIN_SPEECH`] exactly, gets `early`.
#[derive(Default)]
struct Scores {
  answers: Mutex<Vec<Option<f32>>>,
  asked: AtomicUsize,
  early: Option<f32>,
}

impl Scorer for Scores {
  fn score(&self, speech: &[f32]) -> Option<f32> {
    if speech.len() == speaker::MIN_SPEECH {
      return self.early;
    }
    self.asked.fetch_add(1, Ordering::SeqCst);
    let mut answers = self.answers.lock().unwrap();
    if answers.is_empty() { None } else { answers.remove(0) }
  }
}

const PERSON: Option<f32> = Some(0.8);
const OTHER: Option<f32> = Some(0.05);

fn gate(answers: &[Option<f32>]) -> Gate {
  Gate::new(scorer(answers), Arc::default())
}

fn text(value: &Value) -> Message {
  Message::Text(value.to_string())
}

fn mark(name: &str) -> Message {
  text(&serde_json::json!({"realtimeInput": {name: {}}}))
}

/// 100 ms of a loud tone, numbered by its pitch so the order of frames shows.
fn audio(number: usize) -> Message {
  let bytes: Vec<u8> = (0..speaker::RATE as usize / 10)
    .map(|i| (i as f32 * (0.3 + number as f32 * 0.01)).sin() * 8000.0)
    .flat_map(|sample| (sample as i16).to_le_bytes())
    .collect();
  text(&serde_json::json!({"realtimeInput": {"audio": {"data": BASE64.encode(bytes)}}}))
}

fn frames(tenths: usize) -> Vec<Message> {
  let mut all = vec![mark("activityStart")];
  all.extend((0..tenths).map(audio));
  all.push(mark("activityEnd"));
  all
}

/// Sends one utterance through: what reached the service, and whether it was dropped.
async fn say(gate: &mut Gate, tenths: usize) -> (Vec<Message>, bool) {
  let (mut sent, mut dropped) = (Vec::new(), false);
  for frame in frames(tenths) {
    let step = gate.take(frame).await;
    sent.extend(step.send);
    dropped |= step.dropped;
  }
  (sent, dropped)
}

#[tokio::test]
async fn another_voice_sends_no_frame_and_the_person_passes_whole_and_in_order() {
  let mut gate = gate(&[PERSON, OTHER, PERSON]);
  assert_eq!(say(&mut gate, 20).await, (frames(20), false));
  assert_eq!(say(&mut gate, 20).await, (Vec::new(), true));
  // Right after a drop the person's utterance reaches the service as the page sent it, as it does with the gate off.
  assert_eq!(say(&mut gate, 20).await, (frames(20), false));
}

#[tokio::test]
async fn an_utterance_under_one_second_passes_unscored() {
  let mut gate = gate(&[PERSON, OTHER]);
  say(&mut gate, 20).await;
  assert_eq!(say(&mut gate, 9).await, (frames(9), false));
  assert!(say(&mut gate, 12).await.1, "the score was kept for the utterance over 1 s");
}

#[tokio::test]
async fn the_first_utterance_of_a_talk_passes_and_no_score_passes_everything() {
  let mut first = gate(&[OTHER, OTHER]);
  assert_eq!(say(&mut first, 20).await, (frames(20), false));
  assert_eq!(say(&mut first, 20).await, (frames(20), false), "nothing has matched");
  let mut failing = gate(&[PERSON]);
  say(&mut failing, 20).await;
  for _ in 0..3 {
    assert_eq!(say(&mut failing, 20).await, (frames(20), false));
  }
}

#[tokio::test]
async fn a_missing_model_or_profile_passes_everything() {
  let home = tempfile::tempdir().unwrap();
  let scorer = HostScorer { home: home.path().to_path_buf() };
  let speech = vec![0.1; speaker::RATE as usize];
  assert_eq!(scorer.score(&speech), None, "no profile");
  profile::write(home.path(), &[1.0; speaker::DIMENSIONS]).unwrap();
  assert_eq!(scorer.score(&speech), None, "no model");
}

// The clock is paused: the slow scorer holds its thread until the test drops `release`, and the
// test moves the clock past the bound itself.
#[tokio::test(start_paused = true)]
async fn a_slow_scorer_passes_and_a_panicking_one_too() {
  struct Bad(Option<Mutex<Receiver<()>>>);
  impl Scorer for Bad {
    fn score(&self, _: &[f32]) -> Option<f32> {
      let _ = self.0.as_ref().expect("the scorer fails").lock().unwrap().recv();
      OTHER
    }
  }
  let (release, held) = mpsc::channel();
  for scorer in [Bad(Some(Mutex::new(held))), Bad(None)] {
    let talk: Arc<Mutex<TalkState>> = Arc::default();
    talk.lock().unwrap().matched = true;
    let mut gate = Gate::new(Arc::new(scorer), talk);
    let saying = say(&mut gate, 20);
    tokio::pin!(saying);
    // Both the early question and the decision wait out the bound.
    let said = loop {
      tokio::select! {
        biased;
        said = &mut saying => break said,
        () = tokio::time::advance(SCORE_BOUND * 2) => {}
      }
    };
    assert_eq!(said, (frames(20), false));
  }
  drop(release);
}

#[tokio::test]
async fn three_drops_in_a_row_open_the_gate_and_a_match_between_them_does_not() {
  let mut gate = gate(&[PERSON, OTHER, OTHER, PERSON, OTHER, OTHER, OTHER, OTHER]);
  say(&mut gate, 20).await;
  let mut dropped = Vec::new();
  for _ in 0..6 {
    dropped.push(say(&mut gate, 20).await.1);
  }
  assert_eq!(dropped, [true, true, false, true, true, true]);
  assert_eq!(say(&mut gate, 20).await, (frames(20), false), "the gate stays open");
}

#[tokio::test]
async fn a_match_while_the_gate_is_open_closes_it_again() {
  let mut gate = gate(&[PERSON, OTHER, OTHER, OTHER, PERSON, OTHER]);
  say(&mut gate, 20).await;
  for _ in 0..3 {
    assert!(say(&mut gate, 20).await.1, "another voice drops");
  }
  assert_eq!(say(&mut gate, 20).await, (frames(20), false), "the person's voice passes");
  assert!(say(&mut gate, 20).await.1, "the gate drops the next other voice");
}

#[tokio::test]
async fn an_open_gate_passes_until_a_match() {
  let mut gate = gate(&[PERSON, OTHER, OTHER, OTHER, OTHER, OTHER]);
  say(&mut gate, 20).await;
  for _ in 0..3 {
    assert!(say(&mut gate, 20).await.1);
  }
  for _ in 0..2 {
    assert_eq!(say(&mut gate, 20).await, (frames(20), false), "no match has come");
  }
}

/// The frames of an utterance whose connection is lost before its end mark.
async fn cut_off(gate: &mut Gate, tenths: usize) -> bool {
  let mut dropped = false;
  for frame in frames(tenths).into_iter().take(tenths + 1) {
    dropped |= gate.take(frame).await.dropped;
  }
  dropped
}

fn scorer(answers: &[Option<f32>]) -> Arc<Scores> {
  Arc::new(Scores { answers: Mutex::new(answers.to_vec()), ..Scores::default() })
}

#[tokio::test]
async fn a_dropped_utterance_sent_again_on_a_new_relay_is_dropped_unscored() {
  // The drop that opens the gate, too.
  for drops_before in [0, 2] {
    let talk: Arc<Mutex<TalkState>> = Arc::default();
    talk.lock().unwrap().matched = true;
    talk.lock().unwrap().dropped_in_row = drops_before;
    let scores = scorer(&[OTHER]);
    let mut first = Gate::new(scores.clone(), talk.clone());
    assert!(cut_off(&mut first, 20).await);
    let mut next = Gate::new(scores.clone(), talk.clone());
    assert_eq!(say(&mut next, 20).await, (Vec::new(), true));
    assert_eq!(scores.asked.load(Ordering::SeqCst), 1);
    assert_eq!(talk.lock().unwrap().dropped_in_row, drops_before + 1, "counted once");
    assert_eq!(
      say(&mut next, 25).await,
      (frames(25), false),
      "another utterance passes when nothing scores it"
    );
  }
}

#[tokio::test]
async fn a_match_lasts_when_its_relay_ends_before_the_next_utterance() {
  let talk: Arc<Mutex<TalkState>> = Arc::default();
  let scores = scorer(&[PERSON, OTHER]);
  let mut first = Gate::new(scores.clone(), talk.clone());
  say(&mut first, 20).await;
  drop(first);
  for _ in 0..200 {
    if talk.lock().unwrap().matched {
      break;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  let mut next = Gate::new(scores, talk);
  assert_eq!(say(&mut next, 20).await, (Vec::new(), true));
}

#[tokio::test]
async fn a_frame_that_is_no_speech_passes_during_a_dropped_utterance() {
  let mut gate = gate(&[PERSON, OTHER]);
  say(&mut gate, 20).await;
  gate.take(mark("activityStart")).await;
  let instruction = text(&serde_json::json!({"clientContent": {"turns": []}}));
  assert_eq!(gate.take(instruction.clone()).await.send, [instruction]);
}

/// Feeds an utterance of `tenths` to a gate of a talk with a match, and answers how many tenths of audio had arrived
/// when the gate first sent or dropped anything (`None`: at the end mark), with what it sent and dropped.
async fn decided_at(
  early: Option<f32>,
  answer: Option<f32>,
  tenths: usize,
) -> (Option<usize>, Vec<Message>, bool) {
  let scores = Scores { answers: Mutex::new(vec![answer]), early, ..Scores::default() };
  let talk: Arc<Mutex<TalkState>> = Arc::default();
  talk.lock().unwrap().matched = true;
  let mut gate = Gate::new(Arc::new(scores), talk);
  let (mut at, mut sent, mut dropped) = (None, Vec::new(), false);
  for (number, frame) in frames(tenths).into_iter().enumerate() {
    let step = gate.take(frame).await;
    if at.is_none() && (step.dropped || !step.send.is_empty()) && number <= tenths {
      at = Some(number);
    }
    sent.extend(step.send);
    dropped |= step.dropped;
  }
  (at, sent, dropped)
}

#[tokio::test]
async fn a_clear_match_goes_after_one_second_of_speech_and_a_middling_or_low_one_waits() {
  let sure = Some(speaker::SURE);
  assert_eq!(decided_at(sure, OTHER, 20).await, (Some(10), frames(20), false));
  let middling = Some((speaker::SURE + speaker::THRESHOLD) / 2.0);
  assert_eq!(decided_at(middling, PERSON, 20).await, (Some(15), frames(20), false));
  assert_eq!(decided_at(OTHER, PERSON, 20).await, (Some(15), frames(20), false));
  assert_eq!(decided_at(OTHER, OTHER, 20).await, (Some(15), Vec::new(), true));
  assert_eq!(decided_at(None, OTHER, 20).await, (Some(15), Vec::new(), true));
}

#[test]
fn speech_heard_in_parts_is_the_speech_of_the_whole() {
  let samples: Vec<f32> = (0..speaker::RATE as usize * 3)
    .map(|i| {
      if (i / 5000) % 3 == 0 { 0.0 } else { (i as f32 * 0.3).sin() * (i % 9000) as f32 / 9000.0 }
    })
    .collect();
  let mut heard = Heard::default();
  for (part, length) in samples.chunks(341).zip((1..).map(|n| n * 341)) {
    heard.push(part);
    assert_eq!(heard.speech_len(), speaker::speech(&samples[..length.min(samples.len())]).len());
  }
  assert_eq!(heard.speech(), speaker::speech(&samples));
}
