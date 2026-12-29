//! Session and thread metadata models with the stored key ordering, and the `metadata.json` file rules every
//! reader and writer of the file kind shares.

use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context as _;
use charliebot_core::fsutil;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot};
use charliebot_core::proc_identity::PID_START_FIELD;
use charliebot_core::text_repr::{self, JsonStyle};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::non_finite_constants::non_finite_constant;
use crate::v1_session_conversion::V1_SESSION_CONVERSION_GUIDANCE;
use crate::{StoreError, StoreResult};

const MODEL_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ",",
  key_separator: ": ",
  indent: Some(2),
};

/// The session-listing field holding the cron expression of the task bound to the session. The cron row fields compute
/// it per listing; the metadata file does not store it.
pub const SCHEDULE_CRON: &str = "schedule_cron";
/// The session-listing field saying whether the bound task's schedule runs. The cron row fields compute it per listing;
/// the metadata file does not store it.
pub const SCHEDULE_ENABLED: &str = "schedule_enabled";
/// The session-listing field holding the bound task's next fire time. The cron row fields compute it per listing; the
/// metadata file does not store it.
pub const SCHEDULE_NEXT_RUN: &str = "schedule_next_run";
/// The session-listing field holding the timezone the bound task's cron expression is read in. The cron row fields
/// compute it per listing; the metadata file does not store it.
pub const SCHEDULE_TIMEZONE: &str = "schedule_timezone";
/// The session-listing field saying whether a failed bound-task run is allowed. The cron row fields compute it per
/// listing; the metadata file does not store it.
pub const SCHEDULE_ALLOW_FAILURE: &str = "schedule_allow_failure";
/// The session-listing field holding the name of the task bound to the session's schedule. The cron row fields write
/// it, and the session listing fills `null` when no task is bound. It is computed per listing, so `SCHEDULE_FIELDS`
/// does not hold it.
pub const SCHEDULE_TASK: &str = "schedule_task";
/// Every schedule field name of a session, in the order session metadata writes them. The session listing and the cron
/// row fields read these names from here.
pub const SCHEDULE_FIELDS: [&str; 5] =
  [SCHEDULE_CRON, SCHEDULE_ENABLED, SCHEDULE_NEXT_RUN, SCHEDULE_TIMEZONE, SCHEDULE_ALLOW_FAILURE];
/// The cron slot's field naming the task bound to the session's schedule.
pub const SCHEDULED_TASK: &str = "scheduled_task";
/// The cron slot's field holding each bound task's schedule state, keyed by task name. Its value is an object whose
/// entry for a task holds that task's `LAST_SCHEDULED_RUN`, `LAST_SCHEDULED_CRON` and `LAST_RUN_STATUS`, so every task
/// bound to a session keeps its own entry.
pub const TASK_SCHEDULE_SLOTS: &str = "task_schedule_slots";
/// The key, in a task's entry of `TASK_SCHEDULE_SLOTS`, holding the fire time of the task's last scheduled run.
pub const LAST_SCHEDULED_RUN: &str = "last_scheduled_run";
/// The key, in a task's entry of `TASK_SCHEDULE_SLOTS`, holding the cron expression that produced the task's last
/// scheduled run.
pub const LAST_SCHEDULED_CRON: &str = "last_scheduled_cron";
/// The key, in a task's entry of `TASK_SCHEDULE_SLOTS`, holding the status of the task's last fire: `delivered` when
/// the fire admitted its input into the bound session or started its steps run, or the outcome its skip, failure or
/// handler recorded.
pub const LAST_RUN_STATUS: &str = "last_run_status";
/// The cron slot's fields, in registration order. The cron feature registers them, and the store reads them when it
/// rebinds a scheduled binding.
pub const CRON_SLOT_FIELDS: [&str; 2] = [SCHEDULED_TASK, TASK_SCHEDULE_SLOTS];
/// The session-metadata field holding the backend's native session id, which the next turn resumes. The store writes
/// it. The registry's anchor reconciler names it in its correction warning. The disk-sweep resume guard reads it from
/// the raw metadata. So the name is spelled once, here.
pub const CC_SESSION_ID_FIELD: &str = "cc_session_id";
/// The session-metadata field holding the instant the session's native Claude Code conversation started.
pub const CC_SESSION_STARTED_AT: &str = "cc_session_started_at";
/// The session-metadata field holding the backend that ran the session's native conversation. The turn's finish
/// extras and the store's declared-field list carry the same name, so it is spelled once, here.
pub const NATIVE_BACKEND: &str = "native_backend";
/// The session-metadata field holding the model the backend's native conversation names. The store's declared-field
/// lists and the page's active-session read carry the same name, so it is spelled once, here.
pub const NATIVE_MODEL: &str = "native_model";
/// The session-metadata field holding the session's work state: `idle`, `waiting` or `running`. The session routes
/// import this name instead of each spelling it.
pub const WORK_STATE: &str = "work_state";
/// The field holding a task's lifecycle state: the task detail, the run-delivery event and the close readback carry
/// it. The store's fact checkpoint and the session routes import this name instead of each spelling it.
pub const TASK_STATE: &str = "task_state";
/// The task detail's field holding the prompt rules that apply to the task: its subtree and node refs and the count of
/// descendants the subtree rule reaches. The store's task detail and the session rename response carry the same name,
/// so it is spelled once, here.
pub const PROMPT_RULES_FIELD: &str = "prompt_rules";
/// The session-metadata field holding the document's schema version: `2` for every session a current server writes.
/// The store's declared-field lists, the session listing's page-row field drop and the mock home's session seed carry
/// the same name, so it is spelled once, here.
pub const SCHEMA_VERSION_FIELD: &str = "schema_version";
/// The session-metadata field saying whether the session has output the user has not read.
pub const HAS_UNREAD: &str = "has_unread";
/// The session-metadata field holding the event index of the newest chat event the page had rendered when it last
/// reported the session read. The session routes and the chat page carry the same name, so it is spelled once, here.
pub const LAST_SEEN_SEQ: &str = "last_seen_seq";
pub const LAST_VIEWED_AT: &str = "last_viewed_at";
/// The session-metadata field saying whether the session has a run in flight. The session routes, the sidebar state
/// and the running-changed broadcast carry the same name, so it is spelled once, here.
pub const HAS_RUNNING_TASKS: &str = "has_running_tasks";
/// The session-metadata field holding the instant the session's live run started thinking. The session routes, the
/// sidebar state and the running-changed broadcast carry the same name, so it is spelled once, here.
pub const THINKING_SINCE: &str = "thinking_since";
/// The session-metadata field holding the backend the session's live run resolved to. The session routes and the chat
/// page carry the same name, so it is spelled once, here.
pub const RUN_BACKEND: &str = "run_backend";
/// The session-metadata field saying whether a trigger waits for the session.
pub const HAS_PENDING_TRIGGER: &str = "has_pending_trigger";
/// The session-metadata field saying whether the session has a plan waiting for the user's approval. The sidebar state
/// carries the same name, so it is spelled once, here.
pub const HAS_PENDING_PLAN_APPROVAL: &str = "has_pending_plan_approval";
/// The session-detail key holding the number of triggers waiting for the session. The count is read from the session's
/// trigger files, not stored in the session metadata.
pub const PENDING_TRIGGER_COUNT: &str = "pending_trigger_count";
/// The session-metadata field holding the next instant a waiting trigger fires.
pub const NEXT_TRIGGER_AT: &str = "next_trigger_at";
/// The session-metadata field holding the offset between the session's message index and its event index. The
/// dialog reader reads it to tell whether `--turns` counts messages or events.
pub const ARCHIVE_OFFSET: &str = "archive_offset";
/// The session-metadata field holding each rated round's feedback, keyed by the rated event's id.
pub const ROUND_RATINGS: &str = "round_ratings";
/// The session-metadata field holding the parent session's id. The delegate route's response carries the same name,
/// so it is spelled once, here.
pub const PARENT_SESSION_ID: &str = "parent_session_id";
/// The session-metadata field holding the id of the session that took over this one's work. The Discord, Feishu and
/// Slack packages place their metadata fields after it, so it is spelled once, here.
pub const SUCCESSOR_SESSION_ID: &str = "successor_session_id";
/// The session-metadata field holding the id of the session that delegated this task. The create and patch requests
/// and the reparent control event carry the same name, so it is spelled once, here.
pub const TASK_PARENT_ID_FIELD: &str = "task_parent_id";
/// The task-spec field saying whether the run keeps its worktree after it ends. The delegate request and the stored
/// thread record carry the same name, so it is spelled once, here.
pub const KEEP_WORKTREE_FIELD: &str = "keep_worktree";
/// The task-spec field holding the repository a task works in. The delegate request, the improve request and the run
/// record carry the same name, so it is spelled once, here.
pub const REPO_PATH_FIELD: &str = "repo_path";
/// The branch a task, its plan and its run record branch from. The delegate request, the improve request, the plan
/// request and the run record carry the same name, so it is spelled once, here.
pub const BASE_BRANCH_FIELD: &str = "base_branch";
// The `record_observation` field names that the task side sends and the run record applies. The run record re-exports
// them. They live here, not in `run_records`, because `run_records` reaches the store root, which reaches the message
// aggregator, and the aggregator reads these names too.
pub const OBSERVATION_MODEL: &str = "model";
pub const OBSERVATION_RAW_LOG_REF: &str = "raw_log_ref";
pub const OBSERVATION_EVENTS_REF: &str = "events_ref";
pub const OBSERVATION_RESULT_REF: &str = "result_ref";
pub const OBSERVATION_PROMPT_SNAPSHOT_REF: &str = "prompt_snapshot_ref";
pub const OBSERVATION_REPO_PATH: &str = REPO_PATH_FIELD;
pub const OBSERVATION_BASE_BRANCH: &str = BASE_BRANCH_FIELD;
pub const OBSERVATION_BRANCH_NAME: &str = "branch_name";
pub const OBSERVATION_WORKTREE_PATH: &str = "worktree_path";
pub const OBSERVATION_FORCE_PUSH_START_SHA: &str = "force_push_start_sha";
/// The name of the delegate request field and the stored task field that carry a force-push grant's branch.
pub const FORCE_PUSH_BRANCH_FIELD: &str = "force_push_branch";

