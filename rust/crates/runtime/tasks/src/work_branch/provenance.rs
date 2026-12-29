//! The commits a work run made itself, read from its branch's reflog.
//!
//! A branch's tip can hold history the work run did not make: a branch reset or rebased onto a base commit holds that
//! base's commits past its creation point. Counting the commits past the creation point then counts the base's commits
//! as the run's own, so a run that made none looks like one that did. The reflog records what moved the branch, so the
//! count walks it from the creation point:
//!
//! - A commit, cherry-pick or revert is the run's own work, and so is the squash commit that a landing writes onto
//!   the branch (`commit (squash)`, see `land/squash.rs`).
//! - A fast-forward is a move to a tip that descends from the branch's previous tip, whatever its reflog subject says,
//!   so a reset onto such a tip is one too. It marks the run as having made a commit unless the target already holds
//!   the new tip. So a fast-forward onto a commit the run made on another branch marks one, and a fast-forward onto a
//!   commit the target holds marks none. A rebase that fast-forwards replays nothing, so it marks nothing.
//! - A rebase replays the branch's commits onto the base it names, so the run's commits start after that base.
//! - When a reset or `branch -f` drops history, a tip the target holds clears the run's count and becomes its new
//!   start point. Otherwise the run owns `target..tip`, including rebuilt commits or a commit restored after an amend.
//!
//! The count is `start..tip`. The start point is the creation point, moved to the base of each rebase that replays
//! commits, and by each drop to the new tip or to the target. A fast-forward, including a fast-forward rebase, leaves
//! it where it is. The count is zero unless the run has marked a commit since its last drop onto a tip the target holds.
//!
//! Known limit: the count over-counts. It takes every commit past the start point, not only the commits the run
//! marked. So once the run has marked a commit, the base's commits that a fast-forward brought onto the branch count
//! as the run's own, even when the target holds them. A fast-forward can bring them in before or after the run's
//! commit. For example, the branch is cut at `a`, the base moves to `b`, the branch fast-forwards onto `b`, and the
//! run commits `c`. The count is 2 (`b` and `c`), but the run made 1.

use std::path::Path;

use anyhow::Context as _;
use charliebot_core::git::{ancestry_args, heads_ref};

use crate::git;

/// The commits a work branch made itself, as its reflog and its tip give them.
pub(crate) struct OwnCommits {
  /// The commits from the start point to the tip, or zero when the run made none since its last drop. It can include
  /// the base's commits, so it can exceed the run's own: see the known limit in the module doc.
  pub(crate) count: i64,
  /// Whether a reset onto a commit the target holds dropped the branch's earlier history, so the commits it started with are no longer on the branch.
  pub(crate) reset: bool,
}

/// What one reflog entry did to the branch.
#[derive(Debug, PartialEq, Eq)]
enum Move {
  /// A commit, cherry-pick or revert the run made, or a move other than a rebase to a new tip the target does not
  /// hold.
  Made,
  /// A move that keeps the branch's previous history and marks no commit: a no-op, a fast-forward onto a tip the target
  /// holds, or a fast-forward rebase.
  Kept,
  /// The run's commits start after `onto`: a rebase replayed them onto it, or a move dropped the branch's history for a
  /// tip that `onto`, the target, does not hold.
  Rebased { onto: String },
  /// A move that dropped the branch's previous history and put the branch at `sha`, which the target holds.
  Reset { sha: String },
}

/// The state the moves leave: the commit the run's commits start after, whether the run made one, and whether a reset
/// dropped the branch's earlier history.
#[derive(Debug, PartialEq, Eq)]
struct Folded {
  start: String,
  made: bool,
  reset: bool,
}

/// Folds the moves, oldest first, from the creation point.
fn fold_moves(creation: &str, moves: &[Move]) -> Folded {
  moves.iter().fold(
    Folded { start: creation.to_string(), made: false, reset: false },
    |state, mv| match mv {
      Move::Made => Folded { made: true, ..state },
      Move::Kept => state,
      Move::Rebased { onto } => Folded { start: onto.clone(), ..state },
      Move::Reset { sha } => Folded { start: sha.clone(), made: false, reset: true },
    },
  )
}

/// The commits `branch` counts as its own, given its current tip `tip` and the `target` it delivers to. The count can
/// include the base's commits: see the known limit in the module doc.
pub(crate) async fn own_commits(
  repo: &Path,
  branch: &str,
  tip: &str,
  target: &str,
) -> anyhow::Result<OwnCommits> {
  let (creation, moves) = read_moves(repo, branch, target).await?;
  let folded = fold_moves(&creation, &moves);
  let count = if folded.made {
    git::git_rev_list_count_checked(repo, &format!("{}..{tip}", folded.start)).await?
  } else {
    0
  };
  Ok(OwnCommits { count, reset: folded.reset })
}

