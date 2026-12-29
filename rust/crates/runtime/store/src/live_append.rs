//! The appends that feed a session's live aggregator without waiting for a cold build, and the catch-up that publishes a
//! built aggregator.
//!
//! A build reads the log, feeds the events it read, and then publishes its aggregator under the session's event lock
//! after it feeds the events appended since its read. An append holds the same lock from its write to its announce. So
//! an append lands either before the catch-up, which feeds it, or after the publish, which its announce feeds.

use std::sync::Arc;

use charliebot_core::event_types;
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::aggregator::MessageAggregator;
use crate::aggregator_hold;
use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::history_version::ChatHistoryVersion;
use crate::live_load::LoadedHistory;
use crate::lock::lock;
use crate::{ControlGuard, Store, StoreError, StoreResult};

/// Append `event` if the history still matches `expected`, then feed it to the session's live aggregator. The caller
/// holds the control lock: the append's data sync defers to the guard's [`crate::ControlGuard::release`], so the lock is
/// not held across the fsync.
///
/// Without a live aggregator, the event's own frames go to the session's subscribers and a build starts in the
/// background, so the caller does not wait for a cold build. A subscriber can then receive the message twice, and the
/// page keeps the first one of each message id.
pub async fn append_and_announce_if_history_unchanged_locked<F>(
  store: &Arc<Store>,
  guard: &ControlGuard,
  session_id: &str,
  event: Value,
  expected: &ChatHistoryVersion,
  is_relevant: F,
) -> StoreResult<Option<ChatEvent>>
where
  F: FnMut(&ChatEvent) -> bool,
{
  let _event_guard = store.event_lock(session_id).await;
  let Some(mut event) = store.append_chat_event_if_history_unchanged_locked(
    guard,
    session_id,
    event,
    expected,
    is_relevant,
  )?
  else {
    return Ok(None);
  };
  store.stamp_event_index(session_id, &mut event)?;
  match store.live_aggregator(session_id) {
    Some(aggregator) => store.feed_and_broadcast(session_id, &event, &aggregator).await?,
    None => {
      // The build may read the event from the log as history, which it publishes to no one.
      store.broadcast_alone(session_id, &event).await?;
      start_aggregator_build(store, session_id);
    }
  }
  Ok(Some(event))
}

/// Announce `event`, which the caller appended under the control lock. `live_epoch` is the answer that
/// [`Store::live_aggregator_epoch`] gave before the append.
///
/// With a live aggregator, the aggregator feeds the event. Without one, the caller does not wait for a cold build,
/// which reads the whole live log: the event's own frames go to the session's subscribers. A build starts in the
/// background for a user message, and for another input only over a warm event cache; a cold cache leaves that build to
/// the next caller that primes the aggregator. The build reads the event from the log, so a subscriber can receive its message twice, and the page keeps the first
/// one of each message id.
pub async fn announce_without_cold_build(
  store: &Arc<Store>,
  session_id: &str,
  event: &ChatEvent,
  live_epoch: Option<u64>,
) -> StoreResult<()> {
  if let Some(epoch) = live_epoch {
    return store.announce_appended_event(session_id, event, epoch).await;
  }
  let (_event_guard, history) = store
    .event_lock_with_history(session_id, |store| store.live_aggregator(session_id).is_some())
    .await?;
  let mut event = event.clone();
  store.stamp_event_index(session_id, &mut event)?;
  if let Some(aggregator) = store.live_aggregator(session_id)
    && !store.build_fed(session_id, &event, &history.expect("a live aggregator keeps the history"))
  {
    return store.feed_and_broadcast(session_id, &event, &aggregator).await;
  }
  store.broadcast_alone(session_id, &event).await?;
  // A user send has a page watching, and the running turn's appends reach it only through a live aggregator.
  let watched = event.get("type").and_then(CompactValue::as_str) == Some(event_types::USER);
  if store.live_aggregator(session_id).is_none()
    && (watched || store.holds_cached_history(session_id))
  {
    start_aggregator_build(store, session_id);
  }
  Ok(())
}

