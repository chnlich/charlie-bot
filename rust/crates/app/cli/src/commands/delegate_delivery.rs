//! The CLI's side of `github.direct_land_repos` (`direct_landing`): apply the rule to the spec before the request is
//! sent, and word the dispatch output's delivery line.

use charliebot_core::config::CharlieBotConfig;
use charliebot_store::metadata::{TaskSpec, TaskType as StoreTaskType};
use charliebot_tasks::delivery_mode::{self, Delivery};
use charliebot_tasks::{direct_landing, force_push_grant};
use tokio::runtime::Builder;

use charliebot_cli_common::exit::CliExit;

/// Apply `github.direct_land_repos` to the spec of a repo task; returns the repository it withholds direct landing from.
pub(super) fn apply_direct_landing(
  profile: &CharlieBotConfig,
  task_spec: &mut String,
  task_type: StoreTaskType,
  repo: Option<&str>,
) -> Result<Option<String>, CliExit> {
  Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(error.to_string()))?
    .block_on(direct_landing::apply_at_dispatch(
      profile.github.direct_land_repos.as_deref(),
      task_spec,
      Some(task_type),
      repo,
    ))
    .map_err(CliExit::usage)
}

/// Refuse a force-push grant on the default branch of a repository that `github.direct_land_repos` does not list,
/// before the request is sent.
pub(super) fn check_force_push_grant(
  profile: &CharlieBotConfig,
  repo: Option<&str>,
  branch: Option<&str>,
) -> Result<(), CliExit> {
  let spec = TaskSpec {
    repo_path: repo.map(str::to_string),
    force_push_branch: branch.map(str::to_string),
    ..TaskSpec::default()
  };
  let refusal = Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(error.to_string()))?
    .block_on(force_push_grant::default_branch_dispatch_refusal(
      profile.github.direct_land_repos.as_deref(),
      &spec,
    ))
    .map_err(CliExit::error)?;
  refusal.map_or(Ok(()), |detail| Err(CliExit::usage(detail)))
}

/// The one line that tells the dispatcher which delivery applies to a repo implement task, and why.
pub(super) fn delivery_line(
  profile: &CharlieBotConfig,
  spec: &str,
  base: &str,
  withheld: Option<&str>,
) -> String {
  let published = "the reviewed task branch is published and the base stays unchanged";
  let field = direct_landing::CONFIG_FIELD;
  if let Some(name) = withheld {
    return format!("delivery: {published}, because {name} is not in {field}");
  }
  if delivery_mode::declared(spec) == Ok(Some(Delivery::Branch)) {
    return format!("delivery: {published}, because the spec declares `## Delivery` `- branch`");
  }
  let why = if profile.github.direct_land_repos.is_some() {
    format!("the repository is in {field}")
  } else {
    format!("the spec declares no `## Delivery` `- {}`", delivery_mode::BRANCH)
  };
  format!("delivery: the review run lands on the landing base of {base}, because {why}")
}
