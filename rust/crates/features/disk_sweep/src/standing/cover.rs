//! The rule that keeps one path out of two selections. A `scripts_rebuildable` candidate that a `scripts_dirs` candidate
//! holds, or that another kept rebuildable candidate holds, is dropped: its outer tree is removed with its contents, so
//! the inner path would be selected twice.

use std::path::PathBuf;

use super::types::{Candidate, ClassSelection};
use crate::config::ClassName;

/// Drops each `scripts_rebuildable` candidate that a `scripts_dirs` candidate covers, and each one under another kept
/// rebuildable candidate.
pub(super) fn drop_covered_rebuildables(selections: &mut [ClassSelection]) {
  let dirs: Vec<PathBuf> = selections
    .iter()
    .filter(|selection| selection.class == ClassName::ScriptsDirs)
    .flat_map(|selection| selection.candidates.iter().map(|candidate| candidate.path.clone()))
    .collect();
  let rebuildable_selections =
    selections.iter_mut().filter(|selection| selection.class == ClassName::ScriptsRebuildable);
  for selection in rebuildable_selections {
    selection.candidates = outermost(std::mem::take(&mut selection.candidates), &dirs);
  }
}

/// The candidates that no path in `covering` contains and no earlier candidate contains. Parents sort before their
/// children, so one pass in path order finds each covered candidate.
fn outermost(mut candidates: Vec<Candidate>, covering: &[PathBuf]) -> Vec<Candidate> {
  candidates.sort_by(|left, right| left.path.cmp(&right.path));
  let mut kept: Vec<Candidate> = Vec::with_capacity(candidates.len());
  for candidate in candidates {
    let covered = covering
      .iter()
      .chain(kept.iter().map(|outer| &outer.path))
      .any(|outer| candidate.path.starts_with(outer));
    if !covered {
      kept.push(candidate);
    }
  }
  kept
}