/// Build the session's aggregator in the background, unless the running task holds builds. The build is not awaited.
fn start_aggregator_build(store: &Arc<Store>, session_id: &str) {
  if aggregator_hold::builds_held() {
    return;
  }
  let store = Arc::clone(store);
  let session_id = session_id.to_string();
  tokio::spawn(async move {
    if let Err(error) = store.prime_aggregator(&session_id).await {
      tracing::error!(session = %session_id, error = %error, "background aggregator build failed");
    }
  });
}

impl Store {
  /// The epoch of the session's live aggregator, or `None` without one. A caller reads it before an append, for
  /// [`announce_without_cold_build`].
  pub fn live_aggregator_epoch(&self, session_id: &str) -> Option<u64> {
    let epoch = self.epoch(session_id);
    self.live_aggregator(session_id).map(|_| epoch)
  }

  /// Send the frames of one stamped event to the session's subscribers, without the session's live aggregator.
  async fn broadcast_alone(&self, session_id: &str, event: &ChatEvent) -> StoreResult<()> {
    let index = event[event_types::EVENT_INDEX]
      .as_u64()
      .expect("the event is stamped with its index") as usize;
    let deltas = self.new_message_aggregator(0, true).feed_at_absolute(event, index)?;
    self.broadcast_deltas(session_id, &event.to_value(), index, deltas).await
  }

  /// Whether the build that published the session's live aggregator fed `event`: the event's place in the live log is
  /// below the events that the build had fed at its publish. The caller holds the event lock.
  fn build_fed(&self, session_id: &str, event: &ChatEvent, history: &LoadedHistory) -> bool {
    let position = history.events.iter().rposition(|stored| stored.get("id") == event.get("id"));
    let fed = lock(&self.session_events.build_fed_events, "build fed events mutex")
      .get(session_id)
      .copied();
    position.zip(fed).is_some_and(|(position, fed)| position < fed)
  }

  /// The session's event lock, with its cached history when `needed` answers true under the lock. A cold history loads
  /// while the lock is free, so no append waits for the lock across a whole-log read.
  pub(crate) async fn event_lock_with_history(
    &self,
    session_id: &str,
    needed: impl Fn(&Self) -> bool,
  ) -> StoreResult<(OwnedMutexGuard<()>, Option<LoadedHistory>)> {
    loop {
      let guard = self.event_lock(session_id).await;
      if !needed(self) {
        return Ok((guard, None));
      }
      if let Some(history) = self.cached_history(session_id) {
        return Ok((guard, Some(history)));
      }
      drop(guard);
      self.load_chat_events_shared_async(session_id).await?;
    }
  }

