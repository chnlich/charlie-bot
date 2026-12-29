use charliebot_core::off_worker::off_worker;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard};

use charliebot_core::event_types;

use crate::aggregator::MessageAggregator;
use crate::aggregator_hold;
use crate::chat_event_type::UnnamedPass;
use crate::control::ControlGuard;
use crate::event_types::ChatEvent;
use crate::lock::lock;
use crate::metadata::{HAS_UNREAD, SessionMetadata, UtcDateTime};
use crate::projection::MessageProjection;
use crate::streaming::{self, SocketHandle, Subscription};
use crate::{Store, StoreError, StoreResult};

const AGGREGATOR_INIT_SLICE_EVENTS: usize = 256;

impl Store {
  /// Append an event. A session with an open aggregator folds the event and broadcasts it; a session without one
  /// takes the append alone, as [`Store::announce_appended_event`] skips it, and builds no aggregator.
  pub async fn persist_and_broadcast(
    &self,
    session_id: &str,
    event: Value,
  ) -> StoreResult<ChatEvent> {
    let _event_guard = self.event_lock(session_id).await;
    // A build inserts its aggregator under this same event lock, after it feeds the events appended since its
    // snapshot. So no build can insert between this check and the append.
    let (event, aggregator) = {
      let mut event = self.append_chat_event(session_id, event).await?;
      self.stamp_event_index(session_id, &mut event)?;
      (event, self.live_aggregator(session_id))
    };
    if let Some(aggregator) = aggregator {
      self.feed_and_broadcast(session_id, &event, &aggregator).await?;
    }
    Ok(event)
  }

