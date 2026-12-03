//! The commits a work run delivered: counted once when its review run starts, and read back by `charliebot land`.
//!
//! The count is the commits the task branch adds after its reflog's creation point. A base that moves forward after
//! the branch was created does not change that start point, even when it advances to include a branch commit. The count
//! is stored on the review run's record as `work_commits`. The review prompt and the landing refusal read that field
//! and never count again.

use std::path::Path;

use anyhow::Context as _;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::credentials::load_credentials;
use charliebot_core::run_kind::RunKind;
use charliebot_core::run_token;
use charliebot_store::control_events;
use charliebot_store::layout;
use charliebot_store::run_records::{self, RunRecord};
use charliebot_store::{Store, StoreError, StoreResult};

use crate::git;

/// The stable record id of a work run's first review attempt. Every later review run of that work run reads its count
/// from this record.
pub(crate) fn first_review_run_id(session_id: &str, work_run_id: &str) -> String {
  control_events::stable_run_id(session_id, &format!("review:{work_run_id}:1"))
}

/// The count a review run records when it continues a review (a trigger or message wake) or retries one (a failover
/// or manual retry). It goes through `work_commits_for_review` with the first attempt loaded, so the copy logic stays
/// in one function and the branch is never counted again: the branch may have changed during the review. A missing
/// first attempt or work record is an error; a missing count gives `None`, which the landing refuses.
pub(crate) async fn continued_review_commits(
  store: &Store,
  session_id: &str,
  work_run_id: &str,
) -> StoreResult<Option<u64>> {
  let first_review_id = first_review_run_id(session_id, work_run_id);
  let first_review = store.read_run_sync(session_id, &first_review_id)?.ok_or_else(|| {
    StoreError::invalid(format!("review of work run {work_run_id} has no first attempt {first_review_id}"))
  })?;
  let work_run = store
    .read_run_sync(session_id, work_run_id)?
    .ok_or_else(|| StoreError::invalid(format!("review of work run {work_run_id} has no work run record")))?;
  work_commits_for_review(&work_run, Some(&first_review))
    .await
    .map_err(|error| StoreError::new(format!("reading the first review count of work run {work_run_id}: {error:#}")))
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
  let creation = git::git_branch_creation_point(Path::new(repo_path), branch)
    .await
    .with_context(|| format!("reading the creation point of work run {} on base {base}", work_run.id))?;
  let range = format!("{creation}..{branch}");
  let count = git::git_rev_list_count_checked(Path::new(repo_path), &range).await?;
  u64::try_from(count).map(Some).with_context(|| format!("git counted {count} commits in {range}"))
}

/// The refusal for a `charliebot land` call that a review run of a repo task makes when its work delivered no commit,
/// or when its record holds no count. `None` lets the call through, and every other caller passes unchanged.
pub(crate) fn landing_refusal(caller: &RunRecord) -> Option<String> {
  if caller.kind != RunKind::Review || caller.repo_path.as_deref().is_none_or(str::is_empty) {
    return None;
  }
  let work = caller.review_of_run_id.as_deref().unwrap_or_default();
  match caller.work_commits {
    Some(count) if count > 0 => None,
    Some(_) => Some(format!(
      "review run {} refuses to land: work run {work} delivered no commit, so this review only verifies its report \
       and does not land. The delegator should resolve the blocker the report names and re-dispatch the task.",
      caller.id
    )),
    None => Some(format!(
      "review run {} refuses to land: its record holds no commit count for work run {work}, so the work side's \
       delivery cannot be verified. The delegator should re-dispatch the task.",
      caller.id
    )),
  }
}

/// Refuse a `charliebot land` call made by a review run whose work run delivered no commit. The caller is the run that
/// the token in `CHARLIEBOT_RUN_TOKEN` names; a call with no token is not an agent run and passes.
pub(crate) fn refuse_verify_only_caller(
  home: &Path,
  task_session_id: &str,
  caller_run_token: Option<&str>,
) -> anyhow::Result<()> {
  let Some(token) = caller_run_token else {
    return Ok(());
  };
  let key = load_credentials(home)?.require_access_key()?;
  let claims = run_token::verify_run_token(token, &key)
    .map_err(|error| anyhow::anyhow!("the run token of the landing call does not verify: {error}"))?;
  anyhow::ensure!(
    claims.session_id == task_session_id,
    "the run token names session {} but the landing call lands task {task_session_id}",
    claims.session_id
  );
  let session_dir = sessions_dir_in(home).join(task_session_id);
  let path = layout::runs_dir(&session_dir).join(&claims.run_id).join(run_records::RUN_METADATA_NAME);
  let caller = run_records::read_run_record_file(&path)
    .map_err(|error| anyhow::anyhow!("reading the caller run record {}: {error}", path.display()))?;
  match landing_refusal(&caller) {
    Some(refusal) => anyhow::bail!("{refusal}"),
    None => Ok(()),
  }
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
      .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test", "-c", "commit.gpgsign=false"])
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
    serde_json::from_value(json!({
      "id": "work-run",
      "session_id": "task-session",
      "kind": "work",
      "repo_path": repo.display().to_string(),
      "base_branch": "main",
      "branch_name": "task",
      "worktree_path": repo.display().to_string(),
    }))
    .expect("the work run record parses")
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

    assert_eq!(work_commits_for_review(&run, Some(&first_review)).await.expect("the stored count reads"), Some(0));

    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, "review-change.txt");

    assert_eq!(work_commits_for_review(&run, None).await.expect("a fresh count reads"), Some(1));
    assert_eq!(work_commits_for_review(&run, Some(&first_review)).await.expect("the stored count reads"), Some(0));
  }

  #[test]
  fn a_run_without_a_repository_has_no_count_and_no_refusal() {
    let run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
    }))
    .expect("the review run record parses");
    assert_eq!(landing_refusal(&run), None);
  }

  #[test]
  fn a_review_run_refuses_on_a_zero_count_and_on_a_missing_count_and_passes_on_a_commit() {
    let mut run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/repo",
      "work_commits": 0,
    }))
    .expect("the review run record parses");
    assert!(landing_refusal(&run).is_some_and(|refusal| refusal.contains("work-run")));
    run.work_commits = None;
    assert!(landing_refusal(&run).is_some());
    run.work_commits = Some(2);
    assert_eq!(landing_refusal(&run), None);
  }
}
