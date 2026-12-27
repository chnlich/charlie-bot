//! Whether the stored session archive modes match the configured ones of this start.
//!
//! A server-start reconcile aligns them in the background. Until it has succeeded, a reader takes the configured mode
//! held here in place of the stored one of each session the reconcile covers, and the archive sweep does not act. A
//! store that no reconcile holds is aligned.

use tokio::sync::watch;

use crate::metadata::SessionMetadata;

/// The sessions a reconcile has yet to align, and the mode it writes onto them.
#[derive(Clone, Copy, Debug)]
pub struct UnalignedModes {
  pub mode: &'static str,
  /// Whether the reconcile covers a session. The feature that owns the reconcile decides.
  pub covers: fn(&SessionMetadata) -> bool,
}

/// The alignment of the stored archive modes.
#[derive(Clone, Copy, Debug, Default)]
pub enum ArchiveAlignment {
  /// The stored modes are the ones to read.
  #[default]
  Aligned,
  /// The reconcile has not ended.
  Pending(UnalignedModes),
  /// The reconcile failed.
  Failed(UnalignedModes),
}

/// The store's alignment of the stored archive modes.
#[derive(Default)]
pub struct AlignmentState(watch::Sender<ArchiveAlignment>);

impl AlignmentState {
  pub fn set(&self, alignment: ArchiveAlignment) {
    self.0.send_replace(alignment);
  }

  /// The configured mode that replaces the stored one of `meta`, `None` when the stored one is the one to read.
  pub fn unaligned_mode(&self, meta: &SessionMetadata) -> Option<&'static str> {
    match *self.0.borrow() {
      ArchiveAlignment::Aligned => None,
      ArchiveAlignment::Pending(unaligned) | ArchiveAlignment::Failed(unaligned) => {
        (unaligned.covers)(meta).then_some(unaligned.mode)
      }
    }
  }

  /// Wait for the reconcile to end, and report whether the stored modes are aligned.
  pub async fn wait(&self) -> bool {
    let mut alignment = self.0.subscribe();
    let settled = alignment.wait_for(|state| !matches!(state, ArchiveAlignment::Pending(_))).await;
    settled.is_ok_and(|state| matches!(*state, ArchiveAlignment::Aligned))
  }
}
