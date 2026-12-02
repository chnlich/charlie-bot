//! The improve worker's task spec includes the loop's iteration report.

use charliebot_store::{Store, StoreError, StoreResult};

pub fn task_goal(
  store: &Store,
  session_id: &str,
  loop_id: i64,
  goal: &str,
  repo: Option<&str>,
) -> StoreResult<String> {
  let parsed = charliebot_tasks::expected_outputs::parse(goal).map_err(|error| StoreError::invalid(error.to_string()))?;
  let spec = if parsed.is_some() {
    goal.to_string()
  } else {
    let dir = crate::command::loops_dir_of(&store.session_dir(session_id)).join(loop_id.to_string());
    let dir = dir.to_str().ok_or_else(|| StoreError::invalid("improve loop path is not UTF-8"))?;
    format!("{goal}\n\n## Expected Outputs\n- {}/iter_*.md\n", glob::Pattern::escape(dir))
  };
  charliebot_tasks::expected_outputs::validate(&spec, repo).map_err(|error| StoreError::invalid(error.to_string()))?;
  Ok(spec)
}
