use anyhow::{Result, bail};

use crate::Shape;

/// The first count at which `PARENT_SHARE` rounds to a parent slot for the task-tree shape.
const TREE_MIN_SESSIONS: usize = 12;
/// The first count at which `REFERENCE_KEEPS` rounds to two open tasks; the fixture's roots and children still depend on
/// the seed.
const SERVE_MIN_SESSIONS: usize = 43;

/// Refuses a session count below the shape's minimum before any session is planned. The error names the shape and
/// states its minimum.
pub(crate) fn check_session_count(shape: Shape, sessions: usize) -> Result<()> {
  let (name, minimum, reason) = match shape {
    Shape::TaskTree => (
      "task-tree",
      TREE_MIN_SESSIONS,
      "its tree needs a parent, and fewer sessions leave no parent slot to fill",
    ),
    Shape::ServeTaskTree => (
      "serve-task-tree",
      SERVE_MIN_SESSIONS,
      "its fixture needs two open tasks, and fewer sessions do not open two",
    ),
    Shape::Default | Shape::View | Shape::Search => return Ok(()),
  };
  if sessions < minimum {
    bail!("the {name} shape needs at least {minimum} sessions, so {sessions} is refused: {reason}");
  }
  Ok(())
}
