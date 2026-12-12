//! The per-class lines of an apply run's report: each class that ran, its age line, how many paths it considered and
//! their listed bytes, the bytes its deletions freed, and what became of them.

use super::records::{PathOutcome, PathResult};
use crate::config::ClassName;

/// One line per class in `classes`, in the order given. `classes` carries each class's age line, such as
/// `unchanged-24h`; a class with no outcome still gets its line, with zero counts.
pub(crate) fn class_lines(
  classes: &[(ClassName, String)],
  outcomes: &[PathOutcome],
) -> Vec<String> {
  classes
    .iter()
    .map(|(class, age)| {
      let mine: Vec<&PathOutcome> = outcomes.iter().filter(|outcome| outcome.class == *class).collect();
      let bytes: u64 = mine.iter().map(|outcome| outcome.bytes).sum();
      let deleted: Vec<&PathOutcome> = mine.iter().copied().filter(|outcome| outcome.result == PathResult::Deleted).collect();
      let freed: u64 = deleted.iter().map(|outcome| outcome.freed).sum();
      let count = |predicate: fn(&PathResult) -> bool| mine.iter().filter(|outcome| predicate(&outcome.result)).count();
      let kept = count(|result| matches!(result, PathResult::Kept(_) | PathResult::Gone));
      let failed = count(|result| matches!(result, PathResult::Failed(_)));
      let not_run = count(|result| matches!(result, PathResult::NotRun));
      format!(
        "class\t{}\t{age}\tcandidates={}\tbytes={bytes}\tdeleted={}\tfreed={freed}\tkept={kept}\tfailed={failed}\tnot_run={not_run}",
        class.as_str(),
        mine.len(),
        deleted.len(),
      )
    })
    .collect()
}
