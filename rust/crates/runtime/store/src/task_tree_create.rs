//! Task-node creation: the staged create's slow half outside the control lock and its locked publish.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use charliebot_core::fsutil;
use charliebot_core::metadata_slot::{METADATA_FILE_NAME, MetadataFile, MetadataSlot};
use regex::Regex;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::chat_events;
use crate::control_events;
use crate::layout;
use crate::metadata::{EventRef, SessionMetadata, TaskProfile, TaskSpec};
use crate::path_error;
use crate::task_tree::{
  CreateTask, TASK_CREATE_REQUEST_ID_REQUIRED, TaskCaller, caller_actor, is_staging_name,
  staging_dir_name, task_spec_hash,
};
use crate::{ControlGuard, Store, StoreError, StoreResult};

impl Store {
  /// Create a task node while the caller holds the tree control lock. A caller that checks the tree before creating
  /// holds one guard across both, so no other creation lands between the check and this node. `prepared` is the node
  /// that [`Store::prepare_task_create`] staged for the same request, or None.
  pub async fn create_prepared_task_locked(
    &self,
    guard: &ControlGuard,
    request: CreateTask,
    caller: TaskCaller,
    slot_values: Map<String, Value>,
    prepared: Option<StagedTaskNode>,
  ) -> StoreResult<SessionMetadata> {
    if request.request_id.is_empty() {
      return Err(StoreError::invalid(TASK_CREATE_REQUEST_ID_REQUIRED));
    }
    if !matches!(request.profile, TaskProfile::Manager | TaskProfile::Worker) {
      return Err(StoreError::invalid("profile must be 'manager' or 'worker'"));
    }
    let task_id = created_task_id(&request);
    self.require_control_guard(guard)?;

    if let Some(existing) = self.read_metadata_fresh(&task_id)? {
      if matches!(caller, TaskCaller::Agent { .. }) {
        let replay = CreateTask {
          request_id: request.request_id,
          task_parent_id: request.task_parent_id,
          profile: existing.profile,
          task: existing.task.clone(),
          name: request.name,
          backend: request.backend,
          group: request.group,
          session_id: request.session_id,
        };
        self.runtime_gate(&replay, &caller)?;
      }
      return Ok(existing);
    }
    self.runtime_gate(&request, &caller)?;
    if request.profile == TaskProfile::Worker
      && !crate::task_goal::has_task_text(request.task.as_ref())
    {
      return Err(StoreError::invalid("a worker task requires non-empty task text"));
    }

    let parent_meta = match request.task_parent_id.as_deref() {
      None => None,
      Some(parent_id) => {
        let parent = self
          .read_metadata_fresh(parent_id)?
          .ok_or_else(|| StoreError::task_not_found(parent_id))?;
        if parent.profile == TaskProfile::Worker {
          return Err(StoreError::invalid(format!("parent task {parent_id} is not a manager")));
        }
        let parent_state = self.task_state(parent_id)?;
        if parent_state != "open" {
          return Err(StoreError::conflict(vec![format!(
            "parent task {parent_id} is {parent_state}"
          )]));
        }
        self.require_open_ancestry(parent_id)?;
        Some(parent)
      }
    };

    let mut metadata = SessionMetadata::new(task_id.clone(), "".to_string(), request.profile);
    metadata.name = match request.name.as_deref().filter(|name| !name.is_empty()) {
      Some(name) => name.to_string(),
      None => match request.task.as_ref().and_then(|task| default_task_name(task, request.profile))
      {
        Some(name) => name,
        None => self.next_session_name()?,
      },
    };
    metadata.task_parent_id = request.task_parent_id.clone();
    metadata.task = request.task.clone();
    metadata.group = request.group.clone();
    metadata.backend = request
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .or_else(|| {
        parent_meta
          .as_ref()
          .map(|parent| parent.backend.as_str())
          .filter(|backend| !backend.is_empty())
      })
      .map(str::to_string)
      .or_else(|| self.new_session_backend())
      .ok_or_else(|| StoreError::new("task create requires a configured backend"))?;
    set_registered_slot_values(&self.slots, &mut metadata, slot_values)?;

    let staged = match prepared {
      Some(staged) => staged,
      None => self.stage_task_node(&request, &caller)?,
    };
    metadata.created_by_event =
      Some(EventRef { session_id: task_id.clone(), event_id: Some(staged.event_id.clone()) });

    self.publish_task_node(&metadata, staged)?;
    self.invalidate_metadata_cache_entry(&task_id);
    self.invalidate_tree_index_session(&task_id);
    let fresh = self
      .read_metadata_fresh(&task_id)?
      .ok_or_else(|| StoreError::new(format!("created task {task_id} is missing")))?;
    // The creation fact is published by the rename above, which appends no control fact. The signal follows the
    // publication and the index invalidation, so a receiver can read the node at once (`task_sessions.create_task`).
    self.notify_task_tree_changed(&task_id).await;
    Ok(fresh)
  }

