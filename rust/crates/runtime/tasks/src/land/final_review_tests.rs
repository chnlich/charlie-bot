//! The final-resolution check of a rebase conflict (`final_review::resolves_only_conflicts`) on its own repository.

use std::fs;

use super::final_review::resolves_only_conflicts;
use super::review_gate_tests::git_in;

/// A rename/rename conflict on `other.txt`: the reviewed change renames it to `r.txt` and main renames it to `m.txt`.
/// The merge conflicts on all three names, and the merged tree holds `m.txt` and `r.txt` but not `other.txt`.
#[tokio::test]
async fn a_head_that_renames_an_outside_path_onto_a_conflicted_name_fails_the_check() {
  let root = tempfile::tempdir().unwrap();
  let repo = root.path();
  git_in(repo, &["init", "-q", "-b", "main"]);
  fs::write(repo.join("other.txt"), "common line\n".repeat(20)).unwrap();
  fs::write(repo.join("extra.txt"), "outside line\n".repeat(20)).unwrap();
  git_in(repo, &["add", "."]);
  git_in(repo, &["commit", "-q", "-m", "base"]);
  git_in(repo, &["checkout", "-q", "-b", "reviewed"]);
  git_in(repo, &["mv", "other.txt", "r.txt"]);
  git_in(repo, &["commit", "-q", "-m", "reviewed"]);
  git_in(repo, &["checkout", "-q", "main"]);
  git_in(repo, &["mv", "other.txt", "m.txt"]);
  git_in(repo, &["commit", "-q", "-m", "main"]);
  git_in(repo, &["checkout", "-q", "-b", "task"]);
  // The head takes the outside file under the conflicted name `other.txt`, so it changes `extra.txt` as well.
  git_in(repo, &["mv", "extra.txt", "other.txt"]);
  git_in(repo, &["commit", "-q", "-m", "task"]);

  let resolves = resolves_only_conflicts(repo, "reviewed", "task", "main").await.unwrap();
  assert!(!resolves, "a head that renames extra.txt onto the conflicted name other.txt changes extra.txt");
}
