//! The final-review checks (`final_review`) on their own repositories: the resolution of a rebase conflict
//! (`resolves_only_conflicts`) and the move of a head by the review run (`moved_only_by_review`).

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use charliebot_store::metadata::UtcDateTime;

use super::final_review::{moved_only_by_review, resolves_only_conflicts};
use super::review_gate_tests::git_in;
use crate::landing_caller::ReviewStart;

/// The start of the review run in these tests, in stamps of `git_dated`: commits before it are dated 100 to 300, the
/// reviewed commit 200 and the repair 1100.
const START: &str = "1970-01-01T00:16:40Z";

/// Runs `git` in `dir` with its author date and committer date set to the stamps `author` and `committer`, seconds
/// since the epoch. A `None` author leaves the author date to git, as a rebase does.
fn git_dated(dir: &Path, author: Option<i64>, committer: i64, args: &[&str]) {
  let mut command = Command::new("git");
  command.args(args).env("GIT_COMMITTER_DATE", format!("@{committer} +0000")).current_dir(dir);
  if let Some(author) = author {
    command.env("GIT_AUTHOR_DATE", format!("@{author} +0000"));
  }
  let output = command.output().expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

/// A commit of `file` with `content`, dated `stamp` as both the author and the committer.
fn commit_content_dated(repo: &Path, file: &str, content: &str, stamp: i64) {
  fs::write(repo.join(file), content).unwrap();
  git_in(repo, &["add", file]);
  git_dated(repo, Some(stamp), stamp, &["commit", "-q", "-m", file]);
}

/// A commit of `file` whose content is its own name, dated `stamp` as both the author and the committer.
fn commit_dated(repo: &Path, file: &str, stamp: i64) {
  commit_content_dated(repo, file, &format!("{file}\n"), stamp);
}

/// A repository whose `task` branch holds the reviewed commit `reviewed.txt` (dated 200) and whose
/// `main` gains `main.txt` (dated 300). Returns the reviewed commit, with `task` checked out.
fn reviewed_repo(repo: &Path) -> String {
  git_in(repo, &["init", "-q", "-b", "main"]);
  // The landing's own git commit (`commit-tree`) takes its identity from the repository.
  let identity = "[user]\n\tname = synthetic\n\temail = synthetic@example.invalid\n";
  let mut config =
    fs::OpenOptions::new().append(true).open(repo.join(".git/config")).expect("the repository config opens");
  config.write_all(identity.as_bytes()).expect("the identity is written");
  commit_dated(repo, "base.txt", 100);
  git_in(repo, &["checkout", "-q", "-b", "task"]);
  commit_dated(repo, "reviewed.txt", 200);
  let reviewed = git_in(repo, &["rev-parse", "HEAD"]);
  git_in(repo, &["checkout", "-q", "main"]);
  commit_dated(repo, "main.txt", 300);
  git_in(repo, &["checkout", "-q", "task"]);
  reviewed
}

fn review_start(reviewed: &str) -> ReviewStart {
  ReviewStart {
    run_id: "review-run".to_string(),
    sha: reviewed.to_string(),
    started_at: Some(UtcDateTime::parse(START).expect("the start parses")),
  }
}

/// A review run repairs its reviewed head after its start, on a main that moved. The repair is the review's own move
/// whether the head is rebased onto the moved main or not. The rebase keeps the repair's author date, which is what
/// tells it from another run's commit, and the committer date it gives is after the start too.
#[tokio::test]
async fn a_review_repair_is_the_reviews_own_move_before_and_after_a_rebase_onto_a_moved_main() {
  let root = tempfile::tempdir().unwrap();
  let repo = root.path();
  let reviewed = reviewed_repo(repo);
  commit_dated(repo, "repair.txt", 1100);
  let review = review_start(&reviewed);
  let unrebased = git_in(repo, &["rev-parse", "task"]);
  assert!(
    moved_only_by_review(repo, &review, &unrebased, "main").await.unwrap(),
    "an unrebased repair is the review's"
  );

  git_dated(repo, None, 1200, &["rebase", "-q", "main"]);
  let rebased = git_in(repo, &["rev-parse", "task"]);
  assert_ne!(rebased, unrebased, "the rebase rewrote the repair");
  assert!(moved_only_by_review(repo, &review, &rebased, "main").await.unwrap(), "a rebased repair is the review's");
}

/// A rebased head that carries a commit another run made before the review started is refused. The landing rebases that
/// commit too, so its committer date is after the start, but its author date is still before it: the commit stays out of
/// the review's fold, and its change makes the head's tree differ. A head with no commit after the start is not moved by
/// the review either.
#[tokio::test]
async fn a_rebased_head_with_an_extra_commit_from_another_run_is_not_the_reviews_move() {
  let root = tempfile::tempdir().unwrap();
  let repo = root.path();
  let reviewed = reviewed_repo(repo);
  commit_dated(repo, "extra.txt", 400);
  commit_dated(repo, "repair.txt", 1100);
  git_dated(repo, None, 1200, &["rebase", "-q", "main"]);
  let rebased = git_in(repo, &["rev-parse", "task"]);
  let review = review_start(&reviewed);
  assert!(
    !moved_only_by_review(repo, &review, &rebased, "main").await.unwrap(),
    "the extra commit is not the review's"
  );

  assert!(
    !moved_only_by_review(repo, &review, &reviewed, "main").await.unwrap(),
    "a head with no move is not the review's"
  );
}

/// A round's repair is the review's move when the earlier rounds' repairs edit the same file. Those repairs are dated
/// before the round's start, and `review.sha` holds them, so the fold does not replay them: the head's change is the
/// reviewed change plus the round's repair, whether or not the landing rebased it onto the moved main.
#[tokio::test]
async fn a_round_repair_is_the_reviews_move_when_earlier_rounds_edited_the_same_file() {
  let root = tempfile::tempdir().unwrap();
  let repo = root.path();
  reviewed_repo(repo);
  commit_content_dated(repo, "shared.txt", "first round\n", 250);
  commit_content_dated(repo, "shared.txt", "second round\n", 260);
  let reviewed = git_in(repo, &["rev-parse", "HEAD"]);
  commit_dated(repo, "repair.txt", 1100);
  let review = review_start(&reviewed);
  let unrebased = git_in(repo, &["rev-parse", "task"]);
  assert!(
    moved_only_by_review(repo, &review, &unrebased, "main").await.unwrap(),
    "an unrebased repair is the review's, past the earlier rounds' edits"
  );

  git_dated(repo, None, 1200, &["rebase", "-q", "main"]);
  let rebased = git_in(repo, &["rev-parse", "task"]);
  assert!(
    moved_only_by_review(repo, &review, &rebased, "main").await.unwrap(),
    "a rebased repair is the review's, past the earlier rounds' edits"
  );
}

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