/// The commits, cherry-picks and reverts that `reference`'s reflog dates later than `time`, a Unix time in seconds, and
/// that `reference` still holds. The reflog dates entries to the second, so an entry of the same second is not later.
///
/// A commit that a reset took back is no longer held. A rebase replays a commit under a new sha, so the commit then
/// stands for the tip the rebase left. `reference` is a full ref, or `HEAD` for the reflog of the worktree at `dir`.
pub(crate) async fn held_commits_after(
  dir: &Path,
  reference: &str,
  time: i64,
) -> anyhow::Result<Vec<String>> {
  let entries = reflog_entries(dir, reference).await?;
  let mut made: Vec<String> = Vec::new();
  let mut before_rebase = None;
  let mut previous: Option<&str> = None;
  for entry in &entries {
    if entry.time > time && is_run_commit(&entry.subject) {
      made.push(entry.sha.clone());
    } else if entry.subject.contains(" (start): ") {
      // The reflog of HEAD records each step of a rebase; a branch's reflog records its end alone.
      before_rebase = previous;
    } else if is_rebase(&entry.subject)
      && let Some(replaced) = before_rebase.take().or(previous)
    {
      for commit in &mut made {
        if is_ancestor(dir, commit, replaced).await? {
          commit.clone_from(&entry.sha);
        }
      }
    }
    previous = Some(&entry.sha);
  }
  let mut held = Vec::new();
  for commit in made {
    if is_ancestor(dir, &commit, reference).await? {
      held.push(commit);
    }
  }
  Ok(held)
}

/// The creation point and the moves that followed it, read from the branch's reflog. `target` decides whether a
/// fast-forward or a drop marks a commit: one whose new tip the target holds marks none.
async fn read_moves(
  repo: &Path,
  branch: &str,
  target: &str,
) -> anyhow::Result<(String, Vec<Move>)> {
  let entries = reflog_entries(repo, &heads_ref(branch)).await?;
  let (creation, later) =
    entries.split_first().with_context(|| format!("branch {branch} has no reflog entry"))?;
  let mut moves = Vec::with_capacity(later.len());
  let mut previous = creation.sha.as_str();
  for ReflogEntry { sha, subject, .. } in later {
    let mv = if is_run_commit(subject) {
      Move::Made
    } else if sha == previous {
      Move::Kept
    } else if is_ancestor(repo, previous, sha).await? {
      // A rebase that fast-forwards replays nothing. Any other fast-forward marks the run as having made a commit
      // unless the target already holds the new tip.
      let adds_run_commits = !is_rebase(subject) && !is_ancestor(repo, sha, target).await?;
      if adds_run_commits { Move::Made } else { Move::Kept }
    } else if is_rebase(subject) {
      let (_, onto) = subject.rsplit_once(" onto ").with_context(|| {
        format!("the rebase entry {subject:?} of branch {branch} names no base")
      })?;
      Move::Rebased { onto: onto.to_string() }
    } else if is_ancestor(repo, sha, target).await? {
      Move::Reset { sha: sha.clone() }
    } else {
      moves.push(Move::Rebased { onto: target.to_string() });
      Move::Made
    };
    moves.push(mv);
    previous = sha.as_str();
  }
  Ok((creation.sha.clone(), moves))
}

/// Whether a reflog subject records a commit the run made.
fn is_run_commit(subject: &str) -> bool {
  ["commit", "cherry-pick", "revert"].iter().any(|prefix| subject.starts_with(prefix))
}

/// Whether a reflog subject records a rebase. Git writes `rebase (finish)`, and `pull --rebase` writes its own
/// command line before the same marker: `pull -q --rebase origin main (finish): refs/heads/b onto <sha>`.
fn is_rebase(subject: &str) -> bool {
  subject.contains(" (finish): ")
}

/// One entry of a branch's reflog.
struct ReflogEntry {
  /// The commit the branch named after the move.
  sha: String,
  /// When the move happened, a Unix time in seconds.
  time: i64,
  /// What git says moved the branch.
  subject: String,
}