/// The field named `exit_code`: a run's process exit code in thread metadata, run records and the events that end
/// a run. Production readers and writers name it through this const.
pub const EXIT_CODE_FIELD: &str = "exit_code";
/// The session-metadata field naming the backend that runs the session. The delegate request and the improve request
/// carry the same name, so it is spelled once, here.
pub const BACKEND_FIELD: &str = "backend";
/// The task-spec field holding a task's kind. The delegate request, the session write request and the stored task
/// record carry the same name, so it is spelled once, here.
pub const TASK_TYPE_FIELD: &str = "task_type";
/// The task-spec field holding a cold-read task's page, genre and trigger. The delegate request, the session create
/// request and the stored task record carry the same name, so it is spelled once, here.
pub const COLD_READ_FIELD: &str = "cold_read";
/// The cold-read spec's field holding the page the task reads. The delegate route's schema and the artifact CLI's
/// delegation carry the same name, so it is spelled once, here.
pub const COLD_READ_PAGE_PATH_FIELD: &str = "page_path";
/// The cold-read spec's field naming the page's genre. The delegate route's schema and the artifact CLI's delegation
/// carry the same name, so it is spelled once, here.
pub const COLD_READ_GENRE_FIELD: &str = "genre";
/// The cold-read spec's field holding the trigger message the cold reader answers. The delegate route's schema and
/// the artifact CLI's delegation carry the same name, so it is spelled once, here.
pub const COLD_READ_TRIGGER_FIELD: &str = "trigger";
/// The task-spec field naming who approves a task's delivery. The session create and patch requests and the stored
/// task record carry the same name, so it is spelled once, here.
pub const APPROVER_FIELD: &str = "approver";
/// The retired task-spec list of acceptance criteria. `TaskSpec`'s read accepts the key and drops it; the session
/// create and patch requests import this name instead of each spelling it.
pub const ACCEPTANCE_FIELD: &str = "acceptance";
/// The retired task-spec list of context references. `TaskSpec`'s read accepts the key and drops it; the session
/// create and patch requests import this name instead of each spelling it.
pub const CONTEXT_REFS_FIELD: &str = "context_refs";
/// The response field holding a session's display name. The voice recordings page's rows carry the same name, so it
/// is spelled once, here.
pub const SESSION_NAME_FIELD: &str = "session_name";
/// The session-metadata field holding the session's creation time. The store writes it, and the session listing and
/// the mock home's fixtures name it through this constant.
pub const CREATED_AT_FIELD: &str = "created_at";
/// The session-metadata field holding the session's last update time. The store writes it; the session listing and the
/// usage page and the mock home's fixtures name it too, so it is spelled once, here.
pub const UPDATED_AT_FIELD: &str = "updated_at";
/// The session-metadata field holding the session's lifecycle state, whose values [`SessionStatus::as_str`] spells. The
/// store writes it, and the disk-sweep closed-session class reads it by this name.
pub const STATUS_FIELD: &str = "status";

pub use charliebot_core::utc_datetime::UtcDateTime;

/// Session lifecycle state.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
  #[default]
  Active,
  Archived,
}

impl SessionStatus {
  /// The wire spelling the metadata's status field holds: the serde name of the variant.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Active => "active",
      Self::Archived => "archived",
    }
  }
}

/// Task execution profile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskProfile {
  Manager,
  Worker,
}

impl TaskProfile {
  /// The wire spellings of every task profile, which a request schema accepts as choices.
  pub const NAMES: &[&str] = &["manager", "worker"];

  /// The wire spelling persisted in a session's metadata and accepted by a create request.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Manager => "manager",
      Self::Worker => "worker",
    }
  }
}

/// Task type persisted in `TaskSpec`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskType {
  Implement,
  QuickEdit,
  ScriptRun,
  Verify,
  ColdRead,
}

impl TaskType {
  /// The wire spellings of every task type, which a request schema accepts as choices.
  pub const NAMES: &[&str] = &["implement", "quick-edit", "script-run", "verify", "cold-read"];

  /// The wire spelling persisted in `TaskSpec` and sent by a delegate request.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Implement => "implement",
      Self::QuickEdit => "quick-edit",
      Self::ScriptRun => "script-run",
      Self::Verify => "verify",
      Self::ColdRead => "cold-read",
    }
  }

  /// The task type named by a delegate CLI choice, or `None` for an unknown name.
  pub fn from_name(name: &str) -> Option<Self> {
    [Self::Implement, Self::QuickEdit, Self::ScriptRun, Self::Verify, Self::ColdRead]
      .into_iter()
      .find(|task_type| task_type.as_str() == name)
  }
}

/// Who approves a task and takes over its delivery, persisted in `TaskSpec`. `User` holds a manager's self-archive
/// while its activity is unread, and keeps one that handed over a page open until the user finishes it (the tasks package's user-finished wait). `Parent` closes it when its run ends.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum TaskApprover {
  #[default]
  #[serde(rename = "user")]
  User,
  #[serde(rename = "parent")]
  Parent,
}

