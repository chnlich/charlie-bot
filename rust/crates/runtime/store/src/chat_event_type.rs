//! The chat event types and system subtypes that the store folds replay.
//!
//! The matches that decide what a type does name every variant, handled or ignored, with no wildcard arm: `is_builtin`,
//! the rendering of built-in types, the run summaries, the subtype matches of system records, and the folds that replay
//! stored records (the task tree, the run records, the socket frames and the message intervals). A variant that one of
//! these leaves out fails the build.
//!
//! The variants are the names that production writers emit, that the store's recorded chat and subagent logs carry,
//! and that the usage fold names. A `type` value outside them is `Unnamed`: the replay pass that meets it counts it
//! through [`UnnamedPass`], which logs each unnamed name once when the pass ends, and the fold goes on. A writer added
//! later shows up in that log until its name is added here. `ChatEventType::of` and `SystemSubtype::of` are the only
//! places that map a stored string to a variant. The usage fold matches stored strings itself, and a test feeds it every
//! name in `NAMED_CHAT_EVENT_TYPES` and `NAMED_SYSTEM_SUBTYPES`.

use std::collections::BTreeMap;

use charliebot_core::event_types::{self, EventFields};
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::text_repr::is_truthy;

use crate::run_logs;

/// The event types that carry chat content: the facts fold reads only their `id` and `type`.
pub(crate) const CHAT_CONTENT_TYPES: [&str; 8] = [
  event_types::ASSISTANT,
  event_types::SYSTEM,
  event_types::RESULT,
  event_types::TOOL_USE,
  event_types::TOOL_RESULT,
  event_types::THINKING,
  event_types::RATE_LIMIT_EVENT,
  event_types::MASTER_DONE,
];

/// Whether a line of `event_type` is chat content: a [`CHAT_CONTENT_TYPES`] type, or `user` whose
/// `content` is not a string (`content_is_str` says whether it is). The scan keeps only a stand-in
/// of such a line, and the message rows give it no row, whatever other fields it carries, so a
/// full event and its stand-in answer alike.
pub(crate) fn is_chat_content(event_type: &str, content_is_str: bool) -> bool {
  CHAT_CONTENT_TYPES.contains(&event_type) || (event_type == event_types::USER && !content_is_str)
}

/// Whether a record is a legacy session marker with no event type.
pub fn is_untyped_session_marker<E: EventFields>(event: &E) -> bool {
  event.field("type").is_none_or(E::is_null) && event.field("session_id").is_some_and(is_truthy)
}

/// The stored `type` of a chat record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChatEventType {
  AutoReplySkipped,
  AutoReplySeen,
  AutoReplyHeld,
  DiscordReply,
  SlackReply,
  ColdReadCheck,
  WebAskCheck,
  DraftFailed,
  DraftRegistered,
  DraftSent,
  DraftWithdrawn,
  DraftHeld,
  DiscordAck,
  WebStatusConfirmed,
  Assistant,
  System,
  ContextCompacted,
  Result,
  AgentMessage,
  AssistantError,
  BackendOverlayInactive,
  BackendOverlayUndeclared,
  BackendSwitched,
  ChildReport,
  CloneStart,
  ContextCompactFailed,
  HandlerResult,
  MasterDone,
  ModelFallbackNotice,
  PromptChanged,
  ResumeContextDropped,
  RunDelivery,
  RunFinished,
  RunHeader,
  RunLaunchWithheld,
  RunStopRequested,
  ScheduledRunSkipped,
  ScheduledTrigger,
  SessionAttached,
  SessionRenamed,
  TaskCloseRequested,
  TaskClosed,
  TaskCreated,
  TaskDelegated,
  TaskImported,
  TaskInputAcknowledged,
  ListenerMoved,
  TaskReopened,
  TaskTriggered,
  Thinking,
  ToolResult,
  ToolUse,
  User,
  WebReply,
  WebReplyNotice,
  WebReplyCheck,
  WebStatus,
  TurnHooks,
  MessageSent,
  ContinuationRan,
  FeishuAck,
  SlackAck,
  InputDelivered,
  ImproveFailed,
  ImproveIterationCompleted,
  Error,
  Message,
  Text,
  QuotaFailover,
  FeishuReply,
  PolicyTableChanged,
  WorkerSummary,
  RunEnd,
  RunError,
  TaskReparented,
  ClaudeAccountLoginRequired,
  CommandLifecycle,
  FeatureEvent,
  RateLimitEvent,
  Stream,
  WebStatusSubtree,
  AiTitle,
  AtisLatch,
  Attachment,
  Command,
  Context,
  CostState,
  FileHistorySnapshot,
  FileWrite,
  ImproveCompleted,
  ImproveStopped,
  LastPrompt,
  Mode,
  Observation,
  PermissionMode,
  PrLink,
  QueueOperation,
  Session,
  Thought,
  ToolProgress,
  /// A record with no `type` field.
  Untyped,
  /// A `type` value that no variant names.
  Unnamed(String),
}