  /// The slow half of a create, run before the control lock: it warms the reads a parented create makes under the lock
  /// (the ancestry check's index, the states along the parent's chain, and an existing node's state) and writes and syncs the new node's creation fact in a staging
  /// directory. `None` when the node already exists, so the locked create only replays it. The create checks the request
  /// under the lock; a refused create drops the staging directory.
  pub fn prepare_task_create(
    &self,
    request: &CreateTask,
    caller: &TaskCaller,
  ) -> StoreResult<Option<StagedTaskNode>> {
    if request.request_id.is_empty() {
      return Ok(None);
    }
    if let Some(parent_id) = request.task_parent_id.as_deref() {
      let _ = self.tree_index();
      let _ = self.read_metadata_fresh(parent_id);
      let _ = self.task_state(parent_id);
      let _ = self.require_open_ancestry(parent_id);
    }
    let task_id = created_task_id(request);
    if self.read_metadata_fresh(&task_id)?.is_some() {
      // A replay reads the node's state under the lock.
      let _ = self.node_state(&task_id);
      return Ok(None);
    }
    self.stage_task_node(request, caller).map(Some)
  }

  /// Write and sync a new node's creation fact in a staging directory beside the sessions.
  fn stage_task_node(
    &self,
    request: &CreateTask,
    caller: &TaskCaller,
  ) -> StoreResult<StagedTaskNode> {
    let task_id = created_task_id(request);
    let event_id = Uuid::new_v4().to_string();
    let event = control_events::build_task_created_event(
      caller_actor(caller),
      &task_id,
      &request.request_id,
      request.task_parent_id.as_deref(),
      request.task.as_ref().map(task_spec_hash).transpose()?.as_deref(),
      Some(&event_id),
      None,
    );
    let sessions_dir = self.cfg.sessions_dir();
    fs::create_dir_all(&sessions_dir).map_err(|error| path_error(&sessions_dir, error))?;
    let temp_dir = sessions_dir.join(staging_dir_name(&task_id));
    fs::create_dir(&temp_dir).map_err(|error| path_error(&temp_dir, error))?;
    let staged = StagedTaskNode { temp_dir, event_id };
    let data_dir = staged.temp_dir.join("data");
    fs::create_dir(&data_dir).map_err(|error| path_error(&data_dir, error))?;
    let events_path = layout::chat_events_path(&staged.temp_dir);
    #[cfg(any(test, feature = "write-faults"))]
    self.fail_chat_append(&task_id, &event, &events_path)?;
    chat_events::append_event(&events_path, &event)?;
    Ok(staged)
  }

