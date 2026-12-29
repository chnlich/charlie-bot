//! A worker that a user message reopened: the test that tells it from a worker that never closed, and the checkout
//! that gives its run the branch the worker had. Its continuation then follows the open worker's rules.

use super::failover::backend_runs_beyond_this_host;
use super::model::*;
use crate::git;
use crate::land::{names_landed_commit, read_landing_record};
use anyhow::{Context, anyhow, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::git::{ancestry_args, heads_ref};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::run_records::{OBSERVATION_WORKTREE_PATH, RunRecord};
use charliebot_store::{NodeFacts, StoreResult};
use serde_json::{Map, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Whether a user message reopened this worker: its task is open again after a close, and every sequence controller
/// lets the worker resume the conversation and branch of its last run. Any other worker answers `false`, so its
/// continuation keeps the rules it had before a reopen.
pub(super) fn reopened_worker(
  features: &FeatureContext,
  meta: &SessionMetadata,
  facts: &NodeFacts,
) -> StoreResult<bool> {
  let task = facts.task()?;
  if task.task_state != "open" || task.close_events.is_empty() {
    return Ok(false);
  }
  if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead)) {
    return Ok(false);
  }
  let created = created_request_id(features, &meta.id)?;
  Ok(
    features
      .hooks
      .sequence_controllers()
      .all(|controller| controller.resumes_reopened_worker(created.as_deref())),
  )
}

/// The request id that created the session, read from its creation fact.
fn created_request_id(features: &FeatureContext, session_id: &str) -> StoreResult<Option<String>> {
  let events = features.store.load_all_facts(session_id)?;
  let created = events.iter().find(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_CREATED)
  });
  Ok(
    created
      .and_then(|event| event.get(event_types::REQUEST_ID))
      .and_then(CompactValue::as_str)
      .map(str::to_string),
  )
}

/// The checkout a reopened worker's run works in, and the input line that says so when the branch changed.
pub(super) struct ReopenedCheckout {
  pub(super) run: RunRecord,
  /// The input line that names a new branch, or `None` when the run keeps the branch of its last run.
  pub(super) note: Option<String>,
}

