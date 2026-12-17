//! The one managed-instruction assembly every agent run draws from.
//!
//! A run's managed instructions are an ordered list of blocks:
//!
//! 1. the common execution rules, the run-kind rules, the host supplement and the model overlay;
//! 2. the segments of the registered turn contributions, in registration order;
//! 3. each subtree rule from the root down to the node itself;
//! 4. the node's own node rule;
//! 5. the goal block: the parent session's Goal as background only, then the session's own (`goal_segment`).
//!
//! Text that repeats is emitted once, at its first position, and each source of every repeat is merged there.
//! Inputs, bindings and worktree facts are not managed instructions: the launch renders them separately.
//!
//! `prompt_hash` covers the blocks (text, sources, delivery and body ref). `char_count` measures the joined text the
//! backend receives. A cold-read run is the one exception: its managed instructions are one block, the cold-reader
//! contract.

mod coherent;
mod render;
mod run_context;
mod snapshot;
mod sources;

use std::fmt::{self, Display, Formatter};

use charliebot_core::RepoRoot;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::run_kind::RunKind;
use charliebot_services::RuntimeHooks;

pub use crate::spawner_prompt::reviewer_run_follows;
pub use charliebot_services::turn::{PromptSource, RuleSegment};
pub use coherent::{
  CoherentSnapshot, assemble_coherent_snapshot, assemble_coherent_snapshot_for_launch, capture_prompt_chain,
  capture_session_goals, resolve_launch_overlay,
};
pub use render::{
  binding_intro, render_session_info, render_task_body, render_worktree_bindings, render_worktree_persistence,
  repo_less_review_task_context, review_task_context,
};
pub use run_context::{ContextReadError, read_run_context};
pub use snapshot::{PromptBlock, PromptSnapshot, SnapshotChange, assemble_snapshot, snapshot_change};
pub use sources::{
  ChainLink, OverlayError, PARENT_GOAL_LABEL, RuleInputs, SessionGoals, build_segments, prompt_task_type,
  read_local_rule_body,
};

/// The snapshot file a run directory holds (`SNAPSHOT_FILENAME`).
pub const SNAPSHOT_FILENAME: &str = "prompt_snapshot.json";
/// The launch text file a run directory holds (`LAUNCH_TEXT_FILENAME`).
pub const LAUNCH_TEXT_FILENAME: &str = "launch_prompt.md";
/// The handoff note file a manager run directory holds for a turn-start pool switch (`HANDOFF_NOTE_FILENAME`).
pub const HANDOFF_NOTE_FILENAME: &str = "handoff_note.md";
/// The directory of prompt docs, in the checkout and in the profile home (`PROMPTS_DIR_NAME`).
pub const PROMPTS_DIR_NAME: &str = "prompts";
/// The shared manager rules doc under `prompts/` (`MASTER_PROMPT_FILE`).
pub const MASTER_PROMPT_FILE: &str = "master.md";
/// The manager workflow rules doc under `prompts/` (`MANAGER_WORKFLOWS_PROMPT_FILE`).
pub const MANAGER_WORKFLOWS_PROMPT_FILE: &str = "manager_workflows.md";
/// The manager contract template under `prompts/` (`TASK_MANAGER_PROMPT_FILE`).
pub const TASK_MANAGER_PROMPT_FILE: &str = "task_manager.md";
/// The verify contract template under `prompts/` (`VERIFY_PROMPT_FILE`).
pub const VERIFY_PROMPT_FILE: &str = "verify.md";
/// The directory of model overlay docs under `prompts/` (`MODEL_OVERLAYS_DIR_NAME`).
pub const MODEL_OVERLAYS_DIR_NAME: &str = "model_overlays";
/// The failure-triage judge contract, the checkout's `prompts/failure_triage_judge.md` (`FAILURE_TRIAGE_JUDGE`).
pub const FAILURE_TRIAGE_JUDGE: &str = include_str!("../../../../../../prompts/failure_triage_judge.md");

