//! The live chat history's serialized append and its optional snapshot check.

use charliebot_core::off_worker::off_worker;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::append_sync::SyncTicket;
use crate::chat_event_type::ChatEventType;
use crate::chat_events::append_event_unsynced;
use crate::compact::CompactValue;
use crate::control::ControlGuard;
use crate::event_types::ChatEvent;
use crate::history_change::HistoryChangeCheck;
use crate::history_version::ChatHistoryVersion;
use crate::hold_timing::Step;
use crate::lock::lock;
use crate::metadata::UtcDateTime;
use crate::read_memos::{FileSignature, ends_with_newline, file_signature, stamped_file_signature};
use crate::{Store, StoreError, StoreResult};

tokio::task_local! {
  /// Set while [`Store::defer_append_syncs`] runs: the holder's release waits the syncs.
  static DEFER_SYNC: ();
}

pub(crate) enum Stamp<'a> {
  Now,
  Skip,
  AfterRelease(&'a mut Option<(File, crate::read_memos::StampedSignature, usize)>),
}

impl Store {
  /// Append an admitted message. Call the returned function after releasing the control guard.
  /// On a cold cache the file and byte limit pin this line even across later appends or a recycle.
  pub async fn append_input<'a>(
    &'a self,
    guard: &ControlGuard,
    session_id: &'a str,
    mut event: Value,
  ) -> StoreResult<impl FnOnce() -> StoreResult<ChatEvent> + use<'a>> {
    self.require_control_guard(guard)?;
    let mut prefix = None;
    let (mut appended, _) = self
      .append_chat_event_checked(session_id, &mut event, Stamp::AfterRelease(&mut prefix), |_| {
        Ok(true)
      })?
      .expect("an unguarded append always writes");
    self.notify_task_tree_changed(session_id).await;
    Ok(move || {
      if let Some((file, stamp, offset)) = prefix {
        let path = self.chat_events_path(session_id);
        charliebot_core::read_tally::note(&path);
        let index = off_worker(|| self.line_index_for_file(&path, stamp, file))?;
        let line = offset + index.count - 1;
        appended.insert(charliebot_core::event_types::EVENT_INDEX, Value::from(line));
      }
      Ok(appended)
    })
  }

  /// Append one event, injecting its id and an ISO 8601 timestamp when absent. The event's data sync runs after the
  /// write; the call returns once that sync completed, so an acknowledged append is durable.
  pub async fn append_chat_event(
    &self,
    session_id: &str,
    mut event: Value,
  ) -> StoreResult<ChatEvent> {
    let (event, ticket) = self
      .append_chat_event_checked(session_id, &mut event, Stamp::Now, |_| Ok(true))?
      .expect("an unguarded append always writes");
    self.wait_append_sync(ticket)?;
    Ok(event)
  }

  /// Run `appends` under the caller's guard with the data sync of each append deferred to
  /// [`ControlGuard::release`], as the `_locked` appends defer theirs. It serves an append that goes through a caller's
  /// callback; the caller releases the guard before it reports success.
  pub async fn defer_append_syncs<F: Future>(
    &self,
    guard: &ControlGuard,
    appends: F,
  ) -> StoreResult<F::Output> {
    self.require_control_guard(guard)?;
    Ok(DEFER_SYNC.scope((), appends).await)
  }

  /// Append one event while the caller holds the tree-wide control lock. The call returns before the line is on disk,
  /// so the lock is not held across the fsync; the caller releases the guard with [`ControlGuard::release`] before it
  /// reports success.
  pub fn append_chat_event_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    mut event: Value,
  ) -> StoreResult<ChatEvent> {
    self.require_control_guard(guard)?;
    let (event, _) = self
      .append_chat_event_checked(session_id, &mut event, Stamp::Now, |_| Ok(true))?
      .expect("an unguarded append always writes");
    Ok(event)
  }

  /// [`Store::append_chat_event_locked`], unless a relevant event landed since `expected`. Events that `is_relevant`
  /// rejects may land in between; the check runs under the same event-cache lock as the append, so another live-log
  /// append cannot land between them.
  pub fn append_chat_event_if_history_unchanged_locked<F>(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    mut event: Value,
    expected: &ChatHistoryVersion,
    is_relevant: F,
  ) -> StoreResult<Option<ChatEvent>>
  where
    F: FnMut(&ChatEvent) -> bool,
  {
    self.require_control_guard(guard)?;
    let appended = self.append_chat_event_checked(session_id, &mut event, Stamp::Now, |store| {
      let check = store.check_history_change_since_sync(session_id, expected, is_relevant)?;
      Ok(matches!(check, HistoryChangeCheck::Unchanged(_)))
    })?;
    Ok(appended.map(|(event, _)| event))
  }

  /// Wait for a deferred append's data sync off the async workers, as the write's own sync used to run.
  pub(crate) fn wait_append_sync(&self, ticket: SyncTicket) -> StoreResult<()> {
    if DEFER_SYNC.try_with(|()| ()).is_ok() {
      return Ok(());
    }
    off_worker(|| ticket.wait()).map_err(|error| StoreError::new(error.to_string()))
  }

  /// Append under the session's event-cache lock, after `admit` approves the history under that same lock. The line's
  /// data sync defers to the returned [`SyncTicket`]; the caller owns its wait. With `Stamp::Skip`, an append with no
  /// cached events leaves the returned event without its index and reads no log.
  pub(crate) fn append_chat_event_checked(
    &self,
    session_id: &str,
    event: &mut Value,
    stamp: Stamp<'_>,
    admit: impl FnOnce(&Self) -> StoreResult<bool>,
  ) -> StoreResult<Option<(ChatEvent, SyncTicket)>> {
    off_worker(|| -> StoreResult<Option<(ChatEvent, SyncTicket)>> {
      let _step = self.hold_step(Step::EventAppend);
      let object =
        event.as_object_mut().ok_or_else(|| StoreError::new("chat event must be a JSON object"))?;
      if !object.contains_key("id") {
        object.insert("id".to_string(), Value::String(Uuid::new_v4().to_string()));
      }
      let cache_entry = self.events_cache_entry(session_id);
      let mut cache = lock(&cache_entry, "session event cache mutex");
      if !admit(self)? {
        return Ok(None);
      }
      // Stamped after the lock and the admission, so only the write lies between a line's time and the line: a reader
      // that follows many logs by time counts on that.
      if let Some(object) = event.as_object_mut()
        && !object.contains_key("timestamp")
      {
        object
          .insert("timestamp".to_string(), Value::String(UtcDateTime::now().to_isoformat_text()));
      }
      let path = self.chat_events_path(session_id);
      #[cfg(any(test, feature = "write-faults"))]
      self.fail_chat_append(session_id, event, &path)?;
      let before = file_signature(&path)?.map(|(_, signature)| signature);
      // The write runs under the session's event-cache lock and the file's sync write lock, so tickets on this path
      // are in file order. Its fsync defers to the returned ticket.
      let appended = self.append_syncs.append(&path, || append_event_unsynced(&path, event));
      // The count moves after every attempt: an append whose sync fails can still have written its line.
      self.note_history_change();
      let (line_bytes, ticket) = appended?;
      self.record_appended_line_count(&path, before, line_bytes)?;
      let mut compact = ChatEvent::from_value(event);
      let mut cached_events = None;
      if let Some(cached) = cache.as_mut() {
        // The append just took the line `next_event_index` names. The cache's parallel index vec records it while
        // the cached event itself stays in stored form, so fact folds keep sharing the one payload.
        let index = cached.next_event_index;
        cached.next_event_index += 1;
        Arc::make_mut(&mut cached.events).push(Arc::new(compact.clone()));
        Arc::make_mut(&mut cached.indices).push(index);
        self
          .run_facts_memo
          .lock_off_worker("run facts memo mutex")
          .refresh_events(&cached.identity, Arc::clone(&cached.events));
        cached_events = Some(cached.events.len());
        // The returned event carries the stamp the announce paths read; only the cached copy stays unstamped.
        let mut stamped = compact.clone();
        stamped.insert(charliebot_core::event_types::EVENT_INDEX, Value::from(index));
        compact = stamped;
      }
      if let Some(events) = cached_events {
        self.cached_events_changed(session_id, events);
      }
      if cached_events.is_none() && !matches!(stamp, Stamp::Skip) {
        let offset = self.read_archive_offset(session_id)?;
        let signature = crate::read_memos::stamped_signature_of(&path)
          .map_err(|error| crate::path_error(&path, error))?;
        if let Stamp::AfterRelease(prefix) = stamp {
          let file = File::open(&path).map_err(|error| crate::path_error(&path, error))?;
          *prefix = Some((file, signature, offset));
        } else {
          let total = offset + self.count_chat_event_lines(&path, signature)?;
          compact.insert(
            charliebot_core::event_types::EVENT_INDEX,
            Value::from(total.saturating_sub(1)),
          );
        }
      }
      drop(cache);
      let kind = compact.get("type").and_then(CompactValue::as_str);
      // A web reply or web status that links the session's own page marks it for the page search's session index.
      if matches!(ChatEventType::of(kind), ChatEventType::WebReply | ChatEventType::WebStatus) {
        self.note_artifact_page_delivery(session_id, &compact);
      }
      if !self.note_tree_state_event(session_id, kind) {
        self.refresh_tree_index_input(session_id)?;
      }
      // A click on a Waiting on you item, or a page answer that closes one, moves the row's waiting flag, which the
      // next sidebar poll reads from a fresh probe. Every other append leaves the flag where it is.
      if matches!(
        kind,
        Some(charliebot_core::event_types::USER | charliebot_core::event_types::DRAFT_SENT)
      ) && (!crate::waiting_clicks::status_waiting_clicks(&compact, session_id)?.is_empty()
        || !crate::waiting_clicks::answered_item_clicks(&compact)?.is_empty())
      {
        crate::sidebar_state::mark_sidebar_dirty(session_id);
        self.notify_tree_change(session_id);
      }
      Ok(Some((compact, ticket)))
    })
  }

  /// Record the count this append makes while the memo still names the file version it grew. The record is kept only for
  /// a settled signature (see `StatSignatureMemo::record_settled`). The clock is read after the write, so the append's
  /// own signature is settled only when the thread stalls for a settled window between the write and that read, as a
  /// loaded host can. Normally the stat lands in the append's own tick, the memo keeps no entry, and the next count
  /// reads the log.
  pub(crate) fn record_appended_line_count(
    &self,
    path: &Path,
    before: Option<FileSignature>,
    line_bytes: usize,
  ) -> StoreResult<()> {
    let Some(before) = before else { return Ok(()) };
    let Some((held_signature, mut index)) =
      lock(&self.event_read_caches, "event read cache mutex").count.held(&path.to_path_buf())
    else {
      return Ok(());
    };
    if held_signature != before {
      return Ok(());
    }
    let Some((_, after)) = stamped_file_signature(path)? else { return Ok(()) };
    if after.signature.size != before.size.saturating_add(line_bytes as u64) {
      return Ok(());
    }
    let separator = u64::from(!ends_with_newline(path, before.size)?);
    index.record_append(before.size + separator);
    lock(&self.event_read_caches, "event read cache mutex").count.record_settled(
      path.to_path_buf(),
      after,
      index,
    );
    Ok(())
  }
}
