//! The contracts a turn contribution follows.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::hooks::{
  DELIVERY_FULL, DELIVERY_INDEX, EventRenderer, PromptSource, RuleSegment, SCOPE_BASE, SCOPE_GOAL,
  SCOPE_MEMORY, SCOPE_NODE, SCOPE_SUBTREE, SCOPE_TASTE, TurnContribution,
};

/// The input every turn-end check reads: the session's turn, with its exit and its stored status.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnInput {
  pub session_id: String,
  /// The run whose turn is ending. A check that reads the run's record reads it through this id.
  pub run_id: String,
  /// Whether the turn's run is read-only: its inputs are not all the operator's, and a thread it concerns holds a message
  /// the operator did not send. Such a run's requests to start, queue or schedule agent work are refused; its web reply and
  /// status set are not, so the web checks judge it. The pending-wake check stands down for it, since a wake is agent work.
  /// The colleague gate computes it at the checkpoint from the same predicate that refuses those requests.
  pub colleague_read_only: bool,
  /// Whether the session's approver is its parent node. Such a session's status set refuses a non-empty Waiting on you
  /// list, so a check that asks for one cannot be complied with. The checkpoint computes it with
  /// `SessionMetadata::parent_approved`, the predicate that refuses the set. A serialized input without this key reads
  /// as user-approved, the default approver.
  #[serde(default)]
  pub parent_approved: bool,
  /// The turn's exit code; a zero-output turn carries 1.
  pub exit_code: i64,
  /// Whether the turn is the continuation of a block and exited with an error. Such a turn misses the checks that
  /// blocked it again, so each of those checks answers its second miss rather than passing the turn.
  pub continuation_failed: bool,
  /// The session's stored status payload (goal, now, updated_at, waiting), or null when it stores none.
  pub status: Value,
  /// The time of the newest status set or confirm recorded before this turn began, or null when the session recorded
  /// none. The status checks read the status's age from it, so a command of this turn does not change that age. A
  /// serialized input without this key reads as null.
  #[serde(default)]
  pub status_checked_at: Option<String>,
  /// Whether the session's status checks apply (`status_checks` of the session). A session created with them off owes
  /// no status command. A serialized input without this key reads as applying.
  #[serde(default = "status_checks_apply")]
  pub status_checks: bool,
  /// The provenance fragment of the last received input's child report (`clone of <id>`), or null when that input is
  /// not a report. The prompt names the report's source with it, so a check quotes the report as the prompt renders it.
  pub last_input_provenance: Option<String>,
  /// The events since the previous `master_done`, in order, up to the call, after any input of the running run that
  /// stands before that event. An input the running run received carries
  /// `received_at`, the moment of its receipt.
  pub turn: Vec<Value>,
}

/// The serialized default of `TurnInput::status_checks`: the checks apply.
fn status_checks_apply() -> bool {
  true
}

impl TurnInput {
  /// Whether a check judges this turn's exit: a turn that exited cleanly, or a failed continuation, which a check
  /// judges as a miss. Any other error exit is not judged, so the check passes it.
  pub fn exit_is_judged(&self) -> bool {
    self.exit_code == 0 || self.continuation_failed
  }
}

/// A turn-end check's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckResult {
  Pass,
  /// The check passes and its notice reaches the user.
  Notice(String),
  /// The check misses; the reason continues the turn.
  Block(String),
  /// The check refuses the run for good: the turn ends and the run fails with the reason.
  Fail(String),
}