  /// [`Store::persist_and_broadcast`] while the caller holds the control lock: the append's data sync defers to the
  /// guard's [`ControlGuard::release`], so the lock is not held across the fsync.
  pub async fn persist_and_broadcast_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    event: Value,
  ) -> StoreResult<ChatEvent> {
    let _event_guard = self.event_lock(session_id).await;
    let (event, aggregator) = {
      let mut event = self.append_chat_event_locked(guard, session_id, event)?;
      self.stamp_event_index(session_id, &mut event)?;
      (event, self.live_aggregator(session_id))
    };
    if let Some(aggregator) = aggregator {
      self.feed_and_broadcast(session_id, &event, &aggregator).await?;
    }
    Ok(event)
  }

  /// Ensure the live aggregator is caught up before a caller appends under the control lock. In a task that holds
  /// aggregator builds ([`crate::aggregator_hold`]), a session without an aggregator gets none.
  pub async fn prime_aggregator(&self, session_id: &str) -> StoreResult<u64> {
    if !aggregator_hold::builds_held() {
      self.get_or_init_aggregator(session_id).await?;
    }
    Ok(self.epoch(session_id))
  }

  /// Fold the session's node state before a caller takes the control lock, so the same read under the lock answers from
  /// the memo while the log is unchanged. A session with a cold event cache folds its fact checkpoint, or scans its log
  /// without parsing chat content, and the cache stays cold: a send must not wait for a parse of the whole log.
  pub fn warm_node_state(&self, session_id: &str) -> StoreResult<()> {
    let _ = self.node_state(session_id)?;
    Ok(())
  }

  /// Announce an event that was appended before this call.
  pub async fn announce_appended_event(
    &self,
    session_id: &str,
    event: &ChatEvent,
    epoch: u64,
  ) -> StoreResult<()> {
    let _event_guard = self.event_lock(session_id).await;
    let aggregator = {
      let aggregators =
        self.session_events.aggregators.lock().expect("aggregator map mutex is not poisoned");
      aggregators.get(session_id).cloned()
    };
    let Some(aggregator) = aggregator else {
      tracing::debug!(session_id, event_type = ?event.get("type"), "announce skipped without live aggregator");
      return Ok(());
    };
    if self.epoch(session_id) != epoch {
      tracing::debug!(session_id, event_type = ?event.get("type"), "announce skipped after aggregator rebuild");
      return Ok(());
    }
    let mut event = event.clone();
    self.stamp_event_index(session_id, &mut event)?;
    self.feed_and_broadcast(session_id, &event, &aggregator).await
  }

  /// Broadcast one frame on the session channel without persisting it.
  pub async fn broadcast_only(&self, session_id: &str, frame: Value) -> StoreResult<()> {
    self.broadcast(&streaming::session_channel(session_id), frame).await
  }

  /// Broadcast a session-scoped event on the shared sidebar channel.
  pub async fn broadcast_sidebar(
    &self,
    session_id: &str,
    event_type: &str,
    fields: Map<String, Value>,
  ) -> StoreResult<()> {
    let mut frame = Map::new();
    frame.insert("type".to_string(), json!(event_type));
    frame.insert("session_id".to_string(), json!(session_id));
    frame.extend(fields);
    self.broadcast(streaming::SIDEBAR_CHANNEL, Value::Object(frame)).await
  }

  /// Notify sidebar subscribers that one task-tree fact changed. The frame names only the session: its readers refetch
  /// the row, and the fact's kind has no reader.
  pub async fn broadcast_task_tree_changed(&self, session_id: &str) -> StoreResult<()> {
    self.send_tree_change(session_id)
  }

  fn send_tree_change(&self, session_id: &str) -> StoreResult<()> {
    self.streaming_manager.broadcast_now(
      streaming::SIDEBAR_CHANNEL,
      json!({"type": event_types::TASK_TREE_CHANGED, "session_id": session_id}),
    )
  }

  /// Best-effort sidebar notification for one node's durable task fact. Call it after the fact is durable: a failure is
  /// logged and never fails the write.
  pub async fn notify_task_tree_changed(&self, session_id: &str) {
    self.notify_tree_change(session_id);
  }

  pub(crate) fn notify_tree_change(&self, session_id: &str) {
    if let Err(error) = self.send_tree_change(session_id) {
      tracing::error!(session_id, %error, "task_tree_changed_broadcast_failed");
    }
  }

  /// Broadcast a frame on any named channel.
  pub async fn broadcast(&self, channel: &str, frame: Value) -> StoreResult<()> {
    self.streaming_manager.broadcast(channel, frame).await
  }

  /// Subscribe to any channel, including the shared sidebar channel.
  pub fn subscribe(&self, channel: &str) -> Subscription {
    self.streaming_manager.subscribe(channel)
  }

  /// Remove one subscriber from its channel.
  pub fn unsubscribe(&self, subscription: &mut Subscription) {
    self.streaming_manager.unsubscribe(subscription);
  }

  /// Register one open WebSocket, so that the shutdown closes it.
  pub fn register_socket(&self) -> SocketHandle {
    self.streaming_manager.register_socket()
  }

  /// Discard pending stream deltas, then close every registered WebSocket and wait for each close frame.
  pub async fn close_subscribers(&self) {
    self.streaming_manager.close_all().await;
  }

  /// Subscribe to one session's channel and run `load` under the session's event lock. The read and every
  /// append-broadcast pair of the same session are ordered. An event is either wholly before the subscription or wholly
  /// after it, never both. The catch-up replay carries an event that comes before the subscription, and the
  /// subscription itself carries one that comes after. `persist_and_broadcast` holds the same lock across its append
  /// and its broadcast, so a reader that runs under the lock cannot see an event twice.
  pub async fn subscribe_session_before_load<T, F, Fut>(
    &self,
    session_id: &str,
    load: F,
  ) -> (Subscription, T)
  where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
  {
    let _event_guard = self.event_lock(session_id).await;
    let subscription = self.subscribe(&streaming::session_channel(session_id));
    let loaded = load().await;
    (subscription, loaded)
  }

  /// Build a message aggregator with the event renderers registered for this store.
  pub fn new_message_aggregator(
    &self,
    event_index_offset: usize,
    emit_stream_deltas: bool,
  ) -> MessageAggregator {
    MessageAggregator::with_renderers(
      event_index_offset,
      emit_stream_deltas,
      self.event_renderers.clone(),
      self.config().backends.clone(),
    )
  }

  /// Return the memoized message projection for an unarchived session.
  pub fn get_message_projection(
    &self,
    session_id: &str,
  ) -> StoreResult<Option<Arc<MessageProjection>>> {
    let archive_offset = self.read_archive_offset(session_id)?;
    if archive_offset != 0 {
      return Ok(None);
    }
    let (live, indices) = self.load_chat_events_shared_indexed_sync(session_id)?;
    let mut cache =
      self.session_events.projections.lock().expect("projection cache mutex is not poisoned");
    if let Some(cached) = cache.get(session_id)
      && cached.event_count() == live.len()
    {
      return Ok(Some(cached));
    }
    let cached = cache.get(session_id);
    let projection = match cached {
      Some(cached) if live.len() >= cached.event_count() => {
        let fed = cached.event_count();
        cached.advanced(&live[fed..], Some(&indices[fed..]))?
      }
      _ => MessageProjection::new(
        live.as_slice(),
        Some(indices.as_slice()),
        0,
        self.event_renderers.clone(),
        self.config().backends.clone(),
      )?,
    };
    let projection = Arc::new(projection);
    cache.store(session_id, Arc::clone(&projection));
    Ok(Some(projection))
  }

  /// Drop the cached events, live aggregator, projection, and feature-owned runtime state.
  pub fn drop_session_runtime_state(&self, session_id: &str) {
    self.clear_chat_events_cache(session_id);
    self.drop_session_slots(session_id);
    self
      .session_events
      .aggregators
      .lock()
      .expect("aggregator map mutex is not poisoned")
      .remove(session_id);
    lock(&self.session_events.build_fed_events, "build fed events mutex").remove(session_id);
    self
      .session_events
      .init_locks
      .lock()
      .expect("aggregator lock map mutex is not poisoned")
      .remove(session_id);
    self
      .session_events
      .event_locks
      .lock()
      .expect("event lock map mutex is not poisoned")
      .remove(session_id);
    let mut epochs =
      self.session_events.epochs.lock().expect("aggregator epoch mutex is not poisoned");
    let epoch = epochs.entry(session_id.to_string()).or_default();
    *epoch += 1;
    drop(epochs);
    self
      .session_events
      .projections
      .lock()
      .expect("projection cache mutex is not poisoned")
      .remove(session_id);
    self.runtime_hooks.drop_session_runtime_state(session_id);
  }

  /// Persist synthesized compaction events for compact-boundary and compact-failure input events.
  pub async fn handle_compaction_event(
    &self,
    session_id: &str,
    event: &Value,
  ) -> StoreResult<Option<ChatEvent>> {
    if event.get("type").and_then(Value::as_str) != Some("system") {
      return Ok(None);
    }
    let subtype = event.get("subtype").and_then(Value::as_str);
    if subtype == Some(event_types::COMPACT_BOUNDARY) {
      let metadata = event.get(event_types::COMPACT_METADATA).cloned().unwrap_or_else(|| json!({}));
      let metadata = metadata
        .as_object()
        .ok_or_else(|| StoreError::new("compact_metadata must be an object"))?;
      let trigger = metadata.get("trigger").cloned().unwrap_or_else(|| json!("unknown"));
      tracing::info!(
        session_id,
        trigger = ?trigger,
        pre_tokens = ?metadata.get(event_types::COMPACT_PRE_TOKENS),
        post_tokens = ?metadata.get(event_types::COMPACT_POST_TOKENS),
        "{}",
        event_types::CC_CONTEXT_COMPACTED_EVENT
      );
      return self
        .persist_and_broadcast(
          session_id,
          json!({"type": event_types::CONTEXT_COMPACTED, "trigger": trigger, event_types::COMPACT_METADATA: metadata}),
        )
        .await
        .map(Some);
    }
    if subtype == Some("status")
      && event.get(event_types::COMPACT_RESULT).and_then(Value::as_str) == Some("failed")
    {
      let error = event.get(event_types::COMPACT_ERROR).cloned().unwrap_or(Value::Null);
      tracing::info!(session_id, error = ?error, "{}", event_types::CC_CONTEXT_COMPACT_FAILED_EVENT);
      return self
        .persist_and_broadcast(
          session_id,
          json!({"type": event_types::CONTEXT_COMPACT_FAILED, "error": error}),
        )
        .await
        .map(Some);
    }
    Ok(None)
  }

  pub(crate) async fn feed_and_broadcast(
    &self,
    session_id: &str,
    event: &ChatEvent,
    aggregator: &Arc<Mutex<MessageAggregator>>,
  ) -> StoreResult<()> {
    let index =
      event.get(event_types::EVENT_INDEX).and_then(|value| value.as_u64()).ok_or_else(|| {
        StoreError::new("feed_and_broadcast needs an event stamped with event_index")
      })?;
    let deltas = aggregator.lock().await.feed_at_absolute(event, index as usize)?;
    self.broadcast_deltas(session_id, &event.to_value(), index as usize, deltas).await
  }

  /// Broadcast the frames that one fed event produced on the session channel.
  pub(crate) async fn broadcast_deltas(
    &self,
    session_id: &str,
    event: &Value,
    index: usize,
    deltas: Vec<Value>,
  ) -> StoreResult<()> {
    let channel = streaming::session_channel(session_id);
    for frame in streaming::socket_frames(event, index, deltas)? {
      self.broadcast(&channel, frame).await?;
    }
    Ok(())
  }

  /// The session's live aggregator, if one has been built and not dropped.
  pub(crate) fn live_aggregator(&self, session_id: &str) -> Option<Arc<Mutex<MessageAggregator>>> {
    self
      .session_events
      .aggregators
      .lock()
      .expect("aggregator map mutex is not poisoned")
      .get(session_id)
      .cloned()
  }

  async fn get_or_init_aggregator(
    &self,
    session_id: &str,
  ) -> StoreResult<Arc<Mutex<MessageAggregator>>> {
    if let Some(aggregator) = self.live_aggregator(session_id) {
      return Ok(aggregator);
    }
    loop {
      let epoch = self.epoch(session_id);
      let lock = async_lock_for(&self.session_events.init_locks, session_id);
      let _init_guard = lock.lock().await;
      if let Some(aggregator) = self
        .session_events
        .aggregators
        .lock()
        .expect("aggregator map mutex is not poisoned")
        .get(session_id)
        .cloned()
      {
        return Ok(aggregator);
      }
      // The full history read runs through the async store call.
      let (events, indices) = self.load_chat_events_shared_async(session_id).await?;
      let archive_offset = self.read_archive_offset(session_id)?;
      let mut aggregator = self.new_message_aggregator(archive_offset, false);
      // One pass covers the whole history load, so each unnamed stored name is logged once for the load.
      let mut unnamed = UnnamedPass::new("session_history_replay");
      let mut dropped = false;
      let mut start = 0;
      while start < events.len() {
        let end = (start + AGGREGATOR_INIT_SLICE_EVENTS).min(events.len());
        off_worker(|| -> StoreResult<()> {
          for (local, event) in events[start..end].iter().enumerate() {
            // Cached events carry no stamp; the parallel index vec names each event's absolute index, which the
            // feed reads back out of the value form.
            let mut value = event.to_value();
            let index =
              *indices.get(start + local).expect("the index vec runs parallel to the events");
            if let Some(object) = value.as_object_mut() {
              object.insert(event_types::EVENT_INDEX.to_string(), Value::from(index));
            }
            aggregator.feed_in_pass(&value, &mut unnamed)?;
          }
          Ok(())
        })?;
        start = end;
        tokio::task::yield_now().await;
        if self.epoch(session_id) != epoch {
          dropped = true;
          break;
        }
      }
      if dropped || self.epoch(session_id) != epoch {
        self.clear_chat_events_cache(session_id);
        continue;
      }
      aggregator.set_emit_stream_deltas(true);
      aggregator.set_omit_streamed_content(true);
      match self.catch_up_and_publish(session_id, epoch, events.len(), aggregator).await? {
        Some(aggregator) => return Ok(aggregator),
        None => {
          self.clear_chat_events_cache(session_id);
          continue;
        }
      }
    }
  }

  pub(crate) fn stamp_event_index(
    &self,
    session_id: &str,
    event: &mut ChatEvent,
  ) -> StoreResult<()> {
    if !event.is_object() {
      return Err(StoreError::new("chat event must be a JSON object"));
    }
    // An append stamps its event with the line's index as it lands. A later announce of that same event keeps the
    // stamp: recounting here would name the log's newest line, not this event's.
    if event.get(event_types::EVENT_INDEX).is_some() {
      return Ok(());
    }
    let count = self.get_chat_event_count_sync(session_id)?;
    let index = count
      .checked_sub(1)
      .ok_or_else(|| StoreError::new("cannot index an empty chat event log"))?;
    event.insert(event_types::EVENT_INDEX, json!(index));
    Ok(())
  }

  pub(crate) fn epoch(&self, session_id: &str) -> u64 {
    *self
      .session_events
      .epochs
      .lock()
      .expect("aggregator epoch mutex is not poisoned")
      .get(session_id)
      .unwrap_or(&0)
  }

  /// The session's event lock. Each append-and-broadcast, subscription and recycle holds it, so they run in order.
  pub(crate) async fn event_lock(&self, session_id: &str) -> OwnedMutexGuard<()> {
    let lock = async_lock_for(&self.session_events.event_locks, session_id);
    lock.lock_owned().await
  }

  /// Clear the unread flag and advance the session's seen position, without changing activity time. The sidebar is
  /// notified only when the unread flag flips. `seen_seq` is the event index of the newest chat event the page had
  /// rendered at the read; the stored position only moves forward, so a lower report keeps it. A report that changes
  /// neither the flag nor the position writes nothing.
  pub async fn mark_read_seen(
    &self,
    session_id: &str,
    seen_seq: Option<u64>,
  ) -> StoreResult<Option<SessionMetadata>> {
    let (meta, cleared_unread) = {
      let _guard = self.lock_for(session_id).await;
      let Some(mut meta) = self.read_metadata_fresh(session_id)? else { return Ok(None) };
      let cleared_unread = meta.has_unread;
      let mut changed = false;
      if cleared_unread {
        meta.has_unread = false;
        changed = true;
      }
      if let Some(seq) = seen_seq
        && meta.last_seen_seq.is_none_or(|stored| seq > stored)
      {
        meta.last_seen_seq = Some(seq);
        changed = true;
      }
      if !changed {
        return Ok(Some(meta));
      }
      self.save_metadata_locked(&mut meta, false)?;
      self.invalidate_tree_index_session(session_id);
      (self.read_metadata_fresh(session_id)?, cleared_unread)
    };
    let Some(meta) = meta else { return Ok(None) };
    if cleared_unread {
      let mut fields = Map::new();
      fields.insert(HAS_UNREAD.to_string(), Value::Bool(false));
      self
        .broadcast_sidebar(session_id, charliebot_core::event_types::UNREAD_CHANGED, fields)
        .await?;
    }
    Ok(Some(meta))
  }

  /// Stamp the time the user last viewed the session: an open that landed, or the leave of one that stayed
  /// open. Unread state, the seen position and activity time stay untouched, so a view never moves `updated_at`
  /// or clears content the owed-read rule still holds. A view within a minute of the stored one writes nothing:
  /// the quiet fold's day-scale clock cannot tell the two apart, and a switch pair would otherwise write twice.
  pub async fn record_viewed(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    let _guard = self.lock_for(session_id).await;
    let Some(mut meta) = self.read_metadata_fresh(session_id)? else { return Ok(None) };
    let now = UtcDateTime::now();
    let recent = meta.last_viewed_at.is_some_and(|seen| {
      (now.into_inner().unix_timestamp() - seen.into_inner().unix_timestamp()).abs() < 60
    });
    if recent {
      return Ok(Some(meta));
    }
    meta.last_viewed_at = Some(now);
    self.save_metadata_locked(&mut meta, false)?;
    self.refresh_tree_index_input(session_id)?;
    self.read_metadata_fresh(session_id)
  }
}

fn async_lock_for(
  locks: &StdMutex<HashMap<String, Arc<Mutex<()>>>>,
  session_id: &str,
) -> Arc<Mutex<()>> {
  Arc::clone(
    locks
      .lock()
      .expect("session event lock map mutex is not poisoned")
      .entry(session_id.to_string())
      .or_insert_with(|| Arc::new(Mutex::new(()))),
  )
}

#[cfg(test)]
#[path = "session_events_tests.rs"]
mod tests;