impl TaskApprover {
  /// The wire spellings of every approver, which a request schema accepts as choices.
  pub const NAMES: &[&str] = &["user", "parent"];

  /// Whether this is the default approver, which a task record leaves out so that its canonical text stays as it was.
  pub fn is_user(&self) -> bool {
    *self == TaskApprover::User
  }
}

/// The wire spelling of a thumbs-up round rating.
pub const THUMBS_UP: &str = "thumbs_up";
/// The wire spelling of a thumbs-down round rating.
pub const THUMBS_DOWN: &str = "thumbs_down";

/// Round feedback value persisted in `round_ratings`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoundRating {
  ThumbsUp,
  ThumbsDown,
}

impl RoundRating {
  /// The wire spelling stored in `round_ratings` and named in a rate request.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::ThumbsUp => THUMBS_UP,
      Self::ThumbsDown => THUMBS_DOWN,
    }
  }

  /// The rating that a stored or requested wire value names.
  pub fn from_wire(value: &str) -> Option<Self> {
    match value {
      THUMBS_UP => Some(Self::ThumbsUp),
      THUMBS_DOWN => Some(Self::ThumbsDown),
      _ => None,
    }
  }
}

impl Serialize for RoundRating {
  fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    serializer.serialize_str(self.as_str())
  }
}

impl<'de> Deserialize<'de> for RoundRating {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    let value = String::deserialize(deserializer)?;
    Self::from_wire(&value)
      .ok_or_else(|| serde::de::Error::unknown_variant(&value, &[THUMBS_UP, THUMBS_DOWN]))
  }
}

/// Round ratings in source order, the order the serialized object keeps.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoundRatings(Vec<(String, RoundRating)>);

impl RoundRatings {
  /// Set or clear one rating while preserving dictionary insertion order.
  pub fn set(&mut self, round_id: String, rating: Option<RoundRating>) {
    if let Some(index) = self.0.iter().position(|(key, _)| key == &round_id) {
      match rating {
        Some(rating) => self.0[index].1 = rating,
        None => {
          self.0.remove(index);
        }
      }
    } else if let Some(rating) = rating {
      self.0.push((round_id, rating));
    }
  }
}

impl Serialize for RoundRatings {
  fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    let mut map = serializer.serialize_map(Some(self.0.len()))?;
    for (key, value) in &self.0 {
      map.serialize_entry(key, value)?;
    }
    map.end()
  }
}

impl<'de> Deserialize<'de> for RoundRatings {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    struct RoundRatingsVisitor;

    impl<'de> Visitor<'de> for RoundRatingsVisitor {
      type Value = RoundRatings;

      fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map of round identifiers to ratings")
      }

      fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
      where
        A: MapAccess<'de>,
      {
        let mut ratings = Vec::new();
        while let Some(entry) = access.next_entry()? {
          ratings.push(entry);
        }
        Ok(RoundRatings(ratings))
      }
    }

    deserializer.deserialize_map(RoundRatingsVisitor)
  }
}

/// Cold-read task payload.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ColdReadSpec {
  pub page_path: String,
  pub genre: String,
  pub trigger: String,
}

/// Task body carried by a v2 session.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TaskSpec {
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub needs_images: bool,
  #[serde(default)]
  pub goal: String,
  #[serde(default)]
  pub repo_path: Option<String>,
  #[serde(default)]
  pub base_branch: Option<String>,
  #[serde(default)]
  pub task_type: Option<TaskType>,
  #[serde(default)]
  pub keep_worktree: bool,
  #[serde(default)]
  pub cold_read: Option<ColdReadSpec>,
  #[serde(default, skip_serializing_if = "TaskApprover::is_user")]
  pub approver: TaskApprover,
  /// The ssh alias of the host a round of this task runs on, through the improve launcher. Absent, the round runs on
  /// this host.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub improve_host: Option<String>,
  /// The one remote branch that each work run of this task may force-push under a lease on its start tip, set by the
  /// manager's dispatch. Absent, the task holds no grant and its push rule is unchanged.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub force_push_branch: Option<String>,
}

impl<'de> Deserialize<'de> for TaskSpec {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    #[derive(Deserialize)]
    struct Fields {
      #[serde(default)]
      goal: String,
      #[serde(default)]
      repo_path: Option<String>,
      #[serde(default)]
      base_branch: Option<String>,
      #[serde(default)]
      task_type: Option<TaskType>,
      #[serde(default)]
      keep_worktree: bool,
      #[serde(default)]
      cold_read: Option<ColdReadSpec>,
      #[serde(default)]
      approver: TaskApprover,
      #[serde(default)]
      improve_host: Option<String>,
      #[serde(default)]
      needs_images: bool,
      #[serde(default)]
      force_push_branch: Option<String>,
    }
    let fields = Fields::deserialize(deserializer)?;
    if fields.task_type == Some(TaskType::ColdRead) && fields.cold_read.is_none() {
      return Err(serde::de::Error::custom("a cold-read task requires cold_read"));
    }
    if fields.task_type != Some(TaskType::ColdRead) && fields.cold_read.is_some() {
      let task_type =
        fields.task_type.map_or_else(|| "None".to_string(), |value| format!("{value:?}"));
      return Err(serde::de::Error::custom(format!("a {task_type} task rejects cold_read")));
    }
    Ok(Self {
      goal: fields.goal,
      repo_path: fields.repo_path,
      base_branch: fields.base_branch,
      task_type: fields.task_type,
      keep_worktree: fields.keep_worktree,
      cold_read: fields.cold_read,
      approver: fields.approver,
      improve_host: fields.improve_host,
      needs_images: fields.needs_images,
      force_push_branch: fields.force_push_branch,
    })
  }
}

/// The heading of the optional Requester Words section a task spec may carry.
pub const REQUESTER_WORDS_HEADING: &str = "Requester Words";

/// The line index of the `## Requester Words` heading in a task spec, or `None` when the spec does not carry the
/// section. The prompt gate and the delegate quote check read this one definition of "the spec carries Requester
/// Words".
pub fn requester_words_heading_line(task_spec: &str) -> Option<usize> {
  heading_line(task_spec, REQUESTER_WORDS_HEADING)
}

/// The line index of the `## ` heading named `heading` in a task spec.
pub(crate) fn heading_line(task_spec: &str, heading: &str) -> Option<usize> {
  task_spec.lines().position(|line| {
    line.strip_prefix("## ").is_some_and(|name| name.trim_end_matches([' ', '\t']) == heading)
  })
}

/// Provenance pointer to a chat event.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EventRef {
  pub session_id: String,
  #[serde(default)]
  pub event_id: Option<String>,
}

/// Thread lifecycle state.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
  #[default]
  Idle,
  Running,
  Completed,
  Failed,
  Cancelled,
}

/// Legacy thread metadata.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ThreadMetadata {
  #[serde(default = "fresh_uuid")]
  pub id: String,
  pub session_id: String,
  pub description: String,
  #[serde(default)]
  pub status: ThreadStatus,
  #[serde(default = "UtcDateTime::now")]
  pub created_at: UtcDateTime,
  #[serde(default)]
  pub started_at: Option<UtcDateTime>,
  #[serde(default)]
  pub completed_at: Option<UtcDateTime>,
  #[serde(default)]
  pub pid: Option<u32>,
  #[serde(default)]
  pub pid_start: Option<String>,
  #[serde(default)]
  pub exit_code: Option<i32>,
  #[serde(default)]
  pub branch_name: Option<String>,
  #[serde(default)]
  pub base_branch: Option<String>,
  #[serde(default)]
  pub repo_path: Option<String>,
  #[serde(default)]
  pub worktree_path: Option<String>,
  #[serde(default)]
  pub context: Option<String>,
  #[serde(default)]
  pub backend: Option<String>,
  #[serde(default)]
  pub model: Option<String>,
  #[serde(default)]
  pub keep_worktree: bool,
  #[serde(default)]
  pub tried_backends: Vec<String>,
  #[serde(default)]
  pub task_type: Option<TaskType>,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

