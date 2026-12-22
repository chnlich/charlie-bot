//! The commits a work run delivered and the branch head its review started on: counted and read once when its first
//! review run starts, and kept by every later spawned attempt of that review and read back by `charliebot land`.
//!
//! The count is the commits the work branch delivers to its base (`work_branch::delivered_commit_count`): the commits
//! the work run made on it (read from its reflog, so a base commit the branch was reset or rebased onto does not count),
//! or, for a branch started from a task branch that made none and that no reset dropped, the inherited commits that the
//! base does not hold yet. A base that moves forward after the branch was created does not change the count, even when
//! it advances to include a branch commit. The count is stored on the review run's
//! record as `work_commits`. The review prompt and the landing caller check (`landing_caller`) read that field and
//! never count again, so a later landing of the inherited commits does not change the count.
//!
//! The review start sha is the task branch's full head sha at the same moment, stored as `review_start_sha`. A landing
//! compares the branch head against it and refuses a head that moved after the review started — a new commit, an
//! amend, or a rebase — until a new review round covers the new head. A wake or retry of a review keeps that review's
//! own start (`continued_review`), so a review queued for a moved head stays on that head.

use std::path::Path;

use anyhow::Context as _;
use charliebot_store::control_events;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{Store, StoreError, StoreResult};

use crate::{git, review_text, work_branch};

/// The stable record id of a work run's first review attempt. Every later review run of that work run reads its count
/// from this record.
pub(crate) fn first_review_run_id(session_id: &str, work_run_id: &str) -> String {
  control_events::stable_run_id(session_id, &format!("review:{work_run_id}:1"))
}

/// What a review run records when it continues a review (a trigger or message wake) or retries one (a failover
/// or manual retry): the first attempt's commit count and the continued review's own start sha.
pub(crate) struct ContinuedReview {
  pub work_commits: Option<u64>,
  pub review_start_sha: Option<String>,
}

/// The count and the review start sha a review run records when it continues `continued` (a trigger or message wake)
/// or retries it (a failover or manual retry). The count goes through `work_commits_for_review` with the first attempt
/// loaded, so the branch is never counted again: it may have changed during the review. The start is `continued`'s
/// own, because the conversation that the run resumes and the head it reads belong to that review: a review that the
/// server queued for a moved head continues and retries at that head. A missing first attempt or work record is an
/// error; a missing count or sha gives `None`, which the landing refuses.
pub(crate) async fn continued_review(
  store: &Store,
  session_id: &str,
  continued: &RunRecord,
) -> StoreResult<ContinuedReview> {
  let work_run_id = continued
    .review_of_run_id
    .as_deref()
    .ok_or_else(|| StoreError::invalid(format!("review run {} names no work run", continued.id)))?;
  let first_review_id = first_review_run_id(session_id, work_run_id);
  let first_review = store.read_run_sync(session_id, &first_review_id)?.ok_or_else(|| {
    StoreError::invalid(format!(
      "review of work run {work_run_id} has no first attempt {first_review_id}"
    ))
  })?;
  let work_run = store.read_run_sync(session_id, work_run_id)?.ok_or_else(|| {
    StoreError::invalid(format!("review of work run {work_run_id} has no work run record"))
  })?;
  Ok(ContinuedReview {
    work_commits: work_commits_for_review(&work_run, Some(&first_review)).await.map_err(
      |error| {
        StoreError::new(format!(
          "reading the first review count of work run {work_run_id}: {error:#}"
        ))
      },
    )?,
    review_start_sha: continued.review_start_sha.clone(),
  })
}

