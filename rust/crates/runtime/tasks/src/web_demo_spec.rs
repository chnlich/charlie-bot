//! The dispatch refusal of an implement spec that names a repository path under `web/`, or a web-change file of the
//! protected list, and no demo.
//!
//! `charliebot land` refuses a web page change whose PR body has no `Demo:` line (`web_screenshots::check_pr_body`), and
//! a reviewed fix that reaches that refusal ends blocked after its review run. Dispatch states the same requirement for
//! the spec: an implement task with a repository whose path sections (Source Files, Required Behavior, Acceptance Tests
//! or Reviewer Checklist) name a `web/` path or a path that `protected::counts_as_web` marks names its demo. The
//! `Demo:` line is read by the land check's own reading (`web_screenshots::demo_names`), so a line that dispatch
//! accepts has the form that the land check reads.

use charliebot_services::pages::WEB_DIR_NAME;
use charliebot_store::metadata::TaskType;

use crate::task_spec_headings::{is_heading, is_next_heading};
use crate::web_screenshots::{demo_names, protected};

/// The sections whose text can name the paths that a change touches.
const PATH_SECTIONS: [&str; 4] = ["Source Files", "Required Behavior", "Acceptance Tests", "Reviewer Checklist"];

/// The punctuation that wraps a word of a spec, shed before the word is read as a path or a file name.
const WORD_WRAPPERS: &[char] = &['`', '"', '\'', '(', ')', '[', ']', '<', '>', ',', ';', ':', '.'];

/// The accepted forms of a demo. The refusal and `charliebot delegate --help` both state them from this constant.
pub const DEMO_FORMS: &str = "a `Demo: <file name>` line, or a line that says the change keeps the look and names its \
  approved `.png` picture";

/// Refuse an implement spec with a repository that names a web change path in its path sections and names no demo.
/// Every other spec passes: a quick-edit, script-run or verify task, a repo-less implement, and a spec whose path
/// sections name no web change path.
pub fn refuse_unnamed_web_demo(spec: &str, task_type: Option<TaskType>, has_repo: bool) -> Result<(), String> {
  if task_type != Some(TaskType::Implement) || !has_repo {
    return Ok(());
  }
  let Some(path) = web_path_in_path_sections(spec) else {
    return Ok(());
  };
  if names_demo(spec) {
    return Ok(());
  }
  Err(format!(
    "the spec names the web path '{path}' but has no Demo line: name the demo with {DEMO_FORMS}. `charliebot land` \
     then needs that demo file, a `View:` path and a capture at each window size in dev/window-sizes.json"
  ))
}

/// The first `web/` path that a path section of the spec names, in the spec's order.
fn web_path_in_path_sections(spec: &str) -> Option<&str> {
  let mut in_path_section = false;
  spec.lines().find_map(|line| {
    if is_next_heading(&line) {
      in_path_section = PATH_SECTIONS.iter().any(|name| is_heading(line, name));
      None
    } else if in_path_section {
      line.split_whitespace().find_map(web_repo_path)
    } else {
      None
    }
  })
}

/// The word as a web change path: a repository path under `web/`, relative to the repository
/// (`web/static/js/chat/status-panel.js`), or a path that the protected list marks as a web change, as the gate
/// counts it. The word `web` in prose, and a `web/` inside a longer path such as `rust/web/x`, name no such path.
fn web_repo_path(word: &str) -> Option<&str> {
  let path = word.trim_matches(WORD_WRAPPERS);
  if protected::counts_as_web(path) {
    return Some(path);
  }
  let rest = path.strip_prefix(WEB_DIR_NAME)?.strip_prefix('/')?;
  (!rest.is_empty()).then_some(path)
}

/// Whether the spec names its demo: a `Demo:` line that names a file, read as the land check reads it, or a line that
/// says the change keeps the look and names a `.png` picture.
fn names_demo(spec: &str) -> bool {
  !demo_names(spec).is_empty() || spec.lines().any(keeps_the_look_of_a_picture)
}

