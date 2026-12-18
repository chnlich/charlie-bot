//! The name-match group of a sidebar search: the sessions whose name holds the query, newest first and capped.
//!
//! The title phase and the full answer take their title rows from this one function, so the rows, their order and
//! their cap are one definition. The module is a leaf: it reads no search state, only the corpus its caller passes.

use std::cmp::Reverse;
use std::sync::Arc;

use charliebot_store::metadata::SessionMetadata;

/// The title group of `needle` over `all`: the rows whose lowercase name (`lowered_names`, one entry per row) holds
/// it, newest first and capped at `limit`. Rows with equal times keep their corpus order.
pub(super) fn title_group(
  all: &[Arc<SessionMetadata>],
  lowered_names: &[String],
  needle: &str,
  limit: usize,
) -> Vec<usize> {
  let mut rows: Vec<usize> =
    (0..all.len()).filter(|row| lowered_names[*row].contains(needle)).collect();
  rows.sort_by_key(|row| Reverse(all[*row].updated_at));
  rows.truncate(limit);
  rows
}