/// The auto-reply classifier's system prompt: it sorts a message and proposes search words, and answers nothing.
pub const SLACK_AUTO_REPLY_CLASSIFY: &str = include_str!("../../../../../../prompts/slack_auto_reply_classify.md");

/// The auto-reply writer's system prompt: it writes the reply from the material it is given.
pub const SLACK_AUTO_REPLY_WRITE: &str = include_str!("../../../../../../prompts/slack_auto_reply_write.md");

/// The auto-reply checker's system prompt: it passes or fails a drafted reply against the material.
pub const SLACK_AUTO_REPLY_CHECK: &str = include_str!("../../../../../../prompts/slack_auto_reply_check.md");
/// The explain genre's template: the head and style of every explain page, and its body's blocks (`EXPLAIN_TEMPLATE`).
pub const EXPLAIN_TEMPLATE: &str = include_str!("../../../../../../prompts/explain_template.html");
/// The debug genre's template (`DEBUG_TEMPLATE`).
pub const DEBUG_TEMPLATE: &str = include_str!("../../../../../../prompts/debug_template.html");
/// The sitrep genre's template (`SITREP_TEMPLATE`).
pub const SITREP_TEMPLATE: &str = include_str!("../../../../../../prompts/sitrep_template.html");
/// The plan template, which the plan, understanding and waiting genres share (`PLAN_TEMPLATE`).
pub const PLAN_TEMPLATE: &str = include_str!("../../../../../../prompts/plan_template.html");

/// The path of the prompt doc `file` relative to the checkout (`prompt_doc_path`).
pub fn prompt_doc_path(file: &str) -> String {
  format!("{PROMPTS_DIR_NAME}/{file}")
}

/// The run kinds that take the manager contract (`MANAGER_KINDS`).
pub const MANAGER_KINDS: [&str; 1] = [RunKind::ManagerTurn.as_str()];
/// The run kinds that take the worker contract (`WORKER_KINDS`).
pub const WORKER_KINDS: [&str; 4] =
  [RunKind::Work.as_str(), RunKind::Review.as_str(), RunKind::Iteration.as_str(), RunKind::ScheduledStep.as_str()];

/// The bounded number of coherence passes the launch-time recheck runs (`_COHERENCE_PASSES`).
pub const COHERENCE_PASSES: usize = 3;

/// The weighted-character limit of one inter-agent message, which the server enforces on each send (`routes.rs`).
/// A relayed message enters the receiver's context in full, so the limit keeps a sender from flooding it: before any
/// limit the longest message was 17,885 characters. The first limit, 2000, sat
/// where ordinary reports end: 10.8% of agent messages were 900 characters or more, and a report over the limit was
/// split across sends, each waking the receiver for a turn, or left in a file that the receiver read with one more
/// tool call. 4000 holds a report of two old messages, about 2,000 CJK characters; a file dump stays refused.
pub const MAX_AGENT_MESSAGE_WEIGHTED_CHARS: usize = 4000;

/// The host supplement under the home (`CharlieBotConfig.claude_md_file`).
pub const HOST_SUPPLEMENT_FILENAME: &str = "MASTER_AGENT_PROMPT.md";

/// A managed instruction source is unavailable, malformed, or hash-invalid. The message names the source and the
/// reason. It blocks the launch: the queued run and its inputs stay untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPromptError {
  message: String,
}

impl TaskPromptError {
  pub fn new(message: impl Into<String>) -> Self {
    Self { message: message.into() }
  }
}

impl Display for TaskPromptError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for TaskPromptError {}

/// What one assembly reads: the config for the home, the registry contributions, and the validated checkout root.
pub struct PromptEnv<'a> {
  pub cfg: &'a CharlieBotConfig,
  pub registry: &'a RuntimeHooks,
  pub checkout: &'a RepoRoot,
}