  fn publish_task_node(&self, meta: &SessionMetadata, staged: StagedTaskNode) -> StoreResult<()> {
    let final_dir = self.cfg.sessions_dir().join(&meta.id);
    let temp_dir = &staged.temp_dir;
    let operation = (|| {
      let metadata_path = temp_dir.join(METADATA_FILE_NAME);
      fsutil::atomic_write_text(&metadata_path, &meta.to_json_string(&self.slots, true))
        .map_err(|error| path_error(&metadata_path, error))?;
      match fs::rename(temp_dir, &final_dir) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
          if let Some(existing) = self.read_metadata_path(&final_dir.join(METADATA_FILE_NAME))? {
            return if existing.id == meta.id {
              Ok(())
            } else {
              Err(StoreError::new(format!(
                "task create target {} contains another id",
                final_dir.display()
              )))
            };
          }
          Err(path_error(&final_dir, rename_error))
        }
      }
    })();
    if temp_dir.exists() {
      fs::remove_dir_all(temp_dir).map_err(|error| path_error(temp_dir, error))?;
    }
    if operation.is_ok() {
      self.note_state_session(&meta.id);
    }
    operation
  }

  /// Name the next session from `sessions/.counter`. An unreadable or unparsable counter takes the
  /// session-directory count, and the counter is rewritten after it.
  fn next_session_name(&self) -> StoreResult<String> {
    let sessions_dir = self.cfg.sessions_dir();
    fs::create_dir_all(&sessions_dir).map_err(|error| path_error(&sessions_dir, error))?;
    let counter = sessions_dir.join(".counter");
    let read = fsutil::read_json_replaced(&counter, |text| {
      text.trim().parse::<i64>().map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
    });
    let number = match read {
      Ok(number) => number,
      Err(error) if error.kind() == ErrorKind::InvalidData => {
        tracing::warn!(path = %counter.display(), %error, "session_counter_unparsable");
        count_session_dirs(&sessions_dir)?
      }
      Err(error) if error.kind() == ErrorKind::NotFound => count_session_dirs(&sessions_dir)?,
      Err(error) => {
        tracing::warn!(path = %counter.display(), %error, "session_counter_unreadable");
        count_session_dirs(&sessions_dir)?
      }
    };
    fsutil::atomic_write_text(&counter, &(number + 1).to_string())
      .map_err(|error| path_error(&counter, error))?;
    Ok(format!("Session {number}"))
  }
}

fn set_registered_slot_values(
  slots: &[MetadataSlot],
  meta: &mut SessionMetadata,
  values: Map<String, Value>,
) -> StoreResult<()> {
  for (name, value) in values {
    let matches = slots
      .iter()
      .filter(|slot| slot.on == MetadataFile::Session)
      .flat_map(|slot| slot.fields.iter())
      .filter(|field| field.name == name)
      .count();
    if matches == 0 {
      return Err(StoreError::new(format!("no owner registered the key {name:?}")));
    }
    if matches > 1 {
      return Err(StoreError::new(format!(
        "metadata slot key {name:?} is registered more than once"
      )));
    }
    meta.set_extra(name, value);
  }
  Ok(())
}

fn default_task_name(task: &TaskSpec, profile: TaskProfile) -> Option<String> {
  let lines: Vec<&str> = task.goal.lines().filter(|line| !line.trim().is_empty()).collect();
  let content = lines.iter().copied().find(|line| !is_markdown_heading(line));
  let selected = content.or_else(|| lines.first().copied().map(strip_heading))?;
  let selected = selected.trim();
  if selected.is_empty() {
    return Some(format!("New {} task", profile.as_str()));
  }
  Some(selected.chars().take(80).collect())
}

/// The heading rule: up to three leading whitespace characters, one to six marks, then whitespace or the line's end.
/// Rust's regex `\s` is Unicode-aware, so a non-ASCII whitespace character counts too.
static MARKDOWN_HEADING: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\s{0,3}#{1,6}(\s|$)").expect("the markdown heading pattern compiles")
});

pub(crate) fn is_markdown_heading(line: &str) -> bool {
  MARKDOWN_HEADING.is_match(line)
}

fn strip_heading(line: &str) -> &str {
  let trimmed = line.trim_start();
  trimmed.trim_start_matches('#').trim_start()
}

fn count_session_dirs(sessions_dir: &Path) -> StoreResult<i64> {
  let mut count = 0;
  for entry in fs::read_dir(sessions_dir).map_err(|error| path_error(sessions_dir, error))? {
    let entry = entry.map_err(|error| path_error(sessions_dir, error))?;
    // Path::is_dir follows symlinks. DirEntry::file_type would not.
    if !is_staging_name(&entry.file_name().to_string_lossy()) && entry.path().is_dir() {
      count += 1;
    }
  }
  Ok(count)
}

/// A new task node whose synced creation fact waits in a staging directory. Publishing renames the directory into
/// place; dropping an unpublished value removes it.
pub struct StagedTaskNode {
  temp_dir: PathBuf,
  event_id: String,
}

impl Drop for StagedTaskNode {
  fn drop(&mut self) {
    // A published node's staging directory is gone already.
    let _ = fs::remove_dir_all(&self.temp_dir);
  }
}

fn created_task_id(request: &CreateTask) -> String {
  request.session_id.clone().unwrap_or_else(|| {
    control_events::stable_task_id(request.task_parent_id.as_deref(), &request.request_id)
  })
}