impl TaskExecutionAdapter {
  /// The checkout of a reopened worker's run. The worker's last branch keeps its commits: a live branch gets a worktree
  /// again, in its old path when that directory still exists. A branch that is gone or merged gets a new branch from
  /// the base, and the run's input says so. The old branch is never reset or deleted.
  pub(super) async fn reopened_checkout(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<ReopenedCheckout> {
    let task_repo = meta.task.as_ref().and_then(|task| task.repo_path.as_deref());
    let (Some(task_repo), Some(branch)) = (task_repo, run.branch_name.as_deref()) else {
      return Ok(ReopenedCheckout { run: run.clone(), note: None });
    };
    if backend_runs_beyond_this_host(meta) {
      return Ok(ReopenedCheckout { run: run.clone(), note: None });
    }
    let repo_path =
      fs::canonicalize(task_repo).with_context(|| format!("resolving repository {task_repo}"))?;
    if self.branch_is_live(meta, &repo_path, branch).await? {
      let worktree = self.live_branch_worktree(cfg, &repo_path, run, branch).await?;
      let worktree_text = worktree.to_string_lossy().into_owned();
      self
        .features
        .store
        .record_observation(
          &meta.id,
          &run.id,
          Map::from_iter([(OBSERVATION_WORKTREE_PATH.to_string(), json!(worktree_text))]),
        )
        .await?;
      let mut checked_out = run.clone();
      checked_out.worktree_path = Some(worktree_text);
      return Ok(ReopenedCheckout { run: checked_out, note: None });
    }
    let fresh = RunRecord { branch_name: None, worktree_path: None, ..run.clone() };
    let (base, new_branch, worktree, _start_point) =
      self.prepare_worktree(cfg, meta, &fresh, &repo_path).await?;
    let mut checked_out = run.clone();
    checked_out.base_branch = Some(base.clone());
    checked_out.branch_name = Some(new_branch.clone());
    checked_out.worktree_path = Some(worktree.clone());
    Ok(ReopenedCheckout {
      run: checked_out,
      note: Some(branch_gone_note(branch, &new_branch, &base, &worktree)),
    })
  }

  /// Whether the run's branch can still carry the worker's work: the branch exists, and no landing of this task has
  /// merged it. A landing record names the landed commit and not its branch. A record whose commit predates the
  /// branch's creation belongs to an earlier branch of this task, so it does not count against this one.
  async fn branch_is_live(
    &self,
    meta: &SessionMetadata,
    repo_path: &Path,
    branch: &str,
  ) -> anyhow::Result<bool> {
    if !branch_exists(repo_path, branch).await? {
      return Ok(false);
    }
    let Some(record) = read_landing_record(&self.features.store.session_dir(&meta.id))? else {
      return Ok(true);
    };
    if !names_landed_commit(&record) {
      return Ok(true);
    }
    let creation = git::git_branch_creation_point(repo_path, branch).await?;
    is_ancestor_or_same(repo_path, &record.sha, &creation).await
  }

  /// The worktree of a live branch: the run's own worktree when its directory still exists, else a new worktree of
  /// the branch at the path the branch gets by its name. Git refuses a branch that another worktree holds, so no
  /// branch is ever checked out in two worktrees.
  async fn live_branch_worktree(
    &self,
    cfg: &CharlieBotConfig,
    repo_path: &Path,
    run: &RunRecord,
    branch: &str,
  ) -> anyhow::Result<PathBuf> {
    if let Some(path) = run
      .worktree_path
      .as_deref()
      .map(PathBuf::from)
      .filter(|path| path.is_dir() && !git::checkout_is_unfinished(path))
    {
      return path.canonicalize().with_context(|| format!("resolving worktree {}", path.display()));
    }
    let worktree_root = PathBuf::from(&cfg.paths.worktree_dir);
    fs::create_dir_all(&worktree_root)
      .with_context(|| format!("creating worktree root {}", worktree_root.display()))?;
    let path = worktree_root.join(git::git_worktree_dir_name(branch));
    git::git_attach_worktree(repo_path, branch, &path).await?;
    path.canonicalize().with_context(|| format!("resolving worktree {}", path.display()))
  }
}

/// Whether *ancestor* is *descendant* or an ancestor of it. Git answers in exit codes: 0 when it is, 1 when it is not.
async fn is_ancestor_or_same(
  repo_path: &Path,
  ancestor: &str,
  descendant: &str,
) -> anyhow::Result<bool> {
  let proc = git::git_proc_bytes(
    repo_path,
    &ancestry_args(ancestor, descendant),
    git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  )
  .await
  .map_err(|error| {
    anyhow!("git merge-base --is-ancestor {ancestor} {descendant} failed: {}", error.text())
  })?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => bail!(
      "git merge-base --is-ancestor {ancestor} {descendant} exited {code} in {}: {}",
      repo_path.display(),
      git::trimmed(&proc.stderr)
    ),
  }
}

/// Whether the local branch *branch* exists. Git exits 1 for a missing ref, and any other failure is an error, so a git
/// failure never reads as a deleted branch.
pub(super) async fn branch_exists(repo_path: &Path, branch: &str) -> anyhow::Result<bool> {
  let reference = heads_ref(branch);
  let proc = git::git_proc_bytes(
    repo_path,
    &["rev-parse", "--verify", "--quiet", reference.as_str()],
    git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  )
  .await
  .map_err(|error| {
    anyhow!("git rev-parse {reference} failed in {}: {}", repo_path.display(), error.text())
  })?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => bail!(
      "git rev-parse {reference} exited {code} in {}: {}",
      repo_path.display(),
      git::trimmed(&proc.stderr)
    ),
  }
}

/// The input line of a reopened worker whose branch is gone or merged: it names the branch that is kept, the new
/// branch and where it starts, so the worker can tell Chao which branch to use.
pub(super) fn branch_gone_note(previous: &str, branch: &str, base: &str, worktree: &str) -> String {
  format!(
    "[Branch note: the branch `{previous}` of this task is gone, because it was merged or deleted. This run works on a new branch `{branch}` started from `{base}`, in the worktree `{worktree}`, so the commits on `{previous}` are not in it. `{previous}` is kept as it was. Tell Chao this in your first reply, so Chao can say which branch to use.]"
  )
}
