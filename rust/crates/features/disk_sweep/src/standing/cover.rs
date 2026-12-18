//! The rule that keeps one path out of two selections. A `scripts_rebuildable` or `rebuildable` candidate that a
//! `scripts_dirs` or `pkg_caches` candidate holds, or that another kept candidate of its class holds, is dropped: the
//! outer tree is removed with its contents, so the inner path would be selected twice.

use std::path::PathBuf;

use super::types::{Candidate, ClassSelection};
use crate::config::ClassName;

/// Drops each `scripts_rebuildable` or `rebuildable` candidate that a `scripts_dirs` or `pkg_caches` candidate covers,
/// and each one under another kept candidate of its class.
pub(super) fn drop_covered_rebuildables(selections: &mut [ClassSelection]) {
  let dirs: Vec<PathBuf> = selections
    .iter()
    .filter(|selection| matches!(selection.class, ClassName::ScriptsDirs | ClassName::PkgCaches))
    .flat_map(|selection| selection.candidates.iter().map(|candidate| candidate.path.clone()))
    .collect();
  let rebuildable_selections = selections.iter_mut().filter(|selection| {
    matches!(selection.class, ClassName::ScriptsRebuildable | ClassName::Rebuildable)
  });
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
