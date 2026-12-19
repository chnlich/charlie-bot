//! The improve worker's task spec includes the loop's iteration report.

use std::path::Path;

use charliebot_store::{Store, StoreError, StoreResult};
use glob::Pattern;

pub fn task_goal(
  store: &Store,
  session_id: &str,
  loop_id: i64,
  goal: &str,
  repo: Option<&str>,
) -> StoreResult<String> {
  let loop_dir =
    crate::command::loops_dir_of(&store.session_dir(session_id)).join(loop_id.to_string());
  task_goal_at(goal, &loop_dir, repo)
}

fn task_goal_at(goal: &str, loop_dir: &Path, repo: Option<&str>) -> StoreResult<String> {
  let parsed = charliebot_tasks::expected_outputs::parse(goal)
    .map_err(|error| StoreError::invalid(error.to_string()))?;
  let dir =
    loop_dir.to_str().ok_or_else(|| StoreError::invalid("improve loop path is not UTF-8"))?;
  let report_glob = format!("{}/iter_*.md", Pattern::escape(dir));
  let spec = match parsed {
    None => format!("{goal}\n\n## Expected Outputs\n- {report_glob}\n"),
    Some(outputs) if outputs.iter().any(|output| output == &report_glob) => goal.to_string(),
    Some(outputs) => {
      let mut lines = goal.lines().map(str::to_string).collect::<Vec<_>>();
      let heading = lines
        .iter()
        .position(|line| line.trim_end() == "## Expected Outputs")
        .expect("parsed section exists");
      let end = lines
        .iter()
        .enumerate()
        .skip(heading + 1)
        .find_map(|(index, line)| line.starts_with("## ").then_some(index))
        .unwrap_or(lines.len());
      if outputs.is_empty() {
        let none = lines[heading + 1..end]
          .iter()
          .position(|line| line.trim() == "- (none)")
          .map(|index| heading + 1 + index)
          .expect("the empty output declaration is - (none)");
        lines[none] = format!("- {report_glob}");
      } else {
        lines.insert(end, format!("- {report_glob}"));
      }
      let mut spec = lines.join("\n");
      if goal.ends_with('\n') {
        spec.push('\n');
      }
      spec
    }
  };
  charliebot_tasks::expected_outputs::validate_with_allowed(&spec, repo, &[loop_dir])
    .map_err(|error| StoreError::invalid(error.to_string()))?;
  Ok(spec)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn generated_goal_declares_escaped_iteration_reports() {
    let path = Path::new("/var/lib/charliebot/synthetic/loops/[synthetic]");
    let goal = task_goal_at("Optimize the model.", path, None).unwrap();
    assert!(
      goal.contains(
        "## Expected Outputs\n- /var/lib/charliebot/synthetic/loops/[[]synthetic[]]/iter_*.md"
      ),
      "{goal:?}"
    );
    charliebot_tasks::expected_outputs::validate(&goal, None).unwrap();
  }

  #[test]
  fn explicit_goal_declaration_is_preserved_and_validated() {
    let path = Path::new("/var/lib/charliebot/synthetic/loops/1");
    let goal = "Optimize.\n\n## Expected Outputs\n- /var/lib/charliebot/synthetic/result.txt\n";
    let spec = task_goal_at(goal, path, None).unwrap();
    assert!(
      spec.contains(
        "- /var/lib/charliebot/synthetic/result.txt\n- /var/lib/charliebot/synthetic/loops/1/iter_*.md"
      ),
      "{spec:?}"
    );
    let none = task_goal_at("Optimize.\n\n## Expected Outputs\n- (none)\n", path, None).unwrap();
    assert!(
      none.contains("## Expected Outputs\n- /var/lib/charliebot/synthetic/loops/1/iter_*.md"),
      "{none:?}"
    );
    assert!(!none.contains("- (none)"), "{none:?}");
    let existing =
      "Optimize.\n\n## Expected Outputs\n- /var/lib/charliebot/synthetic/loops/1/iter_*.md\n";
    assert_eq!(task_goal_at(existing, path, None).unwrap(), existing);
    assert!(
      task_goal_at("Optimize.\n\n## Expected Outputs\n- ref:refs/tags/release\n", path, None)
        .is_err()
    );
    assert!(
      task_goal_at("Optimize.\n\n## Expected Outputs\n- artifacts/result.txt\n", path, None)
        .is_err()
    );
  }

  #[test]
  fn unrelated_tmpfs_output_in_goal_is_refused() {
    let loop_dir = tempfile::Builder::new()
      .prefix("improve-loop-")
      .tempdir_in("/tmp")
      .expect("a temporary loop directory");
    let outside = tempfile::Builder::new()
      .prefix("improve-outside-")
      .tempdir_in("/tmp")
      .expect("an unrelated temporary directory");
    let output = outside.path().join("other.md");
    std::fs::write(&output, "outside").unwrap();
    let goal = format!("Improve the model.\n\n## Expected Outputs\n- {}\n", output.display());

    let error = task_goal_at(&goal, loop_dir.path(), None).unwrap_err().to_string();

    assert!(error.contains("tmpfs root outside the allowed directories"), "{error}");
  }
}
