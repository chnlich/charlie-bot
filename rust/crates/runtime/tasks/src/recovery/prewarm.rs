//! The switch prewarm's reads of the recovery walk: the skip checks, the absence proofs, the run listings and the fact
//! scans that run before the port opens, through the walk's own functions. Each node's result is dropped as soon as it
//! is read. A node that fails is named in a warn line, and the rest are read.

use std::io;
use std::path::PathBuf;

use anyhow::Context;
use charliebot_core::parallel_walk;
use charliebot_store::Store;
use charliebot_store::boot_proof::BootProof;

use super::{WalkEntry, examine_session_dir, scan_node};
use crate::boot_marker::read_boot_recovery_marker;

/// Read what the recovery before the port reads. The store must have its checkpoint writes stopped: the scan of a node
/// with no usable checkpoint would write one.
pub fn read_recovery_files(store: &Store) -> anyhow::Result<()> {
  let home = &store.config().charliebot_home;
  let sessions_dir = store.config().sessions_dir();
  if !sessions_dir.is_dir() {
    return Ok(());
  }
  let marker = read_boot_recovery_marker(home)?;
  let proof = BootProof::read(home);
  store.begin_boot_lifecycle_pass(proof.lifecycle_rows());
  let session_dirs = std::fs::read_dir(&sessions_dir)
    .and_then(|entries| {
      entries.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<PathBuf>>>()
    })
    .with_context(|| format!("listing {}", sessions_dir.display()))?;
  parallel_walk::map(&session_dirs, |session_dir| {
    let read = || -> anyhow::Result<()> {
      if let WalkEntry::Kept { session, .. } =
        examine_session_dir(store, session_dir, marker.as_ref(), &proof)?
        && !store.has_no_task_node(&session.meta)?
      {
        scan_node(store, &session.session_id)?;
      }
      Ok(())
    };
    if let Err(error) = read() {
      tracing::warn!(
        target: "charliebot_tasks",
        session_dir = %session_dir.display(),
        error = %format!("{error:#}"),
        "recovery_prewarm_failed"
      );
    }
  });
  Ok(())
}