/// The top-level keys that `SessionMetadata::to_json_string` writes, transient ones included, in the order it writes
/// them. A slot field may not take one of these names: `validate_slots` in `store.rs` refuses it when the store opens.
pub const SESSION_DECLARED_FIELDS: &[&str] = &[
  "id",
  "name",
  STATUS_FIELD,
  HAS_UNREAD,
  LAST_SEEN_SEQ,
  LAST_VIEWED_AT,
  HAS_RUNNING_TASKS,
  WORK_STATE,
  HAS_PENDING_TRIGGER,
  NEXT_TRIGGER_AT,
  HAS_PENDING_PLAN_APPROVAL,
  "starred",
  THINKING_SINCE,
  RUN_BACKEND,
  CREATED_AT_FIELD,
  UPDATED_AT_FIELD,
  CC_SESSION_ID_FIELD,
  CC_SESSION_STARTED_AT,
  BACKEND_FIELD,
  SCHEDULE_CRON,
  SCHEDULE_ENABLED,
  SCHEDULE_NEXT_RUN,
  SCHEDULE_TIMEZONE,
  SCHEDULE_ALLOW_FAILURE,
  PARENT_SESSION_ID,
  SUCCESSOR_SESSION_ID,
  SCHEMA_VERSION_FIELD,
  TASK_PARENT_ID_FIELD,
  "profile",
  "task",
  "created_by_event",
  "origin_ref",
  "subtree_prompt_ref",
  "node_prompt_ref",
  "native_prompt_hash",
  NATIVE_BACKEND,
  NATIVE_MODEL,
  ROUND_RATINGS,
  "group",
  ARCHIVE_OFFSET,
];

/// The top-level keys of a thread metadata object, in the order `ThreadMetadata` declares them. A slot field may not
/// take one of these names.
pub const THREAD_DECLARED_FIELDS: &[&str] = &[
  "id",
  "session_id",
  "description",
  STATUS_FIELD,
  "created_at",
  "started_at",
  "completed_at",
  "pid",
  PID_START_FIELD,
  EXIT_CODE_FIELD,
  "branch_name",
  BASE_BRANCH_FIELD,
  REPO_PATH_FIELD,
  "worktree_path",
  "context",
  BACKEND_FIELD,
  "model",
  KEEP_WORKTREE_FIELD,
  "tried_backends",
  TASK_TYPE_FIELD,
];

/// Session metadata.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionMetadata {
  #[serde(default = "fresh_uuid")]
  pub id: String,
  pub name: String,
  #[serde(default)]
  pub status: SessionStatus,
  #[serde(default)]
  pub has_unread: bool,
  /// The event index of the newest chat event the page had rendered at its last read report. It only moves
  /// forward: a report carrying a lower index keeps the stored one. `None` until the first read report.
  #[serde(default)]
  pub last_seen_seq: Option<u64>,
  /// The UTC time the user last opened or left the session in the page. `None` until the first view.
  #[serde(default)]
  pub last_viewed_at: Option<UtcDateTime>,
  #[serde(default)]
  pub has_running_tasks: bool,
  #[serde(default)]
  pub work_state: Option<String>,
  #[serde(default)]
  pub has_pending_trigger: bool,
  #[serde(default)]
  pub next_trigger_at: Option<UtcDateTime>,
  #[serde(default)]
  pub has_pending_plan_approval: bool,
  #[serde(default)]
  pub starred: bool,
  #[serde(default)]
  pub thinking_since: Option<UtcDateTime>,
  #[serde(default)]
  pub run_backend: Option<String>,
  #[serde(default = "UtcDateTime::now")]
  pub created_at: UtcDateTime,
  #[serde(default = "UtcDateTime::now")]
  pub updated_at: UtcDateTime,
  #[serde(default)]
  pub cc_session_id: Option<String>,
  #[serde(default)]
  pub cc_session_started_at: Option<UtcDateTime>,
  #[serde(default)]
  pub backend: String,
  #[serde(default)]
  pub schedule_cron: Option<String>,
  #[serde(default)]
  pub schedule_enabled: Option<bool>,
  #[serde(default)]
  pub schedule_next_run: Option<String>,
  #[serde(default)]
  pub schedule_timezone: Option<String>,
  #[serde(default)]
  pub schedule_allow_failure: Option<bool>,
  #[serde(default)]
  pub parent_session_id: Option<String>,
  #[serde(default)]
  pub successor_session_id: Option<String>,
  #[serde(default = "schema_version")]
  pub schema_version: u8,
  #[serde(default)]
  pub task_parent_id: Option<String>,
  pub profile: TaskProfile,
  #[serde(default)]
  pub task: Option<TaskSpec>,
  #[serde(default)]
  pub created_by_event: Option<EventRef>,
  #[serde(default)]
  pub origin_ref: Option<EventRef>,
  #[serde(default)]
  pub subtree_prompt_ref: Option<String>,
  #[serde(default)]
  pub node_prompt_ref: Option<String>,
  #[serde(default)]
  pub native_prompt_hash: Option<String>,
  #[serde(default)]
  pub native_backend: Option<String>,
  #[serde(default)]
  pub native_model: Option<String>,
  #[serde(default)]
  pub round_ratings: RoundRatings,
  #[serde(default)]
  pub group: Option<String>,
  #[serde(default)]
  pub archive_offset: i64,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

fn fresh_uuid() -> String {
  Uuid::new_v4().to_string()
}

fn schema_version() -> u8 {
  2
}

impl SessionMetadata {
  /// Construct metadata with the model defaults and the required session identity fields.
  pub fn new(id: impl Into<String>, name: impl Into<String>, profile: TaskProfile) -> Self {
    Self {
      id: id.into(),
      name: name.into(),
      status: SessionStatus::Active,
      has_unread: false,
      last_seen_seq: None,
      last_viewed_at: None,
      has_running_tasks: false,
      work_state: None,
      has_pending_trigger: false,
      next_trigger_at: None,
      has_pending_plan_approval: false,
      starred: false,
      thinking_since: None,
      run_backend: None,
      created_at: UtcDateTime::now(),
      updated_at: UtcDateTime::now(),
      cc_session_id: None,
      cc_session_started_at: None,
      backend: String::new(),
      schedule_cron: None,
      schedule_enabled: None,
      schedule_next_run: None,
      schedule_timezone: None,
      schedule_allow_failure: None,
      parent_session_id: None,
      successor_session_id: None,
      schema_version: 2,
      task_parent_id: None,
      profile,
      task: None,
      created_by_event: None,
      origin_ref: None,
      subtree_prompt_ref: None,
      node_prompt_ref: None,
      native_prompt_hash: None,
      native_backend: None,
      native_model: None,
      round_ratings: RoundRatings::default(),
      group: None,
      archive_offset: 0,
      extra: Map::new(),
    }
  }

