//! The byte extent of an element's markup in a plan page's source, for placing a diff ghost.

use super::{Child, Parser};

impl Parser {
  /// The byte offset just past everything `node_index` holds in the source. An element with an end tag ends
  /// there. An element without one (a void element, or one that an ancestor's end tag closed) ends after its last
  /// child, or after its start tag when it has none.
  pub(super) fn markup_end(&self, node_index: usize) -> Option<usize> {
    let node = &self.nodes[node_index];
    if let Some(end) = node.end_end {
      return Some(end);
    }
    node
      .children
      .iter()
      .filter_map(|child| match child {
        Child::Node(child_node) => self.markup_end(*child_node),
        Child::Text(part) => self.parts[*part].raw_ranges.last().map(|range| range.1),
      })
      .chain(node.start_end)
      .max()
  }
}
