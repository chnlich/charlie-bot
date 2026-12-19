//! The result of a live log's fact scan, as the scan leaves it for its seal and for the readers that join it. The types
//! here hold no store handle, so the single-flight state can name them without a module cycle through the store.

use std::sync::Arc;

use crate::event_types::FileIdentity;
use crate::run_facts::RunFacts;
use crate::task_tree_state::{LivePromptChanges, NodeFacts};

/// What one fold books on the history counters. A fold from the node's first event books one full fold and every event
/// it covers. A fold that extends a checkpoint's facts books only the tail events it read, as a suffix extension.
#[derive(Clone, Copy)]
pub(crate) enum FoldBooking {
  /// A fold from the node's first event, over `events` archived and live events.
  Full { events: u64 },
  /// An extension of a checkpoint's facts, over `events` log events past the checkpoint's offset.
  Suffix { events: u64 },
  /// A reader that joined another reader's scan of the same log. The leader's scan booked the fold, so this one books
  /// nothing.
  Joined,
}

/// A live log's facts, scanned outside the session lock for a later [`crate::Store::seal_scanned_facts`].
pub struct ScannedLiveFacts {
  pub(crate) identity: FileIdentity,
  /// The archived events the scan folded before the live log, the session's `archive_offset`.
  pub(crate) archived: usize,
  pub(crate) covered: usize,
  pub(crate) facts: Arc<NodeFacts>,
  pub(crate) runs: Arc<RunFacts>,
  pub(crate) prompt_changes: LivePromptChanges,
  /// The bytes the scan read from the live log: the whole log on a full scan, the appended tail on a resumed one.
  pub(crate) read_bytes: u64,
  /// The bytes the scan read from the fact checkpoint, 0 on a full scan.
  pub(crate) checkpoint_bytes: u64,
  /// What the scan books on the history counters when it is folded.
  pub(crate) booking: FoldBooking,
  /// Whether the scan has a persisted checkpoint for its history.
  pub(crate) checkpoint_written: bool,
}
