//! The force-push grant of a task: the one remote branch that its work runs may force-push under a lease on the tip the
//! branch held when the run started.
//!
//! The manager's dispatch writes the grant to `TaskSpec::force_push_branch`. Each work run of a granted task records
//! the branch's remote tip on its run record before its worker starts (`record_start_tip`). The push guard admits the
//! granted push only while the remote still holds that tip (`push_guard::grant_refusal`), and the worker prompt names
//! the push (`prompt_clause`). The grant lifts the push check for that branch and nothing else.
//!
//! No grant covers the default branch of a repository that `github.direct_land_repos` does not list: dispatch refuses it
//! (`default_branch_dispatch_refusal`), and the push guard refuses the push of a grant stored earlier.

use std::path::Path;

use anyhow::{Context, anyhow, bail};
use charliebot_core::RepoRoot;
use charliebot_core::git::{REMOTE_NAME, heads_ref, ref_name_is_valid};
use charliebot_core::run_kind::RunKind;
use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::{RunRecord, Store};
use serde_json::{Map, json};

use crate::direct_landing;
use crate::git::{git_stdout, is_full_sha, subprocess_git_remote_attempt_timeout};
use crate::push_guard::task_type_allows_branch_push;
use crate::spawner_prompt::{self, Tokens};

/// The all-zero object name that git reports for a branch the remote does not hold.
pub const ABSENT_TIP: &str = "0000000000000000000000000000000000000000";

/// The section that holds the grant clause of the worker prompt (`FORCE_PUSH_GRANT_SECTION`).
pub const FORCE_PUSH_GRANT_SECTION: &str = "workflow_force_push_grant";

/// The refusal of a dispatch whose spec carries a grant where the grant could have no effect, or `None` when the spec
/// may carry it. A grant needs a task that has a push step, a repo to push from, and a round on this host, where the
/// push guard runs; its branch must be a valid branch name.
pub fn dispatch_refusal(spec: &TaskSpec) -> anyhow::Result<Option<String>> {
  let Some(branch) = spec.force_push_branch.as_deref() else {
    return Ok(None);
  };
  if !task_type_allows_branch_push(spec.task_type) {
    let name = spec.task_type.map_or("", |task_type| task_type.as_str());
    return Ok(Some(format!(
      "--force-push-branch: a {name} task has no push step, so the grant would have no effect"
    )));
  }
  if spec.repo_path.is_none() {
    return Ok(Some(
      "--force-push-branch: a task with no repo pushes nothing, so the grant would have no effect"
        .into(),
    ));
  }
  if spec.improve_host.is_some() {
    return Ok(Some(
      "--force-push-branch: the push guard runs only on this host, so a task that runs through an improve host cannot \
       take the grant"
        .into(),
    ));
  }
  if !ref_name_is_valid(&heads_ref(branch)).context("checking the branch name with git")? {
    return Ok(Some(format!("--force-push-branch: {branch} is not a valid branch name")));
  }
  Ok(None)
}

/// The refusal of a dispatch whose grant names a branch that `direct_landing::default_branch_refusal` refuses, or
/// `None`. `granted` is `github.direct_land_repos`.
pub async fn default_branch_dispatch_refusal(
  granted: Option<&[String]>,
  spec: &TaskSpec,
) -> Result<Option<String>, String> {
  let (Some(branch), Some(repo)) = (spec.force_push_branch.as_deref(), spec.repo_path.as_deref())
  else {
    return Ok(None);
  };
  let refusal = direct_landing::default_branch_refusal(granted, Path::new(repo), branch).await?;
  Ok(refusal.map(|detail| format!("--force-push-branch: {detail}")))
}

/// Records, on a work run of a granted task, the tip that the granted remote branch holds now, before the run's worker
/// starts. A run keeps the tip of its first record, so a later launch of the same run leaves it. A task without a grant
/// and a run that is not a work run record nothing.
pub async fn record_start_tip(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> anyhow::Result<()> {
  let Some(task) = meta.task.as_ref() else {
    return Ok(());
  };
  let Some(branch) = task.force_push_branch.as_deref() else {
    return Ok(());
  };
  if run.kind != RunKind::Work || run.force_push_start_sha.is_some() {
    return Ok(());
  }
  let repo =
    task.repo_path.as_deref().ok_or_else(|| anyhow!("granted task {} names no repo", meta.id))?;
  let tip = remote_tip(Path::new(repo), branch).await?;
  let fields = Map::from_iter([(
    charliebot_store::metadata::OBSERVATION_FORCE_PUSH_START_SHA.to_string(),
    json!(tip),
  )]);
  store.record_observation(&meta.id, &run.id, fields).await?;
  Ok(())
}

/// The full sha that origin holds for `refs/heads/<branch>`, or `ABSENT_TIP` when origin lacks that branch.
async fn remote_tip(repo: &Path, branch: &str) -> anyhow::Result<String> {
  let reference = heads_ref(branch);
  let args = ["ls-remote", REMOTE_NAME, reference.as_str()];
  let (ok, out, err) =
    git_stdout(repo, &args, subprocess_git_remote_attempt_timeout(), "git ls-remote").await;
  if !ok {
    bail!("reading {reference} on {REMOTE_NAME} failed: {err}");
  }
  for line in out.lines() {
    if let Some((sha, listed)) = line.split_once('\t')
      && listed.trim() == reference
    {
      if !is_full_sha(sha) {
        bail!("git ls-remote named {sha:?} for {reference}, which is not a full sha");
      }
      return Ok(sha.to_string());
    }
  }
  Ok(ABSENT_TIP.to_string())
}

/// The grant clause for `task` from the worker prompt at `worker_path`, or `None` when the task holds no grant. The
/// clause names the one force push the grant allows, so the prompt does not contradict the grant.
pub fn prompt_clause(
  repo: &RepoRoot,
  worker_path: &str,
  task: Option<&TaskSpec>,
) -> anyhow::Result<Option<String>> {
  let Some(branch) = task.and_then(|task| task.force_push_branch.as_deref()) else {
    return Ok(None);
  };
  let sections = spawner_prompt::load_marker_sections(
    repo,
    worker_path,
    &[FORCE_PUSH_GRANT_SECTION],
    spawner_prompt::WORKER_PROMPT_EXTRACTION,
  )?;
  let tokens: Tokens = vec![("{{ref}}", heads_ref(branch))];
  Ok(Some(
    spawner_prompt::substitute_tokens(&sections[FORCE_PUSH_GRANT_SECTION], &tokens)
      .trim()
      .to_string(),
  ))
}
