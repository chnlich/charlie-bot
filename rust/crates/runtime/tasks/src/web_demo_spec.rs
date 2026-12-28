//! The dispatch refusal of an implement spec that names a web change path and no demo.
//!
//! `charliebot land` refuses a web page change whose PR body has no `Demo:` line (`web_screenshots::check_pr_body`), and
//! a reviewed fix that reaches that refusal ends blocked after its review run. Dispatch states the same requirement for
//! the spec: an implement task with a repository whose path sections (Source Files, Required Behavior, Acceptance Tests
//! or Reviewer Checklist) name a web change path names its demo. A web change path is a `web/` path outside the web
//! package's `tests` directory, a web page path that the land check's page rule counts
//! (`web_screenshots::is_web_page_path`), or a path that `protected::counts_as_web` marks. A test file changes no pixel
//! of a page, so it names no demo. A build output under `web/` that git ignores and the checkout does not track, such
//! as `web/target/`, is no part of a change and names no demo. The `Demo:` line is read by the land check's own reading
//! (`web_screenshots::demo_names`), so a line that dispatch accepts has the form that the land check reads.

use std::path::Path;

use charliebot_services::pages::WEB_DIR_NAME;
use charliebot_store::metadata::TaskType;

use crate::task_spec_headings::{
  ACCEPTANCE_TESTS, REQUIRED_BEHAVIOR, REVIEWER_CHECKLIST, SOURCE_FILES, is_heading,
  is_next_heading,
};
use crate::web_screenshots::{demo_names, is_web_page_path, protected};

/// The sections whose text can name the paths that a change touches.
const PATH_SECTIONS: [&str; 4] =
  [SOURCE_FILES, REQUIRED_BEHAVIOR, ACCEPTANCE_TESTS, REVIEWER_CHECKLIST];

/// The punctuation that wraps a word of a spec, shed before the word is read as a path or a file name.
const WORD_WRAPPERS: &[char] = &['`', '"', '\'', '(', ')', '[', ']', '<', '>', ',', ';', ':', '.'];

/// The directory of the web package's tests, below the web directory.
const WEB_TESTS_DIR_NAME: &str = "tests";

/// The accepted forms of a demo. The refusal and `charliebot delegate --help` both state them from this constant.
pub const DEMO_FORMS: &str = "a `Demo: <file name>` line, or a line that says the change keeps the look and names its \
  approved `.png` picture";

/// Refuse an implement spec with a repository that names a web change path in its path sections and names no demo.
/// Every other spec passes: a quick-edit, script-run or verify task, a repo-less implement, a spec whose path
/// sections name no web change path, and a spec whose only such web paths are build outputs.
pub fn refuse_unnamed_web_demo(
  spec: &str,
  task_type: Option<TaskType>,
  repo: Option<&Path>,
) -> Result<(), String> {
  if task_type != Some(TaskType::Implement) {
    return Ok(());
  }
  let Some(repo) = repo else {
    return Ok(());
  };
  let Some(path) = web_path_in_path_sections(spec, repo)? else {
    return Ok(());
  };
  if names_demo(spec) {
    return Ok(());
  }
  Err(format!(
    "the spec names the web change path '{path}' but has no Demo line: name the demo with {DEMO_FORMS}. A web page \
     change (`charliebot land --help` defines it) also needs a `View:` path and a capture at each window size in \
     dev/window-sizes.json"
  ))
}

/// The first web change path that a path section of the spec names and that is not a build output, in the spec's order.
fn web_path_in_path_sections<'a>(spec: &'a str, repo: &Path) -> Result<Option<&'a str>, String> {
  let mut in_path_section = false;
  for line in spec.lines() {
    if is_next_heading(&line) {
      in_path_section = PATH_SECTIONS.iter().any(|name| is_heading(line, name));
    } else if in_path_section {
      for path in line.split_whitespace().filter_map(web_change_path) {
        if !is_build_output(repo, path)? {
          return Ok(Some(path));
        }
      }
    }
  }
  Ok(None)
}

/// The word as a web change path: a repository path under `web/`, relative to the repository, that is no test file
/// (`web/static/js/chat/status-panel.js`); a web page path that the land check's page rule counts (a page template
/// under `prompts/`, an HTML page source); or a path that the protected list marks as a web change, as the gate counts
/// it. The word `web` in prose, and a `web/` inside a longer path such as `rust/web/x`, name no such path.
fn web_change_path(word: &str) -> Option<&str> {
  let path = word.trim_matches(WORD_WRAPPERS);
  let under_web = path
    .strip_prefix(WEB_DIR_NAME)
    .and_then(|rest| rest.strip_prefix('/'))
    .is_some_and(|rest| !rest.is_empty());
  let web_source = under_web && !is_web_test_path(path);
  (web_source || is_web_page_path(path) || protected::counts_as_web(path)).then_some(path)
}

