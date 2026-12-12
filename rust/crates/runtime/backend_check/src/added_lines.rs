//! The lines a diff adds, per file: the reader of `git diff -U0` text, and the keep that a gate applies to its hits.
//!
//! A landing reads its task branch's added lines (`charliebot_tasks::land`), and `backend check --staged` reads the
//! index's. Both parse the same text the same way, so a landing and a commit gate name the same sites.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::git;

use crate::types::Hit;

/// The new-side line numbers that a diff marks as added, per file, keyed by the path relative to the repository.
pub type AddedLines = BTreeMap<PathBuf, BTreeSet<usize>>;

/// The `git diff` options that read added lines: every file as text, new-side paths, no renames and no context lines.
/// A range, or `--cached`, follows them.
pub const DIFF_ARGS: [&str; 11] = [
  "-c",
  "core.quotePath=false",
  "diff",
  "--text",
  "--no-renames",
  "--no-color",
  "--no-ext-diff",
  "--no-textconv",
  "--src-prefix=a/",
  "--dst-prefix=b/",
  "-U0",
];

/// The lines that the index holds beyond HEAD, which a commit would add: the lines of `git diff --cached` in `dir`.
pub fn staged_added_lines(dir: &Path) -> anyhow::Result<AddedLines> {
  let mut args = DIFF_ARGS.to_vec();
  args.push("--cached");
  let output = git::output(dir, &args, &[])
    .with_context(|| format!("cannot run git diff --cached in {}", dir.display()))?;
  anyhow::ensure!(
    output.status.success(),
    "git diff --cached failed in {}: {}",
    dir.display(),
    String::from_utf8_lossy(&output.stderr).trim_end()
  );
  let diff = String::from_utf8(output.stdout)
    .with_context(|| format!("the staged diff in {} is not UTF-8", dir.display()))?;
  parse_added_lines(&diff).with_context(|| format!("reading the staged diff in {}", dir.display()))
}

/// Reads the added lines of a `-U0` diff text. A `diff --git` line opens a file's header, and the header's `+++` line
/// names the file; a `@@` line opens a hunk, whose new-side range lists the added lines. A hunk's body lines begin with
/// `+`, `-` or a space, so a body line never reads as a header.
pub fn parse_added_lines(diff: &str) -> anyhow::Result<AddedLines> {
  let mut added = AddedLines::new();
  let mut file: Option<PathBuf> = None;
  let mut in_header = false;
  for line in diff.lines() {
    if line.starts_with("diff --git ") {
      file = None;
      in_header = true;
    } else if let Some(path) = line.strip_prefix("+++ ").filter(|_| in_header) {
      file = header_path(path)?;
    } else if let Some(hunk) = line.strip_prefix("@@ ") {
      in_header = false;
      let new_side = hunk
        .split_whitespace()
        .find_map(|token| token.strip_prefix('+'))
        .ok_or_else(|| anyhow::anyhow!("a hunk header without a new-side range: {line}"))?;
      let (start, count) = new_side.split_once(',').unwrap_or((new_side, "1"));
      let start: usize = start.parse().with_context(|| format!("the hunk header {line}"))?;
      let count: usize = count.parse().with_context(|| format!("the hunk header {line}"))?;
      if count == 0 {
        continue;
      }
      let path =
        file.as_ref().ok_or_else(|| anyhow::anyhow!("the hunk {line} has no file header"))?;
      added.entry(path.clone()).or_default().extend(start..start + count);
    }
  }
  Ok(added)
}

/// The path that a `+++` header names: `b/<path>`, or none for `/dev/null`, a deleted file. git quotes a path with
/// unusual characters, and the check reads only plain paths, so a quoted one is an error.
fn header_path(path: &str) -> anyhow::Result<Option<PathBuf>> {
  if path == "/dev/null" {
    return Ok(None);
  }
  // git ends a name that holds a space with a tab, so the tab is not part of the path.
  let plain = path.trim_end_matches('\t');
  anyhow::ensure!(
    !plain.starts_with('"'),
    "git quoted the diff path {plain}; the backend-literal check reads plain paths"
  );
  let relative = plain
    .strip_prefix("b/")
    .ok_or_else(|| anyhow::anyhow!("the file header {path} has no b/ path"))?;
  Ok(Some(PathBuf::from(relative)))
}

/// The hits that sit on a line the diff adds. The scan canonicalizes the paths it reads, so each hit is matched under
/// the canonical worktree; a hit outside the worktree is no added line of it.
pub fn keep_added_sites(
  hits: Vec<Hit>,
  worktree: &Path,
  added: &AddedLines,
) -> anyhow::Result<Vec<Hit>> {
  let root = std::fs::canonicalize(worktree)
    .with_context(|| format!("cannot read the worktree {}", worktree.display()))?;
  let is_added = |hit: &Hit| {
    let lines = hit.path.strip_prefix(&root).ok().and_then(|relative| added.get(relative));
    lines.is_some_and(|lines| lines.contains(&hit.line))
  };
  Ok(hits.into_iter().filter(is_added).collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A `-U0` diff with a pure deletion, a deleted file and an added block reads only the added block's lines.
  #[test]
  fn parse_keeps_only_the_added_block() {
    let diff = "\
diff --git a/entries/a.md b/entries/a.md
--- a/entries/a.md
+++ b/entries/a.md
@@ -3,2 +2,0 @@ context
-gone one
-gone two
@@ -10 +10,2 @@ context
-old
+new one
+new two
diff --git a/entries/b.md b/entries/b.md
--- a/entries/b.md
+++ /dev/null
@@ -1,2 +0,0 @@
-was here
-was here too
";
    let added = parse_added_lines(diff).unwrap();
    assert_eq!(
      added,
      AddedLines::from([(PathBuf::from("entries/a.md"), BTreeSet::from([10, 11]))])
    );
  }

  /// git quotes a path with unusual characters. The check reads plain paths only, so a quoted one is an error.
  #[test]
  fn a_quoted_header_path_is_an_error() {
    let diff = "diff --git a/x b/x\n--- /dev/null\n+++ \"b/entries/caf\\303\\251.md\"\n@@ -0,0 +1 @@\n+glm-5.3-flash\n";
    let error = parse_added_lines(diff).unwrap_err();
    assert!(format!("{error:#}").contains("quoted"), "{error:#}");
  }
}
