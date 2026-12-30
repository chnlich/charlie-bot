//! An elone of the listening session that runs while a chat message is on its way in. Each case holds the intake at one
//! point, runs the elone there, and reads where the messages and the wake ended up.

use std::sync::Arc;

use charliebot_tasks::session_archive::{interleave, point};
use serde_json::{Value, json};
use tokio::sync::oneshot::{self, Receiver};

use crate::channel_harness::{ChannelHome, read_points};
use crate::platforms::slack::listener_intake::{catch_up_session, handle_message};
use crate::platforms::slack::slack_listener::handle_app_mention;
use crate::platforms::slack::test_support::{FakeApi, Home, recent_ts};
use crate::platforms::slack::thread_contract::SLACK;
use crate::thread_base::armed_follow_triggers;

const TEAM: &str = "T_TEST";
const CHANNEL: &str = "CONE";

/// A home whose session `session_id` listens to the channel, or to the thread that starts at `root`.
async fn listening(api: &FakeApi, session_id: &str, root: Option<&str>) -> Arc<Home> {
  let home = Home::with_api(api);
  home.plain_session(session_id).await;
  let key = match root {
    Some(root) => format!("{TEAM}-{CHANNEL}-{root}"),
    None => format!("{TEAM}-{CHANNEL}"),
  };
  let points = match root {
    Some(root) => read_points(root, Some(root)),
    None => read_points("", None),
  };
  home.listen(&SLACK, &key, session_id, "Slack place", points).await;
  Arc::new(home)
}

fn message(ts: &str, root: Option<&str>, text: &str) -> Value {
  let mut event =
    json!({"type": "message", "channel": CHANNEL, "user": "U_ALLOWED", "ts": ts, "text": text});
  if let Some(root) = root {
    event["thread_ts"] = json!(root);
  }
  event
}

/// Elone `session_id` when the intake reaches `at`. The receiver answers the successor's id.
fn elone_at(home: &Arc<Home>, at: &'static str, session_id: &str) -> Receiver<String> {
  let (done, successor) = oneshot::channel();
  let (home, source) = (Arc::clone(home), session_id.to_string());
  interleave::hold(at, session_id, move || {
    Box::pin(async move {
      let next = home.elone_all(&source).await;
      done.send(next).expect("the test reads the successor");
    })
  });
  successor
}