/// The `type` values that only the folds name: no writer constant exists for them.
const MESSAGE: &str = "message";
const TEXT: &str = "text";

/// Builds [`ChatEventType::of`] and [`NAMED_CHAT_EVENT_TYPES`] from one table of stored names and their variants.
macro_rules! named_chat_event_types {
  ($($name:path => $variant:ident,)+) => {
    /// Every `type` value that a variant names. A fold that matches the stored string, outside this module, is tested
    /// against this list.
    pub const NAMED_CHAT_EVENT_TYPES: &[&str] = &[$($name),+];

    impl ChatEventType {
      /// The variant that a record's `type` field names.
      pub(crate) fn of(name: Option<&str>) -> Self {
        match name {
          None => Self::Untyped,
          $(Some($name) => Self::$variant,)+
          Some(other) => Self::Unnamed(other.to_string()),
        }
      }
    }
  };
}

named_chat_event_types! {
  event_types::DISCORD_REPLY => DiscordReply,
  event_types::SLACK_REPLY => SlackReply,
  event_types::COLD_READ_CHECK => ColdReadCheck,
  event_types::WEB_ASK_CHECK => WebAskCheck,
  event_types::DRAFT_FAILED => DraftFailed,
  event_types::DRAFT_REGISTERED => DraftRegistered,
  event_types::DRAFT_SENT => DraftSent,
  event_types::DRAFT_WITHDRAWN => DraftWithdrawn,
  event_types::DRAFT_HELD => DraftHeld,
  event_types::AUTO_REPLY_SKIPPED => AutoReplySkipped,
  event_types::AUTO_REPLY_SEEN => AutoReplySeen,
  event_types::AUTO_REPLY_HELD => AutoReplyHeld,
  event_types::DISCORD_ACK => DiscordAck,
  event_types::WEB_STATUS_CONFIRMED => WebStatusConfirmed,
  event_types::ASSISTANT => Assistant,
  event_types::SYSTEM => System,
  event_types::CONTEXT_COMPACTED => ContextCompacted,
  event_types::RESULT => Result,
  event_types::AGENT_MESSAGE => AgentMessage,
  event_types::ASSISTANT_ERROR => AssistantError,
  event_types::BACKEND_OVERLAY_INACTIVE => BackendOverlayInactive,
  event_types::BACKEND_OVERLAY_UNDECLARED => BackendOverlayUndeclared,
  event_types::BACKEND_SWITCHED => BackendSwitched,
  event_types::CHILD_REPORT => ChildReport,
  event_types::CLONE_START => CloneStart,
  event_types::CONTEXT_COMPACT_FAILED => ContextCompactFailed,
  event_types::HANDLER_RESULT => HandlerResult,
  event_types::MASTER_DONE => MasterDone,
  event_types::MODEL_FALLBACK_NOTICE => ModelFallbackNotice,
  event_types::PROMPT_CHANGED => PromptChanged,
  event_types::RESUME_CONTEXT_DROPPED => ResumeContextDropped,
  event_types::RUN_DELIVERY => RunDelivery,
  event_types::RUN_FINISHED => RunFinished,
  event_types::RUN_HEADER => RunHeader,
  event_types::RUN_LAUNCH_WITHHELD => RunLaunchWithheld,
  event_types::RUN_STOP_REQUESTED => RunStopRequested,
  event_types::SCHEDULED_RUN_SKIPPED => ScheduledRunSkipped,
  event_types::SCHEDULED_TRIGGER => ScheduledTrigger,
  event_types::SESSION_ATTACHED => SessionAttached,
  event_types::SESSION_RENAMED => SessionRenamed,
  event_types::TASK_CLOSE_REQUESTED => TaskCloseRequested,
  event_types::TASK_CLOSED => TaskClosed,
  event_types::TASK_CREATED => TaskCreated,
  event_types::TASK_DELEGATED => TaskDelegated,
  event_types::TASK_IMPORTED => TaskImported,
  event_types::TASK_INPUT_ACKNOWLEDGED => TaskInputAcknowledged,
  event_types::LISTENER_MOVED => ListenerMoved,
  event_types::TASK_REOPENED => TaskReopened,
  event_types::TASK_TRIGGERED => TaskTriggered,
  event_types::THINKING => Thinking,
  event_types::TOOL_RESULT => ToolResult,
  event_types::TOOL_USE => ToolUse,
  event_types::USER => User,
  event_types::WEB_REPLY => WebReply,
  event_types::WEB_REPLY_NOTICE => WebReplyNotice,
  event_types::WEB_REPLY_CHECK => WebReplyCheck,
  event_types::WEB_STATUS => WebStatus,
  event_types::TURN_HOOKS => TurnHooks,
  event_types::MESSAGE_SENT => MessageSent,
  event_types::CONTINUATION_RAN => ContinuationRan,
  event_types::FEISHU_ACK => FeishuAck,
  event_types::SLACK_ACK => SlackAck,
  event_types::INPUT_DELIVERED => InputDelivered,
  event_types::IMPROVE_FAILED => ImproveFailed,
  event_types::IMPROVE_ITERATION_COMPLETED => ImproveIterationCompleted,
  event_types::ERROR => Error,
  MESSAGE => Message,
  TEXT => Text,
  event_types::QUOTA_FAILOVER => QuotaFailover,
  event_types::FEISHU_REPLY => FeishuReply,
  event_types::POLICY_TABLE_CHANGED => PolicyTableChanged,
  event_types::WORKER_SUMMARY => WorkerSummary,
  event_types::RUN_END => RunEnd,
  event_types::RUN_ERROR => RunError,
  event_types::TASK_REPARENTED => TaskReparented,
  event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED => ClaudeAccountLoginRequired,
  event_types::COMMAND_LIFECYCLE => CommandLifecycle,
  event_types::FEATURE_EVENT => FeatureEvent,
  event_types::RATE_LIMIT_EVENT => RateLimitEvent,
  event_types::STREAM_FRAME => Stream,
  event_types::WEB_STATUS_SUBTREE => WebStatusSubtree,
  event_types::AI_TITLE => AiTitle,
  event_types::ATIS_LATCH => AtisLatch,
  event_types::ATTACHMENT => Attachment,
  event_types::COMMAND => Command,
  event_types::CONTEXT => Context,
  event_types::COST_STATE => CostState,
  event_types::FILE_HISTORY_SNAPSHOT => FileHistorySnapshot,
  event_types::FILE_WRITE => FileWrite,
  event_types::IMPROVE_COMPLETED => ImproveCompleted,
  event_types::IMPROVE_STOPPED => ImproveStopped,
  event_types::LAST_PROMPT => LastPrompt,
  event_types::MODE => Mode,
  event_types::OBSERVATION => Observation,
  event_types::PERMISSION_MODE => PermissionMode,
  event_types::PR_LINK => PrLink,
  event_types::QUEUE_OPERATION => QueueOperation,
  event_types::SESSION => Session,
  event_types::THOUGHT => Thought,
  event_types::TOOL_PROGRESS => ToolProgress,
}

