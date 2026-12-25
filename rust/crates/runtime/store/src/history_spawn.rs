//! One history spawn staged outside the control lock: the child's metadata and chat log — the parent's
//! `[0, end)` raw lines, the clone marker and the creation fact — written to a staging file beside the child's live
//! log. `Store::commit_history_spawn` renames it into place; dropping an uncommitted value removes the staging file
//! and the empty directories it made.
//!
//! A child that takes the source's place also gets the source's `web_status`, so an open question to the user stays in
//! view. The click records that close its items stay in the source's facts: the `clone_start` marker resets the child's
//! records and names the closed ids in `answered_items`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use charliebot_core::{event_types, fsutil, timefmt};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::control_events::{self, ACTOR_USER};
use crate::history_copy::copy_reference_file;
use crate::layout;
use crate::metadata::{EventRef, PARENT_SESSION_ID, SessionMetadata, TaskProfile};
use crate::sidebar_state;
use crate::{Store, StoreError, StoreResult, ndjson};

/// The parameters one history spawn is staged with; a stage that went stale under the control lock re-runs
/// with the same spec.
#[derive(Clone, Copy)]
pub(crate) struct HistorySpawnSpec<'a> {
  pub parent_id: &'a str,
  pub event_index: Option<i64>,
  pub backend: Option<&'a str>,
  pub name_prefix: &'a str,
  /// The child takes the source's place (elone); false for a copy that stands beside it (clone).
  pub replaces_source: bool,
}

pub(crate) struct PreparedHistorySpawn {
  meta: SessionMetadata,
  /// The parent as staging read it.
  parent: SessionMetadata,
  /// The event ids the staged copy left out.
  left_out: HashSet<String>,
  /// The closed status items the marker names; empty for a clone.
  closed_items: Vec<String>,
  parent_session_dir: PathBuf,
  session_dir: PathBuf,
  staged_log: PathBuf,
}

/// Whether a child staged from `staged` still matches `fresh`: every parent field that the child's metadata or log
/// copies is unchanged.
fn inherits_the_same(staged: &SessionMetadata, fresh: &SessionMetadata) -> bool {
  staged.name == fresh.name
    && staged.backend == fresh.backend
    && staged.group == fresh.group
    && staged.profile == fresh.profile
    && staged.task_parent_id == fresh.task_parent_id
    && staged.task == fresh.task
    && staged.subtree_prompt_ref == fresh.subtree_prompt_ref
    && staged.node_prompt_ref == fresh.node_prompt_ref
}

impl Drop for PreparedHistorySpawn {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.staged_log);
    let _ = fs::remove_dir(layout::data_dir(&self.session_dir));
    let _ = fs::remove_dir(&self.session_dir);
  }
}

impl Store {
  /// Stage one history spawn outside the control lock: read the parent's metadata and event count, build the child's
  /// metadata, and write the child's log — the parent's raw `[0, end)` lines without the `left_out` events, the
  /// `clone_start` marker and the creation fact — to a staging file beside the child's live log. Appends only extend
  /// the source's log, so the staged prefix stays valid until `commit_history_spawn`; a recycle rewrite of the
  /// source's log fails the copy here, before any node exists.
  pub(crate) async fn prepare_history_spawn(
    &self,
    spawn: &HistorySpawnSpec<'_>,
    left_out: &HashSet<String>,
  ) -> StoreResult<PreparedHistorySpawn> {
    let HistorySpawnSpec { parent_id, event_index, backend, name_prefix, replaces_source } = *spawn;
    let parent = self.require_session(parent_id).await?;
    let count = self.get_chat_event_count_sync(parent_id)?;
    let end = match event_index {
      None => count,
      Some(index) => {
        if index < 0 || index >= count as i64 {
          return Err(StoreError::invalid(format!(
            "event_index {index} out of range for parent session {parent_id} with {count} events"
          )));
        }
        index as usize + 1
      }
    };

    // A manager source's child keeps the source's tree position: elone replaces the node in place, and clone adds a
    // sibling under the same parent. The task spec is a deep copy, so the two nodes never share one value.
    let holds_position = parent.profile == TaskProfile::Manager;
    let mut meta = SessionMetadata::new(
      Uuid::new_v4().to_string(),
      format!("{name_prefix}{}", parent.name),
      TaskProfile::Manager,
    );
    meta.parent_session_id = Some(parent_id.to_string());
    meta.backend =
      backend.filter(|backend| !backend.is_empty()).unwrap_or(&parent.backend).to_string();
    meta.group = parent.group.clone();
    if holds_position {
      meta.task_parent_id = parent.task_parent_id.clone();
      meta.task = parent.task.clone();
      meta.subtree_prompt_ref = self.copied_subtree_ref(&parent, &meta.id, replaces_source)?;
      meta.node_prompt_ref = parent.node_prompt_ref.clone();
    }
    let created_event_id = Uuid::new_v4().to_string();
    let created_event = control_events::build_task_created_event(
      ACTOR_USER,
      &meta.id,
      &format!("history-copy-{}", meta.id),
      meta.task_parent_id.as_deref(),
      None,
      Some(&created_event_id),
      None,
    );
    meta.created_by_event =
      Some(EventRef { session_id: meta.id.clone(), event_id: Some(created_event_id) });
    let session_dir = self.session_dir(&meta.id);
    fs::create_dir_all(layout::data_dir(&session_dir))
      .map_err(|error| crate::path_error(&session_dir, error))?;

    let closed_items =
      if replaces_source { self.closed_status_items(&parent)? } else { Vec::new() };
    let mut clone_event = json!({
      "type": event_types::CLONE_START,
      (PARENT_SESSION_ID): parent_id,
      "parent_session_name": parent.name,
      "timestamp": timefmt::utc_now_iso(),
    });
    if !closed_items.is_empty() {
      clone_event[event_types::ANSWERED_ITEMS] = json!(closed_items);
    }
    // The child log is born whole: the prefix, the marker and the creation fact land through one atomic stream.
    let tail =
      format!("{}{}", ndjson::encode_line(&clone_event), ndjson::encode_line(&created_event));
    let staged_log = layout::data_dir(&session_dir).join(format!(".chat_events.spawn-{}", meta.id));
    self.write_history_file(&staged_log, parent_id, end, &tail, left_out)?;
    Ok(PreparedHistorySpawn {
      meta,
      parent,
      left_out: left_out.clone(),
      closed_items,
      parent_session_dir: self.session_dir(parent_id),
      session_dir,
      staged_log,
    })
  }

