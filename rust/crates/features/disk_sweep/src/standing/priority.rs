//! The apply order for standing candidates. Candidates with more listed bytes are attempted first, so a deadline
//! reaches the candidates that free the most space on their own first.

use std::cmp::Reverse;

use super::{Candidate, ClassSelection};
use crate::config::ClassName;

/// A candidate with the age line of its class, which is `None` for a class with no age line.
pub(super) struct Planned<'a> {
  pub(super) class: ClassName,
  pub(super) unchanged_hours: Option<u64>,
  pub(super) candidate: &'a Candidate,
}

/// Flattens all classes and orders their candidates by listed bytes, largest first.
pub(super) fn ordered(selections: &[ClassSelection]) -> Vec<Planned<'_>> {
  let mut planned: Vec<Planned<'_>> = selections
    .iter()
    .flat_map(|selection| {
      selection.candidates.iter().map(move |candidate| Planned {
        class: selection.class,
        unchanged_hours: selection.unchanged_hours,
        candidate,
      })
    })
    .collect();
  planned.sort_by_key(|item| Reverse(item.candidate.bytes));
  planned
}