/// Each text is stored once in the successor and no longer waits in the source, and the successor alone has the wake:
/// its armed batch, or a run that was handed the message.
async fn assert_successor_has(home: &ChannelHome, source: &str, next: &str, texts: &[&str]) {
  let dispatch = &home.handles.tasks.dispatch;
  assert_eq!(dispatch.pending_inputs(source).expect("the source's inputs").len(), 0);
  for text in texts {
    let stored = home
      .events(next)
      .iter()
      .filter(|event| event["content"].as_str().is_some_and(|content| content.ends_with(text)))
      .count();
    assert_eq!(stored, 1, "{text} is stored once in the successor");
  }
  let wakes = |id| armed_follow_triggers(&SLACK, &home.features, id);
  assert_eq!(wakes(source).await.expect("the source's wakes").len(), 0);
  assert_eq!(wakes(next).await.expect("the successor's wakes").len(), 1);
  assert!(home.launches().iter().all(|(id, _)| id != source), "the source starts no run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_before_a_live_messages_wake_leaves_it_to_the_successor() {
  let api = FakeApi::start(&[]).await;
  let home = listening(&api, "s-live", None).await;
  let successor = elone_at(&home, point::FOLLOW_STORED, "s-live");

  let event = message(&recent_ts(1), None, "hello");
  handle_message(&event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let next = successor.await.expect("the elone ran");
  assert_successor_has(&home, "s-live", &next, &["hello"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_before_a_mentions_round_leaves_it_to_the_successor() {
  let api = FakeApi::start(&[]).await;
  let home = listening(&api, "s-mention", None).await;
  // The mention's own wake runs on a task of its own, and reaches the successor's admission after the elone.
  let (woke, wake) = oneshot::channel();
  let (done, successor) = oneshot::channel();
  let eloning = Arc::clone(&home);
  interleave::hold(point::FOLLOW_STORED, "s-mention", move || {
    Box::pin(async move {
      let next = eloning.elone_all("s-mention").await;
      interleave::hold(point::INPUT_BEFORE_ADMISSION, &next, move || {
        Box::pin(async move { woke.send(()).expect("the test waits for the wake") })
      });
      done.send(next).expect("the test reads the successor");
    })
  });

  let ts = recent_ts(1);
  let mention = json!({
    "type": "app_mention", "user": "U_ALLOWED", "channel": CHANNEL, "ts": ts, "text": "<@U_BOT> hello",
  });
  api.set_thread_messages(vec![mention.clone()]);
  handle_app_mention(&mention, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let next = successor.await.expect("the elone ran");
  wake.await.expect("the mention wakes the successor");
  // The admission queued for the control lock ahead of this take.
  home.features.store.control_lock().await.release().await.expect("the lock releases");
  assert_successor_has(&home, "s-mention", &next, &["hello"]).await;
}

/// Where a catch-up meets the elone: between a message's admission and its store, and between its store and the wake.
const CATCH_UP_POINTS: [&str; 2] = [point::FOLLOW_BEFORE_ADMISSION, point::FOLLOW_STORED];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_inside_a_thread_catch_up_takes_the_rest_of_the_batch() {
  for (index, at) in CATCH_UP_POINTS.into_iter().enumerate() {
    let session_id = format!("s-thread-{index}");
    let api = FakeApi::start(&[]).await;
    let (root, first, second) = (recent_ts(1), recent_ts(2), recent_ts(3));
    let home = listening(&api, &session_id, Some(&root)).await;
    api.set_thread_messages(vec![
      json!({"ts": root, "user": "U_OTHER", "text": "root words"}),
      message(&first, Some(&root), "first"),
      message(&second, Some(&root), "second"),
    ]);
    let successor = elone_at(&home, at, &session_id);

    catch_up_session(&home.handles, &session_id, "reopen-request").await.expect("the catch-up");

    let next = successor.await.expect("the elone ran");
    assert_successor_has(&home, &session_id, &next, &["first", "second"]).await;
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_inside_a_channel_catch_up_takes_the_rest_of_the_batch() {
  for (index, at) in CATCH_UP_POINTS.into_iter().enumerate() {
    let session_id = format!("s-channel-{index}");
    let api = FakeApi::start(&[]).await;
    let home = listening(&api, &session_id, None).await;
    api.set_channel_history(vec![
      message(&recent_ts(1), None, "first"),
      message(&recent_ts(2), None, "second"),
    ]);
    let successor = elone_at(&home, at, &session_id);

    catch_up_session(&home.handles, &session_id, "reopen-request").await.expect("the catch-up");

    let next = successor.await.expect("the elone ran");
    assert_successor_has(&home, &session_id, &next, &["first", "second"]).await;
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_before_a_reopening_messages_wake_leaves_it_to_the_successor() {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  home.archived_under_archived_parent("s-reopen").await;
  let (root, ts) = (recent_ts(1), recent_ts(2));
  let key = format!("{TEAM}-{CHANNEL}-{root}");
  home.listen(&SLACK, &key, "s-reopen", "Slack thread", read_points(&root, Some(&root))).await;
  let home = Arc::new(home);
  let event = message(&ts, Some(&root), "hello");
  api.set_thread_messages(vec![event.clone()]);
  let successor = elone_at(&home, point::FOLLOW_STORED, "s-reopen");

  handle_message(&event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let next = successor.await.expect("the elone ran");
  assert_successor_has(&home, "s-reopen", &next, &["hello"]).await;
}