/// Whether `path` is a path under the web package's `tests` directory (`web/tests/`), such as
/// `web/tests/chat_status_panel.integration.test.js` or the stubs and data beside it. The land check's page rule counts
/// none of them (`is_served_path` takes only the `templates` and `static` directories), so the two readings agree.
fn is_web_test_path(path: &str) -> bool {
  let mut parts = path.split('/');
  parts.next() == Some(WEB_DIR_NAME) && parts.next() == Some(WEB_TESTS_DIR_NAME)
}

/// Whether `path` is a build output: a path under the web directory that git ignores and the checkout does not track. A
/// protected path outside the web directory is never one, so it still names its demo.
fn is_build_output(repo: &Path, path: &str) -> Result<bool, String> {
  let under_web_dir = path.strip_prefix(WEB_DIR_NAME).is_some_and(|rest| rest.starts_with('/'));
  Ok(under_web_dir && !is_tracked(repo, path)? && is_ignored(repo, path)?)
}

/// Whether the index of `repo` tracks the path, as a file or as a directory with tracked files in it. A trailing slash
/// is shed first, because `git ls-files` matches no file under a name with a trailing slash.
fn is_tracked(repo: &Path, path: &str) -> Result<bool, String> {
  let name = path.trim_end_matches('/');
  let output = charliebot_core::git::output(repo, &["ls-files", "-z", "--", name], &[])
    .map_err(|error| format!("run git ls-files in {}: {error}", repo.display()))?;
  if !output.status.success() {
    return Err(format!(
      "git ls-files {name} in {} failed: {}",
      repo.display(),
      String::from_utf8_lossy(&output.stderr).trim_end()
    ));
  }
  Ok(!output.stdout.is_empty())
}

/// Whether git ignores the path in `repo`, judged as a file and as a directory. Git judges a path without a trailing
/// slash as a directory only when the checkout holds it, so a build directory absent from a fresh checkout, such as
/// `web/target`, reads as a file that the directory pattern `web/target/` does not match.
fn is_ignored(repo: &Path, path: &str) -> Result<bool, String> {
  let name = path.trim_end_matches('/');
  Ok(check_ignore(repo, name)? || check_ignore(repo, &format!("{name}/"))?)
}

/// Whether git ignores `path` as given. `git check-ignore` exits 0 for an ignored path and 1 for a path it does not
/// ignore. Any other exit is an error.
fn check_ignore(repo: &Path, path: &str) -> Result<bool, String> {
  let output = charliebot_core::git::output(repo, &["check-ignore", "-q", "--", path], &[])
    .map_err(|error| format!("run git check-ignore in {}: {error}", repo.display()))?;
  match output.status.code() {
    Some(0) => Ok(true),
    Some(1) => Ok(false),
    _ => Err(format!(
      "git check-ignore {path} in {} failed: {}",
      repo.display(),
      String::from_utf8_lossy(&output.stderr).trim_end()
    )),
  }
}

/// Whether the spec names its demo: a `Demo:` line that names a file, read as the land check reads it, or a line that
/// says the change keeps the look and names a `.png` picture.
fn names_demo(spec: &str) -> bool {
  !demo_names(spec).is_empty() || spec.lines().any(keeps_the_look_of_a_picture)
}