/// The commits the work run's branch adds over its base, counted once for its first review attempt. Later review
/// attempts keep that recorded count, even if an earlier reviewer changed the branch. A work run with no repository has
/// no branch to count, so it gets `None`.
pub(crate) async fn work_commits_for_review(
  work_run: &RunRecord,
  first_review: Option<&RunRecord>,
) -> anyhow::Result<Option<u64>> {
  if let Some(first_review) = first_review {
    return Ok(first_review.work_commits);
  }
  let Some(repo_path) = work_run.repo_path.as_deref().filter(|value| !value.is_empty()) else {
    return Ok(None);
  };
  let branch = work_run
    .branch_name
    .as_deref()
    .filter(|value| !value.is_empty())
    .with_context(|| format!("work run {} names a repository but no branch", work_run.id))?;
  let base = work_run
    .base_branch
    .as_deref()
    .filter(|value| !value.is_empty())
    .with_context(|| format!("work run {} names a repository but no base branch", work_run.id))?;
  let target = review_text::review_landing_target(base);
  let count = work_branch::delivered_commit_count(Path::new(repo_path), branch, &target).await?;
  u64::try_from(count)
    .map(Some)
    .with_context(|| format!("git counted {count} delivered commits of work run {}", work_run.id))
}

/// The sha a review run records as its review start: the task branch's head when the work run's first review
/// starts. A later attempt that the server spawns without a moved head copies the first attempt's record
/// (`first_review`), so a branch that changed during the review keeps the start the first attempt saw. A continuation
/// or retry takes the start of the review it continues (`continued_review`) instead. A work run with no repository has
/// no branch head, so it gets `None`.
pub(crate) async fn review_start_sha_for_review(
  work_run: &RunRecord,
  first_review: Option<&RunRecord>,
) -> anyhow::Result<Option<String>> {
  if let Some(first_review) = first_review {
    return Ok(first_review.review_start_sha.clone());
  }
  let Some(repo_path) = work_run.repo_path.as_deref().filter(|value| !value.is_empty()) else {
    return Ok(None);
  };
  let branch = work_run
    .branch_name
    .as_deref()
    .filter(|value| !value.is_empty())
    .with_context(|| format!("work run {} names a repository but no branch", work_run.id))?;
  git::git_rev_parse(Path::new(repo_path), branch)
    .await
    .with_context(|| format!("reading the head of branch {branch} of work run {}", work_run.id))
    .map(Some)
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::process::Command;

  use serde_json::json;

  use super::*;

  fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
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

  fn commit(dir: &Path, file: &str) {
    std::fs::write(dir.join(file), format!("{file}\n")).expect("the file is written");
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", file]);
  }

  /// A repository whose origin is a bare repository, with `main` pushed and `task` branched from it.
  fn repo_with_task_branch(root: &Path) -> std::path::PathBuf {
    let origin = root.join("origin.git");
    std::fs::create_dir(&origin).expect("the origin directory is created");
    git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);
    let repo = root.join("repo");
    std::fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "base.txt");
    git(&repo, &["remote", "add", "origin", origin.to_str().expect("the path is UTF-8")]);
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["branch", "task", "origin/main"]);
    repo
  }

  fn work_run(repo: &Path) -> RunRecord {
    work_run_on(repo, "task")
  }

  fn work_run_on(repo: &Path, branch: &str) -> RunRecord {
    serde_json::from_value(json!({
      "id": "work-run",
      "session_id": "task-session",
      "kind": "work",
      "repo_path": repo.display().to_string(),
      "base_branch": "main",
      "branch_name": branch,
      "worktree_path": repo.display().to_string(),
    }))
    .expect("the work run record parses")
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_continuation_that_adds_no_commit_counts_the_inherited_commit_until_main_holds_it() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task_branch(root.path());
    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, "inherited.txt");
    let inherited = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["push", "-q", "origin", "task:charliebot/task-parent"]);
    git(&repo, &["fetch", "-q", "origin"]);
    git(&repo, &["branch", "charliebot/task-continuation", "origin/charliebot/task-parent"]);
    let run = work_run_on(&repo, "charliebot/task-continuation");
    assert_eq!(
      work_commits_for_review(&run, None).await.expect("the count runs"),
      Some(1),
      "the inherited commit is not on main, so the review may land it"
    );

    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["cherry-pick", &inherited]);
    git(&repo, &["push", "-q", "origin", "main"]);

    assert_eq!(
      work_commits_for_review(&run, None).await.expect("the count runs"),
      Some(0),
      "main holds the inherited commit as a patch-equivalent, so nothing is unlanded"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_branch_that_adds_no_commit_counts_zero_and_a_base_that_moved_on_does_not_change_it() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task_branch(root.path());
    let run = work_run(&repo);
    assert_eq!(work_commits_for_review(&run, None).await.expect("the count runs"), Some(0));

    git(&repo, &["checkout", "-q", "main"]);
    commit(&repo, "moved.txt");
    git(&repo, &["push", "-q", "origin", "main"]);

    assert_eq!(work_commits_for_review(&run, None).await.expect("the count runs"), Some(0));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_branch_with_one_commit_counts_one_and_a_base_that_moved_on_does_not_change_it() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task_branch(root.path());
    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, "feature.txt");
    let run = work_run(&repo);
    assert_eq!(work_commits_for_review(&run, None).await.expect("the count runs"), Some(1));

    git(&repo, &["checkout", "-q", "main"]);
    commit(&repo, "moved.txt");
    git(&repo, &["push", "-q", "origin", "main"]);

    assert_eq!(work_commits_for_review(&run, None).await.expect("the count runs"), Some(1));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_base_that_fast_forwards_to_the_branch_commit_does_not_change_its_count() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task_branch(root.path());
    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, "feature.txt");
    let run = work_run(&repo);
    assert_eq!(work_commits_for_review(&run, None).await.expect("the count runs"), Some(1));

    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["merge", "-q", "--ff-only", "task"]);
    git(&repo, &["push", "-q", "origin", "main"]);

    assert_eq!(work_commits_for_review(&run, None).await.expect("the count runs"), Some(1));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_review_retry_keeps_the_first_count_when_the_branch_changes() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task_branch(root.path());
    let run = work_run(&repo);
    let first_review: RunRecord = serde_json::from_value(json!({
      "id": "review-attempt-1",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": repo.display().to_string(),
      "work_commits": 0,
    }))
    .expect("the first review record parses");

    assert_eq!(
      work_commits_for_review(&run, Some(&first_review)).await.expect("the stored count reads"),
      Some(0)
    );

    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, "review-change.txt");

    assert_eq!(work_commits_for_review(&run, None).await.expect("a fresh count reads"), Some(1));
    assert_eq!(
      work_commits_for_review(&run, Some(&first_review)).await.expect("the stored count reads"),
      Some(0)
    );
  }

  /// The sha a review records is the branch head at the read. A later spawned attempt copies the first attempt's
  /// record — its repository need not even resolve, so the branch is never read again — a branch that moved during the
  /// review keeps the recorded start, and a new review round reads the head the branch holds now.
  #[tokio::test]
  #[ignore = "integration"]
  async fn the_review_start_sha_is_the_branch_head_and_later_spawned_attempts_keep_the_first() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task_branch(root.path());
    let run = work_run(&repo);
    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, "feature.txt");
    let start = git(&repo, &["rev-parse", "HEAD"]);

    assert_eq!(
      review_start_sha_for_review(&run, None).await.expect("the start reads").as_deref(),
      Some(start.as_str())
    );

    let first_review: RunRecord = serde_json::from_value(json!({
      "id": "review-attempt-1",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/nonexistent/repo",
      "review_start_sha": start.as_str(),
    }))
    .expect("the first review record parses");
    assert_eq!(
      review_start_sha_for_review(&run, Some(&first_review))
        .await
        .expect("the stored start reads")
        .as_deref(),
      Some(start.as_str()),
      "the attempt copies the first record's start"
    );

    commit(&repo, "moved.txt");
    let moved = git(&repo, &["rev-parse", "HEAD"]);
    assert_ne!(moved, start);
    assert_eq!(
      review_start_sha_for_review(&run, Some(&first_review))
        .await
        .expect("the stored start reads")
        .as_deref(),
      Some(start.as_str()),
      "a branch that moved during the review keeps the recorded start"
    );
    assert_eq!(
      review_start_sha_for_review(&run, None).await.expect("a fresh read runs").as_deref(),
      Some(moved.as_str()),
      "a new review round records the head the branch holds now"
    );
  }

  #[tokio::test]
  async fn a_work_run_without_a_repository_records_no_review_start() {
    let run: RunRecord = serde_json::from_value(json!({
      "id": "work-run",
      "session_id": "task-session",
      "kind": "work",
    }))
    .expect("the work run record parses");
    assert_eq!(review_start_sha_for_review(&run, None).await.expect("the start reads"), None);
  }
}
