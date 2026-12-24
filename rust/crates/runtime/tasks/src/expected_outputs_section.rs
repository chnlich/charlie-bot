//! The text of a task spec's `## Expected Outputs` section: its heading, its empty form and the edit that declares an
//! output. `expected_outputs` re-exports the public names.

use charliebot_store::task_spec_none_line;
use charliebot_store::test_conditions::NONE_LINE;

/// The heading of the section.
pub const HEADING: &str = "## Expected Outputs";
/// The section of a spec that declares no output.
pub const NONE_SECTION: &str = concat!("## Expected Outputs\n", task_spec_none_line!());

/// `spec`, whose section declares `outputs`, with `output` declared as well.
pub(crate) fn declare(spec: &str, outputs: Option<Vec<String>>, output: &str) -> String {
  let Some(outputs) = outputs else {
    return format!("{spec}\n\n{HEADING}\n- {output}\n");
  };
  if outputs.iter().any(|declared| declared == output) {
    return spec.to_string();
  }
  let mut lines = spec.lines().map(str::to_string).collect::<Vec<_>>();
  let heading =
    lines.iter().position(|line| line.trim_end() == HEADING).expect("parsed section exists");
  let end = lines
    .iter()
    .enumerate()
    .skip(heading + 1)
    .find_map(|(index, line)| line.starts_with("## ").then_some(index))
    .unwrap_or(lines.len());
  if outputs.is_empty() {
    let none = lines[heading + 1..end]
      .iter()
      .position(|line| line.trim() == NONE_LINE)
      .map(|index| heading + 1 + index)
      .expect("the empty output declaration is the none line");
    lines[none] = format!("- {output}");
  } else {
    lines.insert(end, format!("- {output}"));
  }
  let mut joined = lines.join("\n");
  if spec.ends_with('\n') {
    joined.push('\n');
  }
  joined
}