  /// Feed the log's events from position `loaded` on into `aggregator`, then publish it as the session's live aggregator.
  ///
  /// Returns `None` when the epoch moved during the build, so the caller starts the build again.
  pub(crate) async fn catch_up_and_publish(
    &self,
    session_id: &str,
    epoch: u64,
    loaded: usize,
    mut aggregator: MessageAggregator,
  ) -> StoreResult<Option<Arc<Mutex<MessageAggregator>>>> {
    let (_event_guard, history) = self.event_lock_with_history(session_id, |_| true).await?;
    if self.epoch(session_id) != epoch {
      return Ok(None);
    }
    let LoadedHistory { events, indices, .. } = history.expect("the history was asked for above");
    if events.len() < loaded {
      return Err(StoreError::new(format!(
        "the chat log of {session_id} shrank during its aggregator build"
      )));
    }
    for (position, event) in events.iter().enumerate().skip(loaded) {
      // The cache's parallel index vec names each event's absolute index; a blank or malformed line leaves a
      // gap a position cannot see.
      let index =
        indices.get(position).copied().expect("the index vec runs parallel to the events");
      let event = event.to_value();
      let deltas = aggregator.feed_at_absolute(&event, index)?;
      self.broadcast_deltas(session_id, &event, index, deltas).await?;
    }
    let aggregator = Arc::new(Mutex::new(aggregator));
    lock(&self.session_events.build_fed_events, "build fed events mutex")
      .insert(session_id.to_string(), events.len());
    self
      .session_events
      .aggregators
      .lock()
      .expect("aggregator map mutex is not poisoned")
      .insert(session_id.to_string(), Arc::clone(&aggregator));
    Ok(Some(aggregator))
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::{Arc, Mutex as StdMutex, mpsc};
  use std::time::Duration;

  use serde_json::json;

  use super::{announce_without_cold_build, append_and_announce_if_history_unchanged_locked};
  use crate::hooks::{EventRenderer, RuntimeEventHooks};
  use crate::store::test_support::make_test_store_with_runtime;
  use crate::streaming::session_channel;
  use crate::{Store, StoreResult};

  /// Renderers for two test event types. A `gate_event` holds the first aggregator feed that reaches it until the test
  /// releases it, and a `counted_event` counts each feed that reaches it.
  struct GateHooks {
    reached: StdMutex<mpsc::Sender<()>>,
    release: Arc<StdMutex<Option<mpsc::Receiver<()>>>>,
    counted: Arc<AtomicUsize>,
  }

  impl RuntimeEventHooks for GateHooks {
    fn copy_on_fork(
      &self,
      _parent_dir: &std::path::Path,
      _child_dir: &std::path::Path,
    ) -> StoreResult<()> {
      Ok(())
    }

    fn is_operator_sender(&self, _platform: &str, _sender: &str) -> StoreResult<bool> {
      Ok(false)
    }

    fn event_renderers(&self) -> StoreResult<Vec<(String, Arc<dyn EventRenderer>)>> {
      let reached = self.reached.lock().unwrap().clone();
      let release = Arc::clone(&self.release);
      let gate: Arc<dyn EventRenderer> = Arc::new(move |_: &serde_json::Value| {
        if let Some(release) = release.lock().unwrap().take() {
          reached.send(()).unwrap();
          release.recv().unwrap();
        }
        Ok(None)
      });
      let counted = Arc::clone(&self.counted);
      let count: Arc<dyn EventRenderer> = Arc::new(move |_: &serde_json::Value| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(None)
      });
      Ok(vec![("gate_event".to_string(), gate), ("counted_event".to_string(), count)])
    }

    fn mark_sidebar_dirty(&self, _session_id: &str) {}

    fn drop_session_runtime_state(&self, _session_id: &str) {}
  }

  /// A store whose session `cold` holds a log that ends in the gate event, and no aggregator yet.
  struct Gated {
    store: Arc<Store>,
    _home: tempfile::TempDir,
    reached: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    counted: Arc<AtomicUsize>,
  }

  async fn gated_store() -> Gated {
    let (reached_tx, reached) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let counted = Arc::new(AtomicUsize::new(0));
    let hooks = GateHooks {
      reached: StdMutex::new(reached_tx),
      release: Arc::new(StdMutex::new(Some(release_rx))),
      counted: Arc::clone(&counted),
    };
    let (home, store) = make_test_store_with_runtime(Arc::new(hooks));
    store.append_chat_event("cold", json!({"type": "user", "content": "seed"})).await.unwrap();
    store.append_chat_event("cold", json!({"type": "gate_event"})).await.unwrap();
    Gated { store: Arc::new(store), _home: home, reached, release, counted }
  }

  /// Append `event` to the session `cold` under the control lock, with no history change since the version read.
  async fn append_unchanged(store: &Arc<Store>, event: serde_json::Value) {
    let guard = store.control_lock().await;
    let version = store.chat_history_version_sync("cold").unwrap();
    append_and_announce_if_history_unchanged_locked(store, &guard, "cold", event, &version, |_| {
      true
    })
    .await
    .unwrap()
    .expect("the append lands while nothing else changed the history");
    guard.release().await.unwrap();
  }

  /// Append one `counted_event` to the session `cold` through the live append path, as a reply post does.
  async fn append_counted(store: &Arc<Store>) {
    append_unchanged(store, json!({"type": "counted_event"})).await;
  }

  /// Start the cold build of `cold` and wait until it is held at the gate event.
  async fn held_build(gated: &Gated) -> tokio::task::JoinHandle<crate::StoreResult<()>> {
    let store = Arc::clone(&gated.store);
    let build = tokio::spawn(async move { store.prime_aggregator("cold").await.map(|_| ()) });
    gated
      .reached
      .recv_timeout(Duration::from_secs(10))
      .expect("the cold build reaches the gate event");
    build
  }