  /// Serialize the public model shape, including defaults for registered session metadata slots.
  pub fn to_response_value(&self, slots: &[MetadataSlot]) -> Value {
    let mut value = serde_json::to_value(self).expect("session metadata serializes to JSON");
    let object = value.as_object_mut().expect("session metadata serializes to an object");
    let session_slots = slots.iter().filter(|slot| slot.on == MetadataFile::Session);
    for slot in session_slots {
      for field in &slot.fields {
        object.entry(field.name.to_string()).or_insert_with(|| field.default.clone());
      }
    }
    value
  }

  /// Parse metadata and enforce the v2 session schema.
  pub fn from_json(raw: &str, path: Option<&str>) -> StoreResult<Self> {
    let value: Value = serde_json::from_str(raw).map_err(|error| {
      StoreError::new(match path {
        Some(path) => format!("{path}: invalid session metadata: {error}"),
        None => format!("invalid session metadata: {error}"),
      })
    })?;
    if let Some(object) = value.as_object()
      && (object.get("profile").is_none_or(Value::is_null)
        || object
          .get(SCHEMA_VERSION_FIELD)
          .is_some_and(|version| version.as_i64() != Some(2) && version.as_f64() != Some(2.0)))
    {
      let location = path.map_or_else(String::new, |path| format!("{path}: "));
      return Err(StoreError::new(format!(
        "{location}session metadata requires a schema_version 2 profile; {V1_SESSION_CONVERSION_GUIDANCE}"
      )));
    }
    serde_json::from_value(value).map_err(|error| {
      StoreError::new(match path {
        Some(path) => format!("{path}: invalid session metadata: {error}"),
        None => format!("invalid session metadata: {error}"),
      })
    })
  }

  /// Render metadata in model field order, excluding runtime-only fields used by saves.
  pub fn to_json_string(&self, slots: &[MetadataSlot], exclude_transient: bool) -> String {
    let mut declared = Vec::new();
    push(&mut declared, "id", &self.id);
    push(&mut declared, "name", &self.name);
    push(&mut declared, STATUS_FIELD, &self.status);
    push(&mut declared, HAS_UNREAD, &self.has_unread);
    push(&mut declared, LAST_SEEN_SEQ, &self.last_seen_seq);
    push(&mut declared, LAST_VIEWED_AT, &self.last_viewed_at);
    if !exclude_transient {
      push(&mut declared, HAS_RUNNING_TASKS, &self.has_running_tasks);
      push(&mut declared, WORK_STATE, &self.work_state);
      push(&mut declared, HAS_PENDING_TRIGGER, &self.has_pending_trigger);
      push(&mut declared, NEXT_TRIGGER_AT, &self.next_trigger_at);
      push(&mut declared, HAS_PENDING_PLAN_APPROVAL, &self.has_pending_plan_approval);
    }
    push(&mut declared, "starred", &self.starred);
    if !exclude_transient {
      push(&mut declared, THINKING_SINCE, &self.thinking_since);
      push(&mut declared, RUN_BACKEND, &self.run_backend);
    }
    push(&mut declared, CREATED_AT_FIELD, &self.created_at);
    push(&mut declared, UPDATED_AT_FIELD, &self.updated_at);
    push(&mut declared, CC_SESSION_ID_FIELD, &self.cc_session_id);
    push(&mut declared, CC_SESSION_STARTED_AT, &self.cc_session_started_at);
    push(&mut declared, BACKEND_FIELD, &self.backend);
    if !exclude_transient {
      push(&mut declared, SCHEDULE_CRON, &self.schedule_cron);
      push(&mut declared, SCHEDULE_ENABLED, &self.schedule_enabled);
      push(&mut declared, SCHEDULE_NEXT_RUN, &self.schedule_next_run);
      push(&mut declared, SCHEDULE_TIMEZONE, &self.schedule_timezone);
      push(&mut declared, SCHEDULE_ALLOW_FAILURE, &self.schedule_allow_failure);
    }
    push(&mut declared, PARENT_SESSION_ID, &self.parent_session_id);
    push(&mut declared, SUCCESSOR_SESSION_ID, &self.successor_session_id);
    push(&mut declared, SCHEMA_VERSION_FIELD, &self.schema_version);
    push(&mut declared, TASK_PARENT_ID_FIELD, &self.task_parent_id);
    push(&mut declared, "profile", &self.profile);
    push(&mut declared, "task", &self.task);
    push(&mut declared, "created_by_event", &self.created_by_event);
    push(&mut declared, "origin_ref", &self.origin_ref);
    push(&mut declared, "subtree_prompt_ref", &self.subtree_prompt_ref);
    push(&mut declared, "node_prompt_ref", &self.node_prompt_ref);
    push(&mut declared, "native_prompt_hash", &self.native_prompt_hash);
    push(&mut declared, NATIVE_BACKEND, &self.native_backend);
    push(&mut declared, NATIVE_MODEL, &self.native_model);
    push(&mut declared, ROUND_RATINGS, &self.round_ratings);
    push(&mut declared, "group", &self.group);
    push(&mut declared, ARCHIVE_OFFSET, &self.archive_offset);
    finish_metadata(declared, &self.extra, slots, MetadataFile::Session)
  }

  /// Set an unregistered or registered top-level metadata key.
  pub fn set_extra(&mut self, name: impl Into<String>, value: Value) {
    self.extra.insert(name.into(), value);
  }

  /// Read an extra top-level key.
  pub fn extra(&self, name: &str) -> Option<&Value> {
    self.extra.get(name)
  }

  pub fn needs_images(&self) -> bool {
    self.task.as_ref().is_some_and(|task| task.needs_images)
  }

  /// The ssh alias of the improve host that this run's process executes on, when its task names one. A run with a host
  /// executes beyond this machine, so every decision of where a run executes reads this accessor.
  pub fn improve_host(&self) -> Option<&str> {
    self.task.as_ref().and_then(|task| task.improve_host.as_deref())
  }

  /// Whether the session's approver is its parent node. A session without a task is user-approved. The status set
  /// refuses a non-empty Waiting on you list for a parent-approved session, and the turn-end checkpoint reads the same
  /// predicate, so the two decide the session the same way.
  pub fn parent_approved(&self) -> bool {
    self.task.as_ref().is_some_and(|task| task.approver == TaskApprover::Parent)
  }
}

// The metadata.json file rules. Session, thread and run `metadata.json` are one file kind the store owns.
// The readers below open, read and decode the file for every caller, so a change to the format, the location or the
// bad-file handling happens here. `read_metadata_value` is also the store's one whole-file decode of a stored JSON
// document, which the trigger files read through.

/// Why a stored JSON file could not be read or decoded. Like `chat_events::LogReadError`, the error carries the kind of
/// the failure, and the caller decides what a missing file and each failure mean.
#[derive(Debug)]
pub enum MetadataReadError {
  /// The file could not be opened or read as text.
  Io(std::io::Error),
  /// The file's text is not one JSON value the reader accepts. The message is the decoder's own.
  Json(String),
}

impl MetadataReadError {
  /// The I/O kind of the failure. A value that is not JSON is `InvalidData`, as a read that rejects bytes reports.
  pub fn kind(&self) -> ErrorKind {
    match self {
      Self::Io(error) => error.kind(),
      Self::Json(_) => ErrorKind::InvalidData,
    }
  }
}

impl Display for MetadataReadError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    match self {
      Self::Io(error) => Display::fmt(error, f),
      Self::Json(message) => f.write_str(message),
    }
  }
}

impl std::error::Error for MetadataReadError {}

/// The one decoder of a metadata document: the JSON value its text holds.
pub(crate) fn decode_metadata(text: &str) -> Result<Value, serde_json::Error> {
  serde_json::from_str(text)
}

