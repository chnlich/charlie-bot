//! `charliebot state copy`: bring the session files to what the state database committed, so that a release for which
//! files decide finds them complete.
//!
//! It acts on a database at `user_version` 2, and repairs ([`crate::state_repair`]) each session with an owed line or
//! document, with files that differ from their marks, or with a directory and no row. The row wins: a document that
//! differs from its row is written over, and a missing session directory is made again. The command holds the home's
//! writer fence, so it runs only beside no server, and a stop in the middle leaves a state that the next call
//! finishes.

use anyhow::Result;

use crate::Store;
use crate::state_repair::DECIDING_VERSION;
use crate::state_sync::Opener;

/// What one `state copy` pass did.
#[derive(Debug, Default, PartialEq)]
pub struct StateCopyOutcome {
  /// Documents written from their rows.
  pub copied: usize,
  /// Owed lines appended to their logs.
  pub restored: usize,
  /// Uncommitted lines removed from their logs.
  pub removed: usize,
  /// Sessions that could not be repaired; each has one line in `lines`.
  pub failed: usize,
  /// One line for each damaged log and each failure.
  pub lines: Vec<String>,
}

impl Store {
  /// The `user_version` of the home's `state.sqlite3`, `None` when there is none.
  pub fn state_db_version(&self) -> Result<Option<u32>> {
    Ok(charliebot_state_db::user_version(
      &self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME),
    )?)
  }

  /// Whether the home's state database is at the version at which it decides — `state copy`'s cheap look. A missing
  /// database or an older one owes nothing.
  pub fn state_copy_applies(&self) -> Result<bool> {
    Ok(self.state_db_version()?.is_some_and(|version| version >= DECIDING_VERSION))
  }

  /// Whether any session has an owed line or document, or files that differ from their marks — `state copy`'s look
  /// before it takes the writer fence.
  pub fn state_copies_owed(&self) -> Result<bool> {
    Ok(!self.find_repairs()?.sessions.is_empty())
  }

  /// Repair every session that needs it. The caller holds the home's writer fence; with no database, or one below the
  /// version at which it decides, nothing changes.
  pub fn copy_state_files(&self) -> Result<StateCopyOutcome> {
    if !self.state_copy_applies()? {
      return Ok(StateCopyOutcome::default());
    }
    let found = self.find_repairs()?;
    if found.sessions.is_empty() {
      return Ok(StateCopyOutcome::default());
    }
    // `state copy` preserves the version and never rebuilds: a damaged file fails the command and stays for the
    // server's next start.
    let db = self.state_db_open(Opener::Copy)?;
    let (repair, _) = self.repair_sessions(&db, &found.sessions)?;
    Ok(StateCopyOutcome {
      copied: repair.documents,
      restored: repair.restored,
      removed: repair.removed,
      failed: repair.failed,
      lines: repair.lines,
    })
  }
}