impl ChatEventType {
  /// Whether the built-in message table renders this type. Any other type renders through a registered renderer, or
  /// not at all.
  pub(crate) fn is_builtin(&self) -> bool {
    match self {
      Self::System
      | Self::ContextCompacted
      | Self::AgentMessage
      | Self::AssistantError
      | Self::BackendOverlayInactive
      | Self::BackendOverlayUndeclared
      | Self::BackendSwitched
      | Self::ChildReport
      | Self::CloneStart
      | Self::ContextCompactFailed
      | Self::HandlerResult
      | Self::MasterDone
      | Self::ModelFallbackNotice
      | Self::ResumeContextDropped
      | Self::RunDelivery
      | Self::RunHeader
      | Self::ScheduledTrigger
      | Self::TaskClosed
      | Self::TaskDelegated
      | Self::TaskInputAcknowledged
      | Self::ListenerMoved
      | Self::TaskReopened
      | Self::Error
      | Self::QuotaFailover
      | Self::WorkerSummary
      | Self::RunEnd
      | Self::RunError => true,
      Self::DiscordReply
      | Self::SlackReply
      | Self::ColdReadCheck
      | Self::WebAskCheck
      | Self::DraftFailed
      | Self::AutoReplySkipped
      | Self::AutoReplySeen
      | Self::AutoReplyHeld
      | Self::DraftRegistered
      | Self::DraftSent
      | Self::DraftWithdrawn
      | Self::DraftHeld
      | Self::DiscordAck
      | Self::WebStatusConfirmed
      | Self::Assistant
      | Self::Result
      | Self::PromptChanged
      | Self::RunFinished
      | Self::RunLaunchWithheld
      | Self::RunStopRequested
      | Self::ScheduledRunSkipped
      | Self::SessionAttached
      | Self::SessionRenamed
      | Self::TaskCloseRequested
      | Self::TaskCreated
      | Self::TaskImported
      | Self::TaskTriggered
      | Self::Thinking
      | Self::ToolResult
      | Self::ToolUse
      | Self::User
      | Self::WebReply
      | Self::WebReplyNotice
      | Self::WebReplyCheck
      | Self::WebStatus
      | Self::TurnHooks
      | Self::MessageSent
      | Self::ContinuationRan
      | Self::FeishuAck
      | Self::SlackAck
      | Self::InputDelivered
      | Self::ImproveFailed
      | Self::ImproveIterationCompleted
      | Self::Message
      | Self::Text
      | Self::FeishuReply
      | Self::PolicyTableChanged
      | Self::TaskReparented
      | Self::ClaudeAccountLoginRequired
      | Self::CommandLifecycle
      | Self::FeatureEvent
      | Self::RateLimitEvent
      | Self::Stream
      | Self::WebStatusSubtree
      | Self::AiTitle
      | Self::AtisLatch
      | Self::Attachment
      | Self::Command
      | Self::Context
      | Self::CostState
      | Self::FileHistorySnapshot
      | Self::FileWrite
      | Self::ImproveCompleted
      | Self::ImproveStopped
      | Self::LastPrompt
      | Self::Mode
      | Self::Observation
      | Self::PermissionMode
      | Self::PrLink
      | Self::QueueOperation
      | Self::Session
      | Self::Thought
      | Self::ToolProgress
      | Self::Untyped
      | Self::Unnamed(_) => false,
    }
  }
}

