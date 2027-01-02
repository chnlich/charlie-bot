//! The live chat history's serialized append and its optional snapshot check.

use charliebot_core::off_worker::off_worker;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::append_sync::SyncTicket;
use crate::chat_event_type::ChatEventType;
use crate::chat_event_type::is_chat_content;
use crate::chat_events::append_event_unsynced;
use crate::compact::CompactValue;
use crate::control::ControlGuard;
use crate::event_types::ChatEvent;
use crate::history_change::HistoryChangeCheck;
use crate::history_version::ChatHistoryVersion;
use crate::hold_timing::Step;
use crate::lock::lock;
use crate::metadata::UtcDateTime;
use crate::ndjson;
use crate::read_memos::{
  FileSignature, StampedSignature, ends_with_newline, file_signature, stamped_file_signature,
};
use crate::state_owed::OwedLine;
use crate::{Store, StoreError, StoreResult};

/// The id of an appended event that is a fact line, and `None` for chat content.
fn fact_line_id(event: &Value) -> Option<String> {
  let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
  if is_chat_content(kind, event.get("content").is_some_and(Value::is_string)) {
    return None;
  }
  let id = &event["id"];
  Some(id.as_str().map_or_else(|| id.to_string(), str::to_string))
}

pub(crate) enum Stamp<'a> {
  Now,
  Skip,
  AfterRelease(&'a mut Option<(File, StampedSignature, usize)>),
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
  /// write, and the call returns once the line is durable: after that sync, or for a fact line while the database
  /// decides after the commit of its job.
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

  /// Append one event while the caller holds the tree-wide control lock. The call returns before the line is on disk,
  /// so the lock is not held across the fsync or the commit; the caller releases the guard with [`ControlGuard::release`] before it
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

  /// Wait off the async workers until a deferred append's line is durable ([`AppendSyncs::wait_answer`]).
  ///
  /// [`AppendSyncs::wait_answer`]: crate::append_sync::AppendSyncs::wait_answer
  pub(crate) fn wait_append_sync(&self, ticket: SyncTicket) -> StoreResult<()> {
    off_worker(|| self.append_syncs.wait_answer(&[ticket], None)).map_err(StoreError::new)
  }

  /// The refusals there are now, which an operation takes before its writes for [`Store::wait_written`].
  pub(crate) fn refusals(&self) -> usize {
    self.append_syncs.commits.refusals()
  }

  /// The wait of an operation whose run-record or metadata writes, or whose reads of them, no release covers: it calls
  /// this after it freed its locks, and answers only then. While the files decide, such a write rests on its
  /// background sync and this returns at once. A task that holds the control lock does not wait here: its release does.
  pub(crate) fn wait_written(&self, since: usize) -> StoreResult<()> {
    if !self.owed.enabled() || self.control.order().holds_control() {
      return Ok(());
    }
    let since = crate::read_set::since_start().map_or(since, |start| start.refused);
    off_worker(|| self.append_syncs.wait_answer(&[], Some(since))).map_err(StoreError::new)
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
      let owed_id = self.owed.enabled().then(|| fact_line_id(event)).flatten();
      if owed_id.is_some() {
        let order = Arc::clone(&cache_entry);
        let wait = move || drop(lock(&order, "session event cache mutex"));
        self.owed.note_order(session_id, Arc::new(wait));
      }
      // The write runs under the session's event-cache lock and the file's sync write lock, so tickets on this path
      // are in file order. Its fsync defers to the returned ticket.
      let mut owed = None;
      let appended = self.append_syncs.append(&path, owed_id.is_some(), || {
        // Read before the write: nothing may fail between a written line and its sync's registration.
        let start = match owed_id {
          Some(_) => file_signature(&path)?.map_or(0, |(_, signature)| signature.size),
          None => 0,
        };
        let bytes = append_event_unsynced(&path, event)?;
        if let Some(id) = owed_id {
          let line = ndjson::encode_line(event);
          // `bytes` counts one newline more when the log ended inside a line.
          let offset = start + (bytes - line.len()) as u64;
          owed = Some(OwedLine::new(id, offset, line.trim_end_matches('\n')));
        }
        Ok(bytes)
      });
      // The count moves after every attempt: an append whose sync fails can still have written its line, so the
      // failure keeps the note the state rows always had.
      self.note_history_change();
      let (line_bytes, ticket) = match appended {
        Ok(appended) => appended,
        Err(error) => {
          self.note_state_session(session_id);
          return Err(error);
        }
      };
      self.record_appended_line_count(&path, before, line_bytes).inspect_err(|_| {
        self.note_state_session(session_id);
        if let Some(owed) = owed.take() {
          self.queue_state_owed(session_id, owed);
        }
      })?;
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
        // The lines job queues under this lock, before it is freed.
        self.queue_state_lines(
          session_id,
          &path,
          &compact,
          cached.generation,
          &cached.identity,
          &cached.events,
          owed.take(),
        );
        cached_events = Some(cached.events.len());
        // The returned event carries the stamp the announce paths read; only the cached copy stays unstamped.
        let mut stamped = compact.clone();
        stamped.insert(charliebot_core::event_types::EVENT_INDEX, Value::from(index));
        compact = stamped;
      }
      if cached_events.is_none() {
        self.note_state_session(session_id);
        if let Some(owed) = owed {
          self.queue_state_owed(session_id, owed);
        }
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
