//! The in-use stage of a list run. The delete stage checks each path against a recent read of the process table (see
//! `process_snapshot`) before it removes the path. A list run checks every candidate against one read, through the same
//! `process::HeldPaths`, so it stops on each read error the delete stage stops on, and it names each candidate the
//! delete stage keeps as in use.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::types::ClassSelection;
use crate::process::{self, UnreadableProcesses};
use crate::realpath_memo::RealpathMemo;

/// Moves each candidate that a live process holds from its class's `candidates` to its `in_use`, and returns the ids of
/// the processes the guard could not read. The process table is read once for all candidates, and a read the guard
/// cannot finish returns its error with no candidate moved. A selection with no candidate reads nothing.
pub fn split_in_use(
  selections: &mut [ClassSelection],
  proc_root: &Path,
) -> Result<UnreadableProcesses> {
  let paths: Vec<PathBuf> = selections
    .iter()
    .flat_map(|selection| selection.candidates.iter().map(|candidate| candidate.path.clone()))
    .collect();
  if paths.is_empty() {
    return Ok(UnreadableProcesses::new());
  }
  let (used, unreadable) = process::in_use_paths(&paths, proc_root, &RealpathMemo::default())?;
  for selection in selections.iter_mut() {
    let (in_use, candidates): (Vec<_>, Vec<_>) = std::mem::take(&mut selection.candidates)
      .into_iter()
      .partition(|candidate| used.contains(&candidate.path));
    selection.candidates = candidates;
    selection.in_use = in_use;
  }
  Ok(unreadable)
}