/// The `subtype` of a system record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SystemSubtype {
  Init,
  TaskNotification,
  TaskProgress,
  TaskStarted,
  CompactBoundary,
  ContextReading,
  CommandProgress,
  Status,
  HangDiagnostics,
  ThinkingTokens,
  Stderr,
  TaskUpdated,
  ApiRetry,
  CodeChangePublished,
  CommandsChanged,
  HookProgress,
  HookResponse,
  HookStarted,
  Informational,
  ModelConsentFallback,
  ModelRefusalFallback,
  ModelRefusalNoFallback,
  Notification,
  PerTurnEffortChanged,
  PermissionDenied,
  TuiMenuDismissed,
  TurnDuration,
  VcsStateChanged,
  /// A listener's own event: the place attached, or it moved here.
  Listener,
  /// A system record with no `subtype` field.
  Plain,
  /// A `subtype` value that no variant names.
  Unnamed(String),
}

/// Builds [`SystemSubtype::of`] and [`NAMED_SYSTEM_SUBTYPES`] from one table of stored subtype names and their
/// variants. `init`, `status` and `stderr` are literal subtype values, not constants, so they stay arms of `of`.
macro_rules! named_system_subtypes {
  ($($name:path => $variant:ident,)+) => {
    /// Every `subtype` value of a `system` record that a name covers. A fold that matches the stored string, outside
    /// this module, is tested against this list.
    pub const NAMED_SYSTEM_SUBTYPES: &[&str] = &[$($name),+];

    impl SystemSubtype {
      /// The variant that a system record's `subtype` field names.
      pub(crate) fn of(name: Option<&str>) -> Self {
        match name {
          None => Self::Plain,
          Some("init") => Self::Init,
          Some("status") => Self::Status,
          Some("stderr") => Self::Stderr,
          $(Some($name) => Self::$variant,)+
          Some(other) => Self::Unnamed(other.to_string()),
        }
      }
    }
  };
}

named_system_subtypes! {
  event_types::TASK_NOTIFICATION => TaskNotification,
  event_types::TASK_PROGRESS => TaskProgress,
  event_types::TASK_STARTED => TaskStarted,
  event_types::COMPACT_BOUNDARY => CompactBoundary,
  event_types::CONTEXT_READING => ContextReading,
  event_types::COMMAND_PROGRESS => CommandProgress,
  event_types::HANG_DIAGNOSTICS => HangDiagnostics,
  run_logs::THINKING_TOKENS_SUBTYPE => ThinkingTokens,
  event_types::TASK_UPDATED => TaskUpdated,
  event_types::API_RETRY => ApiRetry,
  event_types::CODE_CHANGE_PUBLISHED => CodeChangePublished,
  event_types::COMMANDS_CHANGED => CommandsChanged,
  event_types::HOOK_PROGRESS => HookProgress,
  event_types::HOOK_RESPONSE => HookResponse,
  event_types::HOOK_STARTED => HookStarted,
  event_types::INFORMATIONAL => Informational,
  event_types::MODEL_CONSENT_FALLBACK => ModelConsentFallback,
  event_types::MODEL_REFUSAL_FALLBACK => ModelRefusalFallback,
  event_types::MODEL_REFUSAL_NO_FALLBACK => ModelRefusalNoFallback,
  event_types::NOTIFICATION => Notification,
  event_types::PER_TURN_EFFORT_CHANGED => PerTurnEffortChanged,
  event_types::PERMISSION_DENIED => PermissionDenied,
  event_types::TUI_MENU_DISMISSED => TuiMenuDismissed,
  event_types::TURN_DURATION => TurnDuration,
  event_types::VCS_STATE_CHANGED => VcsStateChanged,
  event_types::LISTENER_SUBTYPE => Listener,
}