/// The entries of the reflog of `reference`, oldest first.
async fn reflog_entries(repo: &Path, reference: &str) -> anyhow::Result<Vec<ReflogEntry>> {
  let (ok, output, err) = git::git_stdout(
    repo,
    // With `--date=unix`, `%gd` reads `<ref>@{<time of the entry>}`.
    &["reflog", "show", "--date=unix", "--format=%H %gd %gs", reference],
    git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
    "git reflog show",
  )
  .await;
  anyhow::ensure!(ok, "git reflog show {reference} failed in {}: {err}", repo.display());
  // The reflog lists its newest entry first.
  output
    .lines()
    .rev()
    .map(|line| {
      parse_reflog_line(line)
        .with_context(|| format!("the reflog line {line:?} of {reference} cannot be parsed"))
    })
    .collect()
}

fn parse_reflog_line(line: &str) -> Option<ReflogEntry> {
  let (sha, rest) = line.split_once(' ')?;
  let (selector, subject) = rest.split_once(' ')?;
  let time = selector.rsplit_once("@{")?.1.strip_suffix('}')?.parse().ok()?;
  Some(ReflogEntry { sha: sha.to_string(), time, subject: subject.to_string() })
}

/// Whether `ancestor` is an ancestor of `descendant`. Git answers in its exit status: 0 when it is, 1 when it is not.
async fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> anyhow::Result<bool> {
  let proc = git::git_proc_bytes(
    repo,
    &ancestry_args(ancestor, descendant),
    git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  )
  .await
  .map_err(|error| {
    anyhow::anyhow!(
      "the ancestry check of {ancestor} against {descendant} failed: {}",
      error.text()
    )
  })?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => anyhow::bail!(
      "the ancestry check of {ancestor} against {descendant} exited {code} in {}: {}",
      repo.display(),
      git::trimmed(&proc.stderr)
    ),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_branch_with_no_move_starts_at_its_creation_and_made_nothing() {
    assert_eq!(fold_moves("A", &[]), Folded { start: "A".into(), made: false, reset: false });
  }

  #[test]
  fn a_commit_counts_from_the_creation_point() {
    assert_eq!(
      fold_moves("A", &[Move::Made]),
      Folded { start: "A".into(), made: true, reset: false }
    );
  }

  #[test]
  fn a_reset_onto_a_base_commit_drops_the_run_and_starts_again_there() {
    let moves = [Move::Reset { sha: "M".into() }];
    assert_eq!(fold_moves("A", &moves), Folded { start: "M".into(), made: false, reset: true });
  }

  #[test]
  fn a_commit_before_a_reset_is_dropped_and_a_commit_after_it_counts_from_the_reset() {
    let dropped = [Move::Made, Move::Reset { sha: "M".into() }];
    assert_eq!(fold_moves("A", &dropped), Folded { start: "M".into(), made: false, reset: true });
    let after = [Move::Made, Move::Reset { sha: "M".into() }, Move::Made];
    assert_eq!(fold_moves("A", &after), Folded { start: "M".into(), made: true, reset: true });
  }

  #[test]
  fn a_rebase_counts_the_commits_past_the_base_it_replayed_onto() {
    let rebased = [Move::Made, Move::Rebased { onto: "B".into() }];
    assert_eq!(fold_moves("A", &rebased), Folded { start: "B".into(), made: true, reset: false });
  }

  #[test]
  fn a_rebase_of_a_branch_that_made_no_commit_counts_none() {
    let rebased = [Move::Kept, Move::Rebased { onto: "B".into() }];
    assert_eq!(fold_moves("A", &rebased), Folded { start: "B".into(), made: false, reset: false });
  }

  #[test]
  fn a_fast_forward_keeps_the_run_and_its_start() {
    assert_eq!(
      fold_moves("A", &[Move::Made, Move::Kept]),
      Folded { start: "A".into(), made: true, reset: false }
    );
  }

  fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
      .arg("-C")
      .arg(dir)
      .args([
        "-c",
        "user.name=Synthetic",
        "-c",
        "user.email=synthetic@example.test",
        "-c",
        "commit.gpgsign=false",
      ])
      .args(args)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .output()
      .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
  }

  fn commit(dir: &Path, file: &str) -> String {
    std::fs::write(dir.join(file), format!("{file}\n")).expect("the file is written");
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
  }

  /// A repository on `main` at A, with branch `work` cut from A and `main` then moved on to B.
  fn repo_with_work_branch(root: &Path) -> (std::path::PathBuf, String) {
    let repo = root.join("repo");
    std::fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "base.txt");
    git(&repo, &["branch", "work"]);
    let base = commit(&repo, "moved.txt");
    (repo, base)
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_branch_moved_onto_a_newer_base_commit_counts_no_commit_of_its_own() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, base) = repo_with_work_branch(root.path());
    git(&repo, &["branch", "-f", "work", &base]);

    let own = own_commits(&repo, "work", &base, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 0, "the base's commits are not the run's own");
    assert!(!own.reset, "a move onto a descendant keeps the branch's history");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_reset_that_drops_the_run_commit_leaves_no_commit_of_its_own() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "work"]);
    commit(&repo, "run.txt");
    // `base` is main's commit, which does not hold the run's commit: the reset drops it.
    git(&repo, &["reset", "-q", "--hard", &base]);
    let tip = git(&repo, &["rev-parse", "work"]);

    let own = own_commits(&repo, "work", &tip, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 0);
    assert!(own.reset, "the reset dropped the run's commit");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn an_amend_taken_back_by_a_reset_counts_the_run_commit() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, _base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "work"]);
    let made = commit(&repo, "run.txt");
    git(&repo, &["commit", "-q", "--amend", "-m", "amended"]);
    git(&repo, &["reset", "-q", "--hard", &made]);

    let own = own_commits(&repo, "work", &made, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 1, "the commit the reset restored is the run's own");
    assert!(!own.reset);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_merge_fast_forward_onto_a_newer_base_commit_counts_no_commit_of_its_own() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "work"]);
    // The reflog subject is `merge main: Fast-forward`, the one a work run's `git merge --ff-only` leaves.
    git(&repo, &["merge", "-q", "--ff-only", "main"]);

    let own = own_commits(&repo, "work", &base, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 0, "the base's commit is not the run's own");
    assert!(!own.reset, "a fast-forward keeps the branch's history");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_fast_forward_onto_a_run_commit_made_on_another_branch_counts_it() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, _base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "-c", "tmp", "work"]);
    let made = commit(&repo, "run.txt");
    git(&repo, &["switch", "-q", "work"]);
    git(&repo, &["reset", "-q", "--hard", &made]);

    let own = own_commits(&repo, "work", &made, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 1, "the run's commit is not on main, so the fast-forward delivers it");
    assert!(!own.reset, "a fast-forward keeps the branch's history");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_pull_rebase_of_a_run_commit_counts_it() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, _base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "work"]);
    commit(&repo, "run.txt");
    // `pull --rebase` replays the run's commit onto main; its reflog subject names the pull's command line.
    git(&repo, &["pull", "-q", "--rebase", ".", "main"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let own = own_commits(&repo, "work", &tip, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 1, "the pull replayed the run's commit, so it still counts");
    assert!(!own.reset, "a pull that rebases keeps the branch's history");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_rebase_counts_only_the_run_commit_past_the_base_it_replayed_onto() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, _base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "work"]);
    commit(&repo, "run.txt");
    git(&repo, &["rebase", "-q", "main"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let own = own_commits(&repo, "work", &tip, "main").await.expect("the own commits are read");
    assert_eq!(own.count, 1, "the base's commit is not the run's own");
    assert!(!own.reset);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_commit_rebased_after_the_given_time_is_still_held() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (repo, _base) = repo_with_work_branch(root.path());
    git(&repo, &["switch", "-q", "work"]);
    commit(&repo, "run.txt");
    git(&repo, &["rebase", "-q", "main"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    for reference in ["refs/heads/work", "HEAD"] {
      let held = held_commits_after(&repo, reference, 0).await.expect("the commits are read");
      // HEAD's reflog also holds main's two commits, one of which HEAD still holds besides the rebased one.
      assert!(held.contains(&tip), "{reference}: {held:?}");
    }
  }

  #[test]
  fn a_plain_rebase_and_a_pull_rebase_are_both_rebases() {
    assert!(is_rebase("rebase (finish): refs/heads/work onto abc"));
    assert!(is_rebase("pull -q --rebase origin main (finish): refs/heads/work onto abc"));
    assert!(!is_rebase("commit: add marker"));
    assert!(!is_rebase("reset: moving to abc"));
    assert!(!is_rebase("merge origin/main: Fast-forward"));
  }

  #[test]
  fn only_commit_cherry_pick_and_revert_subjects_are_the_runs_own_work() {
    assert!(is_run_commit("commit: add marker"));
    assert!(is_run_commit("commit (amend): add marker"));
    assert!(is_run_commit("cherry-pick: add marker"));
    assert!(is_run_commit("revert: add marker"));
    assert!(is_run_commit("commit (squash): landing"));
    assert!(!is_run_commit("rebase (finish): refs/heads/task onto abc"));
    assert!(!is_run_commit("reset: moving to abc"));
    assert!(!is_run_commit("merge origin/main: Fast-forward"));
  }
}