impl From<std::io::Error> for MetadataReadError {
  fn from(error: std::io::Error) -> Self {
    Self::Io(error)
  }
}

/// Read a metadata file and decode its text. A missing file is `Err` with `NotFound`, so the caller decides whether that
/// means no document. A damaged file answers from its sibling ([`fsutil::read_json_replaced`]).
pub(crate) fn read_metadata_with<T>(
  path: &Path,
  decode: impl Fn(&str) -> Result<T, MetadataReadError>,
) -> Result<T, MetadataReadError> {
  charliebot_core::read_tally::note(path);
  fsutil::read_json_replaced(path, decode)
}

/// Read a metadata file as its JSON value: the store's one decode of a stored JSON document's text, which the
/// trigger files read through too. A missing file is `Err` with `NotFound`, and a value that is not an object is
/// still a value, so the caller decides what each means.
pub fn read_metadata_value(path: &Path) -> Result<Value, MetadataReadError> {
  read_metadata_with(path, |text| {
    decode_metadata(text).map_err(|error| MetadataReadError::Json(error.to_string()))
  })
}

/// Read a metadata file as its JSON object, `None` when the value is not an object. A missing file is `Err` with
/// `NotFound`, so the caller decides whether that means no document.
pub fn read_metadata_object(path: &Path) -> Result<Option<Map<String, Value>>, MetadataReadError> {
  Ok(read_metadata_value(path)?.as_object().cloned())
}