/// Whether a line says the change keeps the look and names a `.png` file as its approved picture.
fn keeps_the_look_of_a_picture(line: &str) -> bool {
  let lower = line.to_ascii_lowercase();
  (lower.contains("keeps the look") || lower.contains("keep the look"))
    && line.split_whitespace().any(names_png)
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

  /// A git repository whose `.gitignore` holds the given patterns.
  fn repo_ignoring(patterns: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temporary directory exists");
    std::fs::write(dir.path().join(".gitignore"), patterns).expect("the ignore file is written");
    let init = charliebot_core::git::output(dir.path(), &["init", "-q"], &[]).expect("git runs");
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
    dir
  }

  /// A git repository whose `.gitignore` ignores the web build directory, as the CharlieBot repository's does.
  fn repo_ignoring_web_build() -> tempfile::TempDir {
    repo_ignoring("web/target/\n")
  }

  /// Writes `file` in `repo` and stages it past the ignore rules, so that the index tracks it as a checkout does.
  fn track(repo: &Path, file: &str) {
    let path = repo.join(file);
    std::fs::create_dir_all(path.parent().expect("a file has a parent directory"))
      .expect("the directory is created");
    std::fs::write(&path, "tracked\n").expect("the file is written");
    let add =
      charliebot_core::git::output(repo, &["add", "-f", "--", file], &[]).expect("git runs");
    assert!(add.status.success(), "{}", String::from_utf8_lossy(&add.stderr));
  }

  #[test]
  fn a_web_path_without_a_demo_is_refused_and_the_message_names_the_demo_line() {
    let repo = repo_ignoring_web_build();
    let refusal =
      refuse_unnamed_web_demo(WEB_NO_DEMO, Some(TaskType::Implement), Some(repo.path()))
        .expect_err("a spec with no demo is refused");
    assert!(refusal.contains("has no Demo line"), "{refusal}");
    assert!(refusal.contains("web/static/js/chat/status-panel.js"), "{refusal}");
  }

  #[test]
  fn a_protected_web_change_path_without_a_demo_is_refused() {
    let repo = repo_ignoring_web_build();
    let gate_edit = WEB_NO_DEMO.replace(
      "`web/static/js/chat/status-panel.js`",
      "`rust/crates/runtime/tasks/src/web_screenshots/change_gate.rs`",
    );
    let refusal = refuse_unnamed_web_demo(&gate_edit, Some(TaskType::Implement), Some(repo.path()))
      .expect_err("a spec that names a protected web change path with no demo is refused");
    assert!(
      refusal.contains("rust/crates/runtime/tasks/src/web_screenshots/change_gate.rs"),
      "{refusal}"
    );
  }

  #[test]
  fn a_demo_line_or_a_keep_the_look_line_that_names_a_picture_passes() {
    let repo = repo_ignoring_web_build();
    let with_demo = format!("{WEB_NO_DEMO}\nDemo: status-panel.png\n");
    assert_eq!(
      refuse_unnamed_web_demo(&with_demo, Some(TaskType::Implement), Some(repo.path())),
      Ok(())
    );
    let keeps_look = WEB_NO_DEMO.replace(
      "- The Status suite passes.",
      "- The change keeps the look; the approved picture is `status-panel.png`.",
    );
    assert_eq!(
      refuse_unnamed_web_demo(&keeps_look, Some(TaskType::Implement), Some(repo.path())),
      Ok(())
    );
    let no_picture =
      WEB_NO_DEMO.replace("- The Status suite passes.", "- The change keeps the look.");
    assert!(
      refuse_unnamed_web_demo(&no_picture, Some(TaskType::Implement), Some(repo.path())).is_err()
    );
  }

  #[test]
  fn a_spec_whose_path_sections_name_no_web_path_passes() {
    let repo = repo_ignoring_web_build();
    // The web path sits in Goal and Out of Scope, and the path section mentions `web` only in prose.
    let rust_only = "## Goal\nFix the status panel in `web/static/js/chat/status-panel.js`.\n\n## Source Files\n- (none)\n\n\
      ## Required Behavior\n- Change `rust/crates/x/src/lib.rs`; the web status panel shows the same state.\n\n\
      ## Out of Scope\n- `web/static/js/chat/status-panel.js` stays as it is.\n";
    assert_eq!(
      refuse_unnamed_web_demo(rust_only, Some(TaskType::Implement), Some(repo.path())),
      Ok(())
    );
  }

  #[test]
  fn a_build_output_under_the_web_directory_names_no_demo() {
    let repo = repo_ignoring_web_build();
    let build_output = "## Goal\nKeep the Status suite green.\n\n## Acceptance Tests\n\
      - The suite's report is `web/target/node-test/junit.xml`.\n";
    assert_eq!(
      refuse_unnamed_web_demo(build_output, Some(TaskType::Implement), Some(repo.path())),
      Ok(())
    );
  }

  #[test]
  fn a_build_directory_named_without_a_trailing_slash_names_no_demo() {
    let repo = repo_ignoring_web_build();
    let spec = "## Goal\nClean the web build output.\n\n## Required Behavior\n\
      - The remote-run clean removes `web/target`.\n\n\
      ## Acceptance Tests\n- The clean leaves the sources as they were.\n";
    assert_eq!(refuse_unnamed_web_demo(spec, Some(TaskType::Implement), Some(repo.path())), Ok(()));
  }

  #[test]
  fn a_web_source_directory_named_without_a_trailing_slash_still_needs_its_demo() {
    let repo = repo_ignoring_web_build();
    let spec = WEB_NO_DEMO.replace("`web/static/js/chat/status-panel.js`", "`web/static/js/chat`");
    let refusal = refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path()))
      .expect_err("a web source directory with no demo is refused");
    assert!(refusal.contains("'web/static/js/chat'"), "{refusal}");
  }

  #[test]
  fn a_tracked_web_file_that_an_ignore_rule_matches_still_needs_its_demo_with_or_without_a_slash() {
    let repo = repo_ignoring("web/target/\n*.min.js\n");
    track(repo.path(), "web/static/js/lib.min.js");
    for path in ["web/static/js/lib.min.js", "web/static/js/lib.min.js/"] {
      let spec = WEB_NO_DEMO.replace("`web/static/js/chat/status-panel.js`", &format!("`{path}`"));
      let refusal = refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path()))
        .expect_err("a tracked web path is refused whether or not an ignore rule matches it");
      assert!(refusal.contains(path), "{refusal}");
    }
  }

  #[test]
  fn a_git_ignored_protected_path_outside_the_web_directory_still_needs_its_demo() {
    let repo = repo_ignoring("dev/window-sizes.json\n");
    let spec =
      WEB_NO_DEMO.replace("`web/static/js/chat/status-panel.js`", "`dev/window-sizes.json`");
    let refusal = refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path()))
      .expect_err("only a build output under the web directory names no demo");
    assert!(refusal.contains("dev/window-sizes.json"), "{refusal}");
  }

  #[test]
  fn a_real_web_file_after_a_build_output_still_needs_its_demo() {
    let repo = repo_ignoring_web_build();
    let spec = WEB_NO_DEMO.replace(
      "- Change `web/static/js/chat/status-panel.js`",
      "- Read `web/target/node-test/junit.xml`, then change `web/static/js/chat/status-panel.js`",
    );
    let refusal = refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path()))
      .expect_err("the real web file still needs its demo");
    assert!(refusal.contains("web/static/js/chat/status-panel.js"), "{refusal}");
    assert!(!refusal.contains("junit.xml"), "{refusal}");
  }

  #[test]
  fn a_spec_that_names_only_web_test_files_passes() {
    let repo = repo_ignoring_web_build();
    let tests = [
      "web/tests/chat_status_panel.integration.test.js",
      "web/tests/data/row_shift_11row.json",
      "web/tests/",
    ];
    for path in tests {
      assert!(!is_web_page_path(path), "the land check's page rule counts no test path: {path}");
    }
    let spec = WEB_NO_DEMO
      .replace(
        "- Change `web/static/js/chat/status-panel.js` so a click survives a redraw.",
        "- Add the first-paint check to `web/tests/chat_status_panel.integration.test.js`, reading \
         `web/tests/data/row_shift_11row.json`.",
      )
      .replace("- The Status suite passes.", "- The suite in `web/tests/` passes.");
    assert_eq!(
      refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path())),
      Ok(())
    );
  }

  #[test]
  fn a_web_test_file_beside_a_web_source_file_is_refused_for_the_source() {
    let repo = repo_ignoring_web_build();
    let spec = WEB_NO_DEMO.replace(
      "- Change `web/static/js/chat/status-panel.js` so a click survives a redraw.",
      "- Add the check to `web/tests/chat_status_panel.integration.test.js` and change \
       `web/static/js/chat/status-panel.js` so a click survives a redraw.",
    );
    let refusal = refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path()))
      .expect_err("a spec that also names a web source file is refused");
    assert!(refusal.contains("'web/static/js/chat/status-panel.js'"), "{refusal}");
    assert!(!refusal.contains("web/tests/"), "{refusal}");
  }

  #[test]
  fn a_page_template_outside_the_web_directory_needs_its_demo() {
    let repo = repo_ignoring_web_build();
    let spec =
      WEB_NO_DEMO.replace("`web/static/js/chat/status-panel.js`", "`prompts/plan_template.html`");
    let refusal = refuse_unnamed_web_demo(&spec, Some(TaskType::Implement), Some(repo.path()))
      .expect_err("a page template that the land check counts as a web page change is refused");
    assert!(refusal.contains("prompts/plan_template.html"), "{refusal}");
  }

  #[test]
  fn quick_edit_script_run_verify_and_repo_less_implement_pass_unchanged() {
    let repo = repo_ignoring_web_build();
    for task_type in [TaskType::QuickEdit, TaskType::ScriptRun, TaskType::Verify] {
      assert_eq!(
        refuse_unnamed_web_demo(WEB_NO_DEMO, Some(task_type), Some(repo.path())),
        Ok(()),
        "{}",
        task_type.as_str()
      );
    }
    assert_eq!(refuse_unnamed_web_demo(WEB_NO_DEMO, Some(TaskType::Implement), None), Ok(()));
  }
}