/// Whether a line says the change keeps the look and names a `.png` file as its approved picture.
fn keeps_the_look_of_a_picture(line: &str) -> bool {
  let lower = line.to_ascii_lowercase();
  (lower.contains("keeps the look") || lower.contains("keep the look")) && line.split_whitespace().any(names_png)
}

/// Whether a word is a `.png` file name, with a name before the extension.
fn names_png(word: &str) -> bool {
  let name = word.trim_matches(WORD_WRAPPERS);
  name.len() > ".png".len() && name.ends_with(".png")
}

#[cfg(test)]
mod tests {
  use super::*;

  /// An implement spec whose Required Behavior names a `web/` file and no demo.
  const WEB_NO_DEMO: &str = "## Goal\nKeep the Status click through a redraw.\n\n## Source Files\n- (none)\n\n\
    ## Required Behavior\n- Change `web/static/js/chat/status-panel.js` so a click survives a redraw.\n\n\
    ## Acceptance Tests\n- The Status suite passes.\n";

  #[test]
  fn a_web_path_without_a_demo_is_refused_and_the_message_names_the_demo_line() {
    let refusal = refuse_unnamed_web_demo(WEB_NO_DEMO, Some(TaskType::Implement), true)
      .expect_err("a spec with no demo is refused");
    assert!(refusal.contains("has no Demo line"), "{refusal}");
    assert!(refusal.contains("web/static/js/chat/status-panel.js"), "{refusal}");
  }

  #[test]
  fn a_protected_web_change_path_without_a_demo_is_refused() {
    let gate_edit = WEB_NO_DEMO.replace(
      "`web/static/js/chat/status-panel.js`",
      "`rust/crates/runtime/tasks/src/web_screenshots/change_gate.rs`",
    );
    let refusal = refuse_unnamed_web_demo(&gate_edit, Some(TaskType::Implement), true)
      .expect_err("a spec that names a protected web change path with no demo is refused");
    assert!(refusal.contains("rust/crates/runtime/tasks/src/web_screenshots/change_gate.rs"), "{refusal}");
  }

  #[test]
  fn a_demo_line_or_a_keep_the_look_line_that_names_a_picture_passes() {
    let with_demo = format!("{WEB_NO_DEMO}\nDemo: status-panel.png\n");
    assert_eq!(refuse_unnamed_web_demo(&with_demo, Some(TaskType::Implement), true), Ok(()));
    let keeps_look = WEB_NO_DEMO.replace(
      "- The Status suite passes.",
      "- The change keeps the look; the approved picture is `status-panel.png`.",
    );
    assert_eq!(refuse_unnamed_web_demo(&keeps_look, Some(TaskType::Implement), true), Ok(()));
    let no_picture = WEB_NO_DEMO.replace("- The Status suite passes.", "- The change keeps the look.");
    assert!(refuse_unnamed_web_demo(&no_picture, Some(TaskType::Implement), true).is_err());
  }

  #[test]
  fn a_spec_whose_path_sections_name_no_web_path_passes() {
    // The web path sits in Goal and Out of Scope, and the path section mentions `web` only in prose.
    let rust_only = "## Goal\nFix the status panel in `web/static/js/chat/status-panel.js`.\n\n## Source Files\n- (none)\n\n\
      ## Required Behavior\n- Change `rust/crates/x/src/lib.rs`; the web status panel shows the same state.\n\n\
      ## Out of Scope\n- `web/static/js/chat/status-panel.js` stays as it is.\n";
    assert_eq!(refuse_unnamed_web_demo(rust_only, Some(TaskType::Implement), true), Ok(()));
  }

  #[test]
  fn quick_edit_script_run_verify_and_repo_less_implement_pass_unchanged() {
    for task_type in [TaskType::QuickEdit, TaskType::ScriptRun, TaskType::Verify] {
      assert_eq!(refuse_unnamed_web_demo(WEB_NO_DEMO, Some(task_type), true), Ok(()), "{}", task_type.as_str());
    }
    assert_eq!(refuse_unnamed_web_demo(WEB_NO_DEMO, Some(TaskType::Implement), false), Ok(()));
  }
}