/// Read one session's metadata file as typed session metadata, `None` when the file is missing or empty or blank.
/// The typed read is `SessionMetadata::from_json`, which enforces the v2 session schema.
pub fn read_session_metadata(path: &Path) -> Result<Option<SessionMetadata>, MetadataReadError> {
  let read = read_metadata_with(path, |text| {
    if text.trim().is_empty() {
      return Ok(None);
    }
    SessionMetadata::from_json(text, Some(&path.to_string_lossy()))
      .map(Some)
      .map_err(|error| MetadataReadError::Json(error.to_string()))
  });
  match read {
    Err(MetadataReadError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
    other => other,
  }
}

/// The document at `path`, or `None` when the file does not exist, cannot be read, or is not JSON, or when it is JSON
/// null. Invalid UTF-8 fails the read, and so does a document the store cannot hold, such as `NaN`. A read or a parse
/// that answers `None` logs `log_event` at debug level and answers `None`.
pub fn read_metadata(path: &Path, log_event: &str) -> anyhow::Result<Option<Value>> {
  // `Path::exists` reads a failed stat as absent, and nothing is logged for that.
  if std::fs::metadata(path).is_err() {
    return Ok(None);
  }
  let bytes = match std::fs::read(path) {
    Ok(bytes) => bytes,
    Err(error) => {
      tracing::debug!(path = %path.display(), error = %error, "{log_event}");
      return Ok(None);
    }
  };
  let text =
    String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", path.display()))?;
  match serde_json::from_str::<Value>(&text) {
    Ok(Value::Null) => Ok(None),
    Ok(value) => Ok(Some(value)),
    Err(error) => match non_finite_constant(&text) {
      Some(constant) => {
        Err(anyhow::anyhow!("{}: JSON value {constant} is not representable", path.display()))
      }
      None => {
        tracing::debug!(path = %path.display(), error = %error, "{log_event}");
        Ok(None)
      }
    },
  }
}

fn push<T: Serialize>(fields: &mut Vec<(&'static str, Value)>, name: &'static str, value: &T) {
  fields.push((name, serde_json::to_value(value).expect("metadata fields serialize to JSON")));
}

fn finish_metadata(
  fields: Vec<(&'static str, Value)>,
  extras: &Map<String, Value>,
  slots: &[MetadataSlot],
  on: MetadataFile,
) -> String {
  let mut output = Map::new();
  let mut placed_slots = HashSet::new();
  for (name, value) in fields {
    output.insert(name.to_string(), value);
    let slots_after_name =
      slots.iter().enumerate().filter(|(_, slot)| slot.on == on && slot.after == Some(name));
    for (index, slot) in slots_after_name {
      place_slot(&mut output, extras, slot);
      placed_slots.insert(index);
    }
  }
  let slots_on = slots.iter().enumerate().filter(|(_, slot)| slot.on == on);
  for (index, slot) in slots_on {
    if slot.after.is_none() || !placed_slots.contains(&index) {
      place_slot(&mut output, extras, slot);
      placed_slots.insert(index);
    }
  }
  let owned: HashSet<&str> = slots
    .iter()
    .filter(|slot| slot.on == on)
    .flat_map(|slot| slot.fields.iter().map(|field| field.name))
    .collect();
  for (name, value) in extras {
    if !owned.contains(name.as_str()) {
      output.insert(name.clone(), value.clone());
    }
  }
  text_repr::model_json_dumps(&Value::Object(output), &MODEL_JSON)
}

fn place_slot(output: &mut Map<String, Value>, extras: &Map<String, Value>, slot: &MetadataSlot) {
  for field in &slot.fields {
    output.insert(
      field.name.to_string(),
      extras.get(field.name).cloned().unwrap_or_else(|| field.default.clone()),
    );
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::store::test_support::probe_slots as sample_slots;
  use charliebot_core::metadata_slot::SlotField;
  use serde_json::json;

  #[test]
  fn round_ratings_preserve_order_when_set_and_readded() {
    let mut ratings = RoundRatings(vec![
      ("round-a".to_string(), RoundRating::ThumbsUp),
      ("round-b".to_string(), RoundRating::ThumbsDown),
    ]);

    ratings.set("round-a".to_string(), Some(RoundRating::ThumbsDown));
    ratings.set("round-b".to_string(), None);
    ratings.set("round-b".to_string(), Some(RoundRating::ThumbsUp));

    assert_eq!(
      ratings.0,
      vec![
        ("round-a".to_string(), RoundRating::ThumbsDown),
        ("round-b".to_string(), RoundRating::ThumbsUp),
      ]
    );
  }

  #[test]
  fn requester_words_heading_line_finds_only_the_exact_heading() {
    let spec = "## Goal\n\nDo the work.\n\n## Requester Words \n\
- 「do it」 (session 11111111-2222-4333-8444-555555555555, user)\n";
    assert_eq!(requester_words_heading_line(spec), Some(4));
    assert_eq!(requester_words_heading_line("## Goal\n\nDo the work.\n"), None);
    assert_eq!(requester_words_heading_line("### Requester Words\n"), None);
    assert_eq!(requester_words_heading_line("## Requester Words and more\n"), None);
  }

  #[test]
  fn slots_keep_their_position_and_unknown_values_stay_last() {
    let mut session = SessionMetadata::new("synthetic-id", "session", TaskProfile::Manager);
    session.set_extra("probe_note", json!("hello"));
    session.set_extra("left_by_deleted_package", json!({"nested": [1, 2]}));
    let value: Value =
      serde_json::from_str(&session.to_json_string(&sample_slots(), true)).unwrap();
    let keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
    let group = keys.iter().position(|key| *key == "group").unwrap();
    assert_eq!(&keys[group + 1..group + 3], &["probe_note", "probe_count"]);
    assert_eq!(keys.last(), Some(&"left_by_deleted_package"));
    assert_eq!(value["probe_count"], 0);
  }

  #[test]
  fn declared_field_lists_name_the_keys_their_writers_produce() {
    let session = SessionMetadata::new("synthetic-id", "session", TaskProfile::Manager);
    let session_keys: Value = serde_json::from_str(&session.to_json_string(&[], false)).unwrap();
    let thread: ThreadMetadata =
      serde_json::from_str(r#"{"session_id":"synthetic-session","description":"synthetic"}"#)
        .unwrap();
    let thread_keys = serde_json::to_value(&thread).unwrap();
    let sorted_keys = |value: &Value| -> Vec<String> {
      let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
      keys.sort();
      keys
    };
    let sorted_names = |declared: &[&str]| -> Vec<String> {
      let mut names: Vec<String> = declared.iter().map(|name| name.to_string()).collect();
      names.sort();
      names
    };
    assert_eq!(sorted_keys(&session_keys), sorted_names(SESSION_DECLARED_FIELDS));
    assert_eq!(sorted_keys(&thread_keys), sorted_names(THREAD_DECLARED_FIELDS));
  }

  #[test]
  fn response_value_supplies_session_model_and_slot_defaults_for_legacy_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(charliebot_core::metadata_slot::METADATA_FILE_NAME);
    std::fs::write(&path, r#"{"name":"Synthetic","profile":"manager"}"#).unwrap();
    let metadata =
      SessionMetadata::from_json(&std::fs::read_to_string(path).unwrap(), None).unwrap();
    let slots = vec![MetadataSlot {
      owner: "synthetic",
      on: MetadataFile::Session,
      after: None,
      fields: vec![
        SlotField { name: "route", default: Value::Null },
        SlotField { name: "backend_from_pool", default: json!(false) },
        SlotField { name: "web_status", default: Value::Null },
        SlotField { name: "discord_origin", default: Value::Null },
        SlotField { name: "discord_fixture_id", default: Value::Null },
        SlotField { name: "claude_account", default: Value::Null },
        SlotField { name: "slack_fixture_ts", default: Value::Null },
        SlotField { name: "slack_origin", default: Value::Null },
      ],
    }];

    let value = metadata.to_response_value(&slots);
    let object = value.as_object().unwrap();
    let expected_fields = [
      "id",
      "name",
      "status",
      "has_unread",
      "last_seen_seq",
      "last_viewed_at",
      "has_running_tasks",
      "work_state",
      "has_pending_trigger",
      "next_trigger_at",
      "has_pending_plan_approval",
      "starred",
      "thinking_since",
      "run_backend",
      "created_at",
      "updated_at",
      "cc_session_id",
      "cc_session_started_at",
      "backend",
      "schedule_cron",
      "schedule_enabled",
      "schedule_next_run",
      "schedule_timezone",
      "schedule_allow_failure",
      "parent_session_id",
      "successor_session_id",
      "schema_version",
      "task_parent_id",
      "profile",
      "task",
      "created_by_event",
      "origin_ref",
      "subtree_prompt_ref",
      "node_prompt_ref",
      "native_prompt_hash",
      "native_backend",
      "native_model",
      "round_ratings",
      "group",
      "archive_offset",
      "route",
      "backend_from_pool",
      "web_status",
      "discord_origin",
      "discord_fixture_id",
      "claude_account",
      "slack_fixture_ts",
      "slack_origin",
    ];
    let actual_fields: std::collections::BTreeSet<&str> =
      object.keys().map(String::as_str).collect();
    let expected_fields: std::collections::BTreeSet<&str> = expected_fields.into_iter().collect();
    assert_eq!(actual_fields, expected_fields);

    let expected_defaults = [
      ("name", json!("Synthetic")),
      ("status", json!("active")),
      ("has_unread", json!(false)),
      ("last_seen_seq", Value::Null),
      ("last_viewed_at", Value::Null),
      ("has_running_tasks", json!(false)),
      ("work_state", Value::Null),
      ("has_pending_trigger", json!(false)),
      ("next_trigger_at", Value::Null),
      ("has_pending_plan_approval", json!(false)),
      ("starred", json!(false)),
      ("thinking_since", Value::Null),
      ("run_backend", Value::Null),
      ("cc_session_id", Value::Null),
      ("cc_session_started_at", Value::Null),
      ("backend", json!("")),
      ("schedule_cron", Value::Null),
      ("schedule_enabled", Value::Null),
      ("schedule_next_run", Value::Null),
      ("schedule_timezone", Value::Null),
      ("schedule_allow_failure", Value::Null),
      ("parent_session_id", Value::Null),
      ("successor_session_id", Value::Null),
      ("schema_version", json!(2)),
      ("task_parent_id", Value::Null),
      ("profile", json!("manager")),
      ("task", Value::Null),
      ("created_by_event", Value::Null),
      ("origin_ref", Value::Null),
      ("subtree_prompt_ref", Value::Null),
      ("node_prompt_ref", Value::Null),
      ("native_prompt_hash", Value::Null),
      ("native_backend", Value::Null),
      ("native_model", Value::Null),
      ("round_ratings", json!({})),
      ("group", Value::Null),
      ("archive_offset", json!(0)),
      ("route", Value::Null),
      ("backend_from_pool", json!(false)),
      ("web_status", Value::Null),
      ("discord_origin", Value::Null),
      ("discord_fixture_id", Value::Null),
      ("claude_account", Value::Null),
      ("slack_fixture_ts", Value::Null),
      ("slack_origin", Value::Null),
    ];
    for (field, expected) in &expected_defaults {
      assert_eq!(&value[*field], expected, "Python SessionMetadata default for {field}");
    }
    assert!(uuid::Uuid::parse_str(value["id"].as_str().unwrap()).is_ok());
    UtcDateTime::parse(value["created_at"].as_str().unwrap()).unwrap();
    UtcDateTime::parse(value["updated_at"].as_str().unwrap()).unwrap();
  }

  #[test]
  fn aware_datetimes_render_with_six_digits_and_utc_suffix() {
    let value = UtcDateTime::parse("2026-01-01T00:00:00.123400+00:00").unwrap();
    assert_eq!(value.to_string(), "2026-01-01T00:00:00.123400Z");
    assert_eq!(
      UtcDateTime::parse("2026-01-01T00:00:00").unwrap().to_string(),
      "2026-01-01T00:00:00Z"
    );
  }

  #[test]
  fn floats_render_as_pydantic_model_json() {
    // Pinned to the bytes the metadata writer produces.
    let cases = [
      ("1e16", "1e16"),
      ("1.5e-7", "1.5e-7"),
      ("1e22", "1e22"),
      ("1e308", "1e308"),
      ("1e-5", "0.00001"),
      ("0.0001", "0.0001"),
      ("1234567890123456.0", "1234567890123456.0"),
      ("-0.0", "-0.0"),
    ];
    for (input, expected) in cases {
      let mut session = SessionMetadata::new("synthetic-id", "session", TaskProfile::Manager);
      session.set_extra("probe", serde_json::from_str::<Value>(input).unwrap());
      let text = session.to_json_string(&[], true);
      assert!(text.contains(&format!("\"probe\": {expected}\n")), "{input} rendered as {text}");
    }
  }

  /// A task spec with no `improve_host` writes no such field, so a session written before the key reads the same, and a
  /// keyed spec round-trips its host.
  #[test]
  fn improve_host_is_written_only_when_set() {
    let plain = TaskSpec {
      goal: "ship".to_string(),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: None,
      needs_images: false,
      force_push_branch: None,
    };
    let plain_json = serde_json::to_string(&plain).unwrap();
    assert_eq!(
      plain_json,
      r#"{"goal":"ship","repo_path":null,"base_branch":null,"task_type":null,"keep_worktree":false,"cold_read":null}"#,
    );
    let keyed = TaskSpec {
      goal: plain.goal,
      repo_path: plain.repo_path,
      base_branch: plain.base_branch,
      task_type: plain.task_type,
      keep_worktree: plain.keep_worktree,
      cold_read: plain.cold_read,
      approver: plain.approver,
      improve_host: Some("remote-test-host".to_string()),
      needs_images: false,
      force_push_branch: None,
    };
    let keyed_json = serde_json::to_value(&keyed).unwrap();
    assert_eq!(keyed_json["improve_host"], "remote-test-host");
    assert_eq!(serde_json::from_value::<TaskSpec>(keyed_json).unwrap(), keyed);
  }

  #[test]
  fn task_spec_checks_cold_read_payload_consistency() {
    assert!(serde_json::from_str::<TaskSpec>(r#"{"task_type":"cold-read"}"#).is_err());
    assert!(
      serde_json::from_str::<TaskSpec>(
        r#"{"task_type":"verify","cold_read":{"page_path":"x","genre":"y","trigger":"z"}}"#
      )
      .is_err()
    );
    assert!(
      serde_json::from_str::<TaskSpec>(
        r#"{"task_type":"cold-read","cold_read":{"page_path":"x","genre":"y","trigger":"z"}}"#
      )
      .is_ok()
    );
  }

  #[test]
  fn task_spec_nested_records_tolerate_fields_a_newer_release_wrote() {
    // A newer release may add fields to the stored task record; the read drops them and keeps the known fields.
    let spec: TaskSpec = serde_json::from_str(
      r#"{"goal":"check","task_type":"cold-read","future_field":1,
          "cold_read":{"page_path":"p","genre":"g","trigger":"t","future_nested":2}}"#,
    )
    .unwrap();
    assert_eq!(spec.goal, "check");
    let cold_read = spec.cold_read.as_ref().unwrap();
    assert_eq!(cold_read.page_path, "p");

    let event_ref: EventRef =
      serde_json::from_str(r#"{"session_id":"s","event_id":"e","future_field":3}"#).unwrap();
    assert_eq!(event_ref.event_id.as_deref(), Some("e"));

    // The known fields round-trip through a write and a second read; the unknown fields are not written back.
    let written = serde_json::to_value(&spec).unwrap();
    assert!(written.get("future_field").is_none());
    assert!(written["cold_read"].get("future_nested").is_none());
    assert_eq!(serde_json::from_value::<TaskSpec>(written).unwrap(), spec);

    let event_written = serde_json::to_value(&event_ref).unwrap();
    assert!(event_written.get("future_field").is_none());
    assert_eq!(serde_json::from_value::<EventRef>(event_written).unwrap(), event_ref);
  }

  #[test]
  fn the_cold_read_spec_serializes_under_the_consts_its_routes_read() {
    let spec = ColdReadSpec {
      page_path: "artifacts/page.html".to_string(),
      genre: "sitrep".to_string(),
      trigger: "where are we?".to_string(),
    };
    let value = serde_json::to_value(&spec).expect("a cold-read spec serializes");
    let mut keys: Vec<&str> = value
      .as_object()
      .expect("a cold-read spec is an object")
      .keys()
      .map(String::as_str)
      .collect();
    keys.sort_unstable();
    let mut owned = [COLD_READ_PAGE_PATH_FIELD, COLD_READ_GENRE_FIELD, COLD_READ_TRIGGER_FIELD];
    owned.sort_unstable();
    assert_eq!(keys, owned);
  }

  #[test]
  fn v1_metadata_refusal_explains_how_to_restore_the_conversion_script() {
    let error = SessionMetadata::from_json(r#"{"id":"legacy","name":"legacy"}"#, None).unwrap_err();
    let message = error.to_string();
    assert!(
      message.ends_with(&format!(
        "session metadata requires a schema_version 2 profile; {V1_SESSION_CONVERSION_GUIDANCE}"
      )),
      "{message}"
    );
    assert!(message.contains("the conversion script was deleted"), "{message}");
    assert!(message.contains("scripts/v1_session_conversion.py"), "{message}");
    assert!(message.contains("git worktree add <dir> e2f27b133"), "{message}");
  }

  /// A metadata file holding `text` in a fresh temporary directory.
  fn metadata_with(text: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("metadata.json");
    std::fs::write(&path, text).expect("write the metadata file");
    (dir, path)
  }

  #[test]
  fn read_metadata_value_decodes_the_document_and_reports_a_missing_file_by_kind() {
    let (_dir, path) = metadata_with(br#"{"profile": "manager"}"#);
    let value = super::read_metadata_value(&path).unwrap();
    assert_eq!(value["profile"], "manager");

    let missing = super::read_metadata_value(&path.with_extension("absent")).unwrap_err();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(missing.to_string(), "No such file or directory (os error 2)");
  }

  #[test]
  fn read_metadata_value_reports_bad_text_and_an_invalid_utf8_file_as_failures() {
    let (_dir, path) = metadata_with(b"{not json");
    let error = super::read_metadata_value(&path).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "key must be a string at line 1 column 2");

    let (_dir, path) = metadata_with(b"\xff");
    let error = super::read_metadata_value(&path).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "stream did not contain valid UTF-8");
  }

  #[test]
  fn read_metadata_object_answers_none_for_a_value_that_is_not_an_object() {
    let (_dir, path) = metadata_with(b"[1, 2]");
    assert_eq!(super::read_metadata_object(&path).unwrap(), None);

    let (_dir, path) = metadata_with(br#"{"profile": "worker"}"#);
    let object = super::read_metadata_object(&path).unwrap().expect("the object");
    assert_eq!(object["profile"], "worker");
  }

  #[test]
  fn read_session_metadata_answers_none_for_a_missing_file_and_fails_a_v1_file() {
    let (_dir, path) = metadata_with(br#"{"name": "Synthetic", "profile": "manager"}"#);
    let metadata = super::read_session_metadata(&path).unwrap().expect("the metadata");
    assert_eq!(metadata.name, "Synthetic");

    let missing = super::read_session_metadata(&path.with_extension("absent")).unwrap();
    assert_eq!(missing, None);

    let (_dir, legacy) = metadata_with(br#"{"id": "legacy"}"#);
    let error = super::read_session_metadata(&legacy).unwrap_err();
    assert!(error.to_string().contains("schema_version 2 profile"), "{error}");
  }

  #[test]
  fn read_session_metadata_answers_none_for_an_empty_or_blank_file() {
    let (_dir, empty) = metadata_with(b"");
    assert_eq!(super::read_session_metadata(&empty).unwrap(), None);
    let (_dir, blank) = metadata_with(b"  \n  ");
    assert_eq!(super::read_session_metadata(&blank).unwrap(), None);
  }

  #[test]
  fn read_metadata_answers_none_for_every_none_and_fails_a_nan_document() {
    let (_dir, path) = metadata_with(br#"{"profile": "manager"}"#);
    assert_eq!(
      super::read_metadata(&path, "probe_read_failed").unwrap().unwrap()["profile"],
      "manager"
    );

    for text in [b"".as_slice(), b"null".as_slice(), b"{not json".as_slice()] {
      let (_dir, path) = metadata_with(text);
      assert_eq!(super::read_metadata(&path, "probe_read_failed").unwrap(), None, "{text:?}");
    }
    // A document that parses but is not an object is still a document.
    let (_dir, path) = metadata_with(b"[1]");
    assert_eq!(super::read_metadata(&path, "probe_read_failed").unwrap().unwrap()[0], 1);

    let (_dir, path) = metadata_with(b"NaN");
    let error = super::read_metadata(&path, "probe_read_failed").unwrap_err();
    assert_eq!(
      error.to_string(),
      format!("{}: JSON value NaN is not representable", path.display())
    );
  }
}