  /// A reply that the append path stores while a cold build is held in its feed must not wait for that build. On the
  /// base commit the reply's append waits on the build's init lock, so the post waits for the whole cold build.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn an_append_does_not_wait_for_a_cold_aggregator_build() {
    let gated = gated_store().await;
    let build = held_build(&gated).await;

    let appended = tokio::time::timeout(
      Duration::from_secs(5),
      gated.store.persist_and_broadcast("cold", json!({"type": "user", "content": "reply"})),
    )
    .await;
    gated.release.send(()).unwrap();
    build.await.unwrap().unwrap();

    appended.expect("the append returns while the cold build is held").unwrap();
  }

  /// An append on the reply path to a session with no cached events and no aggregator reaches an open page. The event is
  /// a user message, which the store renders without the web reply feature's hooks.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn a_reply_over_a_cold_cache_reaches_the_subscriber() {
    let gated = gated_store().await;
    let store = &gated.store;
    // The build stays held at the gate event, so only the append itself can send the frame.
    let mut subscriber = store.subscribe(&session_channel("cold"));
    assert!(!store.holds_cached_history("cold"));
    append_unchanged(store, json!({"type": "user", "content": "reply words"})).await;

    let frame = tokio::time::timeout(Duration::from_secs(5), subscriber.recv())
      .await
      .expect("the append sends the reply's frame")
      .unwrap();
    assert!(frame.contains("reply words"), "{frame}");
    gated.release.send(()).unwrap();
  }

  /// An append that lands while a cold build is held renders its own frames at once and reaches the aggregator once,
  /// by the build's catch-up. An append after the publish is fed once, by its own live feed.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn each_append_is_fed_once_whether_it_lands_during_the_build_or_after_it() {
    let gated = gated_store().await;
    let build = held_build(&gated).await;

    append_counted(&gated.store).await;
    gated.release.send(()).unwrap();
    build.await.unwrap().unwrap();
    assert_eq!(
      gated.counted.load(Ordering::SeqCst),
      2,
      "the append's own frames, then the catch-up that feeds the append that landed in the build"
    );
    assert!(gated.store.live_aggregator("cold").is_some(), "the build publishes its aggregator");

    append_counted(&gated.store).await;
    assert_eq!(
      gated.counted.load(Ordering::SeqCst),
      3,
      "the live feed takes the append after the publish once"
    );
  }

  /// A send to a session without an aggregator is announced while the cold build still reads the log, and its message
  /// reaches the subscriber.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn an_announce_without_an_aggregator_does_not_wait_for_the_cold_build() {
    let gated = gated_store().await;
    let store = &gated.store;
    let mut subscriber = store.subscribe(&session_channel("cold"));
    assert_eq!(store.live_aggregator_epoch("cold"), None);
    let event = store
      .append_chat_event("cold", json!({"type": "user", "content": "sent words"}))
      .await
      .unwrap();

    store.clear_chat_events_cache("cold");
    announce_without_cold_build(store, "cold", &event, None).await.unwrap();
    gated
      .reached
      .recv_timeout(Duration::from_secs(10))
      .expect("the announce starts the cold build");
    assert!(
      store.live_aggregator("cold").is_none(),
      "the build is held, so the announce did not wait for it"
    );
    let frame = subscriber.recv().await.unwrap();
    assert!(frame.contains("sent words"), "{frame}");
    gated.release.send(()).unwrap();
  }

  /// A build can read a send's event from the log between its append and its announce. The announce tells that event
  /// from one that the build did not read, so it feeds the aggregator each event once.
  #[tokio::test]
  async fn a_published_build_names_the_events_it_fed() {
    let gated = gated_store().await;
    let store = &gated.store;
    gated.release.send(()).unwrap();
    let append =
      async || store.append_chat_event("cold", json!({"type": "counted_event"})).await.unwrap();
    let read_by_build = append().await;
    store.prime_aggregator("cold").await.unwrap();
    let after_build = append().await;
    assert!(store.build_fed("cold", &read_by_build, &store.cached_history("cold").unwrap()));
    assert!(!store.build_fed("cold", &after_build, &store.cached_history("cold").unwrap()));
  }
}