/// The unnamed stored types and subtypes that one replay pass meets.
///
/// A pass counts each unnamed name it meets. When the pass ends, it logs each name once, at error level, with the fold
/// that ran the pass, the kind (`event type` or `system subtype`), the name, the number of records that carried it and
/// the source of the first of them. The fold goes on past each unnamed record. Dropping the pass ends it, so an early
/// return logs the names met so far.
pub struct UnnamedPass {
  fold: &'static str,
  names: BTreeMap<(&'static str, String), UnnamedCount>,
}

/// The records of one unnamed name in a pass, and the source of the first one.
struct UnnamedCount {
  count: u64,
  first_source: Option<String>,
}

impl UnnamedPass {
  /// Starts a pass of `fold`, the function that runs it. Each line the pass logs names that fold.
  pub fn new(fold: &'static str) -> Self {
    Self { fold, names: BTreeMap::new() }
  }

  /// Counts one record whose `kind` value `name` no variant names. `source` says where the record came from: its id,
  /// or the session whose log holds it.
  pub fn note(&mut self, kind: &'static str, name: &str, source: Option<&str>) {
    let counted = self
      .names
      .entry((kind, name.to_owned()))
      .or_insert_with(|| UnnamedCount { count: 0, first_source: source.map(str::to_owned) });
    counted.count += 1;
  }

  /// Counts a record of a replay loop when its `type` names no variant. The loop calls this once for each record it
  /// visits, so each record counts once in the pass.
  pub fn note_type(&mut self, record_type: Option<&str>, source: Option<&str>) {
    if let ChatEventType::Unnamed(name) = ChatEventType::of(record_type) {
      self.note("event type", &name, source);
    }
  }
}

impl Drop for UnnamedPass {
  fn drop(&mut self) {
    for ((kind, name), counted) in &self.names {
      tracing::error!(
        target: STORE_LOG_TARGET,
        fold = self.fold,
        kind = *kind,
        name = name.as_str(),
        count = counted.count,
        source = ?counted.first_source,
        "store_fold_unnamed_type"
      );
    }
  }
}

/// Logs a stored type or subtype that no pass counts, with the fold that met it and the record it came from. A caller
/// that replays many records uses [`UnnamedPass`] instead, which logs each name once per pass.
pub(crate) fn log_unnamed(fold: &str, kind: &str, name: &str, source: Option<&str>) {
  tracing::error!(target: STORE_LOG_TARGET, fold, kind, name, source = ?source, "store_fold_unnamed_type");
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The stored types the folds replay without a log line. A name missing from `of` would log at every record.
  const NAMED_TYPES: &[&str] = &[
    event_types::AI_TITLE,
    event_types::ATIS_LATCH,
    event_types::ATTACHMENT,
    event_types::COMMAND,
    event_types::CONTEXT,
    event_types::COST_STATE,
    event_types::FILE_HISTORY_SNAPSHOT,
    event_types::FILE_WRITE,
    event_types::IMPROVE_COMPLETED,
    event_types::IMPROVE_STOPPED,
    event_types::LAST_PROMPT,
    event_types::MODE,
    event_types::OBSERVATION,
    event_types::PERMISSION_MODE,
    event_types::PR_LINK,
    event_types::QUEUE_OPERATION,
    event_types::SESSION,
    event_types::THOUGHT,
    event_types::TOOL_PROGRESS,
  ];

  #[test]
  fn every_stored_name_the_folds_replay_maps_to_a_variant() {
    for name in NAMED_TYPES {
      assert!(!matches!(ChatEventType::of(Some(name)), ChatEventType::Unnamed(_)), "{name}");
    }
    for name in NAMED_SYSTEM_SUBTYPES {
      assert!(!matches!(SystemSubtype::of(Some(name)), SystemSubtype::Unnamed(_)), "{name}");
    }
  }
}
