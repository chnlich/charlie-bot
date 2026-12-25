//! The landing base of a work run that starts from a task branch: the base of the task that owns the branch.
//!
//! A task branch is only a start point. Its owner is the task whose work run carries the branch name. The owner is
//! searched among the child sessions of the continuation's dispatcher, and only the runs whose id starts with the
//! branch's tag are read: the branch name carries the first eight characters of the owner's run id. The owner's task
//! spec names the base it lands on. When that base is a task branch, the owner is itself a continuation, and the chain
//! continues under the owner's dispatcher.

use std::fmt::{Display, Formatter};
use std::path::Path;

use anyhow::Context;
use charliebot_core::git::{remote_ref, strip_remote_ref};
use charliebot_store::Store;
use charliebot_store::metadata::SessionMetadata;

use super::TASK_BRANCH_PREFIX;
use crate::git;

/// A task branch whose landing base the records do not give. Any other error of [`landing_base`] says that a read
/// failed.
#[derive(Debug)]
pub(crate) struct LandingBaseRefusal(String);

impl Display for LandingBaseRefusal {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for LandingBaseRefusal {}

/// The landing base of a work run that starts from `base` and was dispatched by the session `dispatcher`. A base that
/// is not a task branch is its own landing base. A task branch lands on its owner's base, and when no owner record is
/// found the run is refused, naming the missing base and how to give it.
pub(crate) async fn landing_base(
  store: &Store,
  repo_path: &Path,
  dispatcher: Option<&str>,
  base: &str,
) -> anyhow::Result<String> {
  let mut start = base.to_string();
  let mut dispatcher = dispatcher.map(str::to_string);
  let mut chain: Vec<String> = Vec::new();
  loop {
    let branch = strip_remote_ref(&start).unwrap_or(&start).to_string();
    if !branch.starts_with(TASK_BRANCH_PREFIX) {
      return Ok(start);
    }
    if chain.contains(&branch) {
      let refusal = format!("task branch {branch} owns itself through {}", chain.join(" -> "));
      return Err(LandingBaseRefusal(refusal).into());
    }
    let Some((owner_id, owner)) = find_owner(store, dispatcher.as_deref(), &branch).await? else {
      let refusal = format!(
        "the landing base of task branch {branch} is unknown: no work run under dispatcher {} carries it; dispatch \
         this continuation with --base-branch set to the base that {branch} lands on, such as origin/<base>",
        dispatcher.as_deref().unwrap_or("(none)")
      );
      return Err(LandingBaseRefusal(refusal).into());
    };
    let task = owner
      .task
      .as_ref()
      .with_context(|| format!("owner session {owner_id} records no task spec"))?;
    match task.base_branch.as_deref().filter(|base| !base.is_empty()) {
      None => {
        let (default_branch, _) = git::git_remote_default_branch_and_tip(repo_path).await?;
        return Ok(remote_ref(&default_branch));
      }
      Some(next) => {
        chain.push(branch);
        start = next.to_string();
        dispatcher.clone_from(&owner.task_parent_id);
      }
    }
  }
}

/// The child session of `dispatcher` whose work run carries `branch`, with its id and task spec.
async fn find_owner(
  store: &Store,
  dispatcher: Option<&str>,
  branch: &str,
) -> anyhow::Result<Option<(String, SessionMetadata)>> {
  let Some(dispatcher) = dispatcher else {
    return Ok(None);
  };
  let Some((_, tag)) =
    branch.strip_prefix(TASK_BRANCH_PREFIX).and_then(|rest| rest.split_once('-'))
  else {
    return Ok(None);
  };
  for child in store.child_ids(dispatcher)? {
    let runs_root = store.runs_root(&child);
    if !runs_root.is_dir() {
      continue;
    }
    for entry in
      std::fs::read_dir(&runs_root).with_context(|| format!("reading {}", runs_root.display()))?
    {
      let run_id = entry?.file_name().to_string_lossy().into_owned();
      if !run_id.starts_with(tag) {
        continue;
      }
      let owns = store
        .read_run_sync(&child, &run_id)?
        .is_some_and(|run| run.branch_name.as_deref() == Some(branch));
      if owns {
        let meta = store.load_task_meta(&child).await?;
        return Ok(Some((child, meta)));
      }
    }
  }
  Ok(None)
}