  /// The ids of the status items of `session` that a done click, a reply click or a page answer closed.
  fn closed_status_items(&self, session: &SessionMetadata) -> StoreResult<Vec<String>> {
    if session.extra(event_types::WEB_STATUS).is_none_or(Value::is_null) {
      return Ok(Vec::new());
    }
    let clicked = self.status_clicked(&session.id)?;
    Ok(clicked.into_iter().filter(|c| c.closes_item()).map(|c| c.item_id).collect())
  }

  /// Bring a take-over's stage up to date under the held control lock. Re-stage it when the parent's copied fields,
  /// the waiting place inputs or the closed status items changed since staging; a matching stage stays valid because
  /// appends only extend the log. The re-stage is the slow path: it runs the copy while the lock is held. The child
  /// then takes the `web_status` that `fresh` holds.
  pub(crate) async fn settle_take_over(
    &self,
    prepared: PreparedHistorySpawn,
    spawn: &HistorySpawnSpec<'_>,
    fresh: &SessionMetadata,
    waiting: &HashSet<String>,
  ) -> StoreResult<PreparedHistorySpawn> {
    let current = inherits_the_same(&prepared.parent, fresh)
      && prepared.left_out == *waiting
      && prepared.closed_items == self.closed_status_items(fresh)?;
    let mut prepared = if current {
      prepared
    } else {
      drop(prepared);
      self.prepare_history_spawn(spawn, waiting).await?
    };
    if let Some(status) = fresh.extra(event_types::WEB_STATUS) {
      prepared.meta.set_extra(event_types::WEB_STATUS, status.clone());
    }
    Ok(prepared)
  }

  /// Publish a staged history spawn: rename its log into place, save the metadata, copy the runtime's fork files,
  /// and announce the node. The in-lock work is one rename; everything else ran in `prepare_history_spawn`.
  pub(crate) async fn commit_history_spawn(
    &self,
    mut prepared: PreparedHistorySpawn,
  ) -> StoreResult<SessionMetadata> {
    let live_log = self.chat_events_path(&prepared.meta.id);
    fs::rename(&prepared.staged_log, &live_log)
      .map_err(|error| crate::path_error(&live_log, error))?;
    {
      let _session_guard = self.lock_for(&prepared.meta.id).await;
      self.save_metadata_locked(&mut prepared.meta, false)?;
    }
    self.invalidate_tree_index_session(&prepared.meta.id);
    self.runtime_hooks.copy_on_fork(&prepared.parent_session_dir, &prepared.session_dir)?;
    // A contribution's copy lands after the metadata write, so a poll between the two re-probes the copied files.
    sidebar_state::mark_sidebar_dirty(&prepared.meta.id);
    self.broadcast_task_tree_changed(&prepared.meta.id).await?;
    Ok(prepared.meta.clone())
  }

  /// `SessionFork._write_history_file_sync`: write the parent's raw lines `[0, end)`, without the events whose ids
  /// `left_out` holds, and then `tail` into `path`.
  ///
  /// The lines come from the archive files first, then the live log. The archive offset decides the split, and
  /// both sides spend raw lines against the same budget. A corrupt line, or undecodable bytes in a file the copy reads,
  /// fails the write and leaves no child log behind.
  fn write_history_file(
    &self,
    path: &Path,
    parent_id: &str,
    end: usize,
    tail: &str,
    left_out: &HashSet<String>,
  ) -> StoreResult<()> {
    let archive_take = self.read_archive_offset(parent_id)?.min(end);
    let live_take = end - archive_take;
    let parent = path.parent().expect("a chat log path has a parent directory");
    fs::create_dir_all(parent).map_err(|error| crate::path_error(parent, error))?;

    fsutil::atomic_write_stream(path, |out: &mut BufWriter<File>| -> StoreResult<()> {
      let mut raw_left = archive_take;
      let mut archived = 0;
      if raw_left > 0 {
        for source in self.archive_paths(parent_id)?.iter() {
          if raw_left == 0 {
            break;
          }
          let (raw, appended) = copy_reference_file(out, source, raw_left, left_out)?;
          raw_left -= raw;
          archived += appended;
        }
      }
      if archived != archive_take {
        return Err(StoreError::invalid(format!(
          "loaded {archived} archived parent events for requested range [0, {archive_take})"
        )));
      }

      let live_path = self.chat_events_path(parent_id);
      let mut live = 0;
      if live_take > 0 && live_path.exists() {
        live = copy_reference_file(out, &live_path, live_take, left_out)?.1;
      }
      if live != live_take {
        return Err(StoreError::invalid(format!(
          "loaded {live} live parent events for requested range [0, {live_take})"
        )));
      }
      out.write_all(tail.as_bytes())?;
      Ok(())
    })
  }
}
