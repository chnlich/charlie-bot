//! The protected file list: the CharlieBot files that decide, check, write or read the `charliebot/screenshots` status
//! and the merge path. A change to one of them reaches main only through `charliebot land` or the improve round's
//! `pr-merge`, because the check those routes run is made of these files. Each entry says whether a change to it also
//! counts as a web page change, which needs screenshots and, on a landing, the review's reads.
//!
//! An entry that ends in `/` names a directory, and every file under it is protected.

/// One protected entry: a file, or a directory (ending in `/`), and whether a change to it counts as a web page change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtectedPath {
  pub path: &'static str,
  pub counts_as_web: bool,
}

/// The protected list. The six entries that count as web changes are the classifier files: a change to one can let the
/// web page decision miss a new interface, so it needs the screenshots that a page change needs.
pub const PROTECTED_PATHS: &[ProtectedPath] = &[
  ProtectedPath { path: "rust/crates/infra/web_paths/", counts_as_web: true },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/web_screenshots.rs", counts_as_web: true },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/web_screenshots/", counts_as_web: true },
  ProtectedPath { path: "rust/crates/runtime/services/src/pages.rs", counts_as_web: true },
  ProtectedPath { path: "rust/crates/app/cli/src/commands/screenshots.rs", counts_as_web: true },
  ProtectedPath { path: "dev/window-sizes.json", counts_as_web: true },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/land.rs", counts_as_web: false },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/land/review_gate.rs", counts_as_web: false },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/land/status_post.rs", counts_as_web: false },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/land_queue.rs", counts_as_web: false },
  ProtectedPath { path: "rust/crates/runtime/tasks/src/landing_caller.rs", counts_as_web: false },
  ProtectedPath { path: "rust/crates/app/cli/src/commands/land_queue.rs", counts_as_web: false },
  ProtectedPath { path: "rust/crates/runtime/agents/gh_wrapper/gh", counts_as_web: false },
  ProtectedPath { path: "dev/improve/github-post.sh", counts_as_web: false },
  ProtectedPath { path: "dev/improve/web-evidence.sh", counts_as_web: false },
  ProtectedPath { path: "dev/improve/live-sessions.sh", counts_as_web: false },
  ProtectedPath { path: "dev/git-hooks/pre-push", counts_as_web: false },
  ProtectedPath { path: ".github/workflows/", counts_as_web: false },
];

/// The entry of the list that covers `path`: the same file, or a file under a directory entry.
pub fn protected_entry(path: &str) -> Option<&'static ProtectedPath> {
  PROTECTED_PATHS.iter().find(|entry| {
    if entry.path.ends_with('/') { path.starts_with(entry.path) } else { path == entry.path }
  })
}

/// The changed paths that the list protects, in the order given.
pub fn protected_paths(changed: &[String]) -> Vec<&str> {
  changed.iter().map(String::as_str).filter(|path| protected_entry(path).is_some()).collect()
}

/// Whether a change to `path` counts as a web page change by the list's marker.
pub fn counts_as_web(path: &str) -> bool {
  protected_entry(path).is_some_and(|entry| entry.counts_as_web)
}

/// The entries that mark a web page change, as `charliebot land --help` names them: a file in backticks, and a
/// directory as the files under it, in the list's order.
pub fn web_change_paths_text() -> String {
  let names: Vec<String> = PROTECTED_PATHS
    .iter()
    .filter(|entry| entry.counts_as_web)
    .map(|entry| match entry.path.strip_suffix('/') {
      Some(directory) => format!("the files under `{directory}/`"),
      None => format!("`{}`", entry.path),
    })
    .collect();
  let (last, rest) = names.split_last().expect("the protected list marks at least one web change");
  if rest.is_empty() { last.clone() } else { format!("{} and {last}", rest.join(", ")) }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::*;

  #[test]
  fn every_entry_names_a_file_or_directory_of_the_tree() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    for entry in PROTECTED_PATHS {
      let path = root.join(entry.path);
      assert!(path.exists(), "{} names no file or directory of the tree", entry.path);
    }
  }

  #[test]
  fn a_directory_entry_covers_the_files_under_it_and_a_file_entry_only_itself() {
    assert!(
      protected_entry("rust/crates/runtime/tasks/src/web_screenshots/landing_check.rs").is_some()
    );
    assert!(protected_entry(".github/workflows/screenshots-status.yml").is_some());
    assert!(protected_entry("rust/crates/runtime/tasks/src/land.rs").is_some());
    assert!(protected_entry("rust/crates/runtime/tasks/src/land/shared.rs").is_none());
    assert!(protected_entry("rust/crates/runtime/tasks/src/git.rs").is_none());
  }

  #[test]
  fn only_the_classifier_files_count_as_web_changes() {
    assert!(counts_as_web("rust/crates/infra/web_paths/src/rust_pages.rs"));
    assert!(counts_as_web("dev/window-sizes.json"));
    assert!(counts_as_web("rust/crates/runtime/services/src/pages.rs"));
    assert!(counts_as_web("rust/crates/runtime/tasks/src/web_screenshots/change_gate.rs"));
    assert!(!counts_as_web("dev/improve/github-post.sh"));
    assert!(!counts_as_web(".github/workflows/ci.yml"));
  }

  #[test]
  fn a_rename_out_of_a_protected_directory_is_protected_by_its_old_name() {
    // The workflow lists both names of a rename.
    let changed = vec![
      "docs/protected.rs".to_string(),
      "rust/crates/infra/web_paths/src/protected.rs".to_string(),
    ];
    assert_eq!(protected_paths(&changed), ["rust/crates/infra/web_paths/src/protected.rs"]);
  }

  #[test]
  fn the_protected_paths_keep_their_order() {
    let changed = vec![
      "src/a.rs".to_string(),
      "dev/git-hooks/pre-push".to_string(),
      ".github/workflows/ci.yml".to_string(),
    ];
    assert_eq!(protected_paths(&changed), ["dev/git-hooks/pre-push", ".github/workflows/ci.yml"]);
  }
}
