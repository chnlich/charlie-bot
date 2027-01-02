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

/// The `--help` section of `delegate --when`.
pub(super) const WHEN_HELP_TEXT: &str = "\
Start later (--when <CMD>):

  Runs every check above now and checks quota at the start, then starts CMD detached, watched as
  `session trigger --cmd` does, up to seven days.
  CMD exits 0: the task starts as this session's child without a wake, and the session gets a message that names it.
  The request id is the one a plain delegate call uses, so one task text starts once: when an open or completed child
  already holds it, nothing starts and the message names that child; a child that ended otherwise wakes the session.
  A second run takes its own --request-id. Registration is refused when such a child exists already.
  Any other end (another exit, the time limit, a refused start): no task, and the session wakes with the reason.
  Withdraw it with `charliebot session trigger cancel <trigger_id>` before CMD ends.
  Refused with --bound-task and --force-push-branch, and from any run but a manager's.";

/// Register a `delegate --when` trigger from the serialized request.
pub(super) fn register_when(
  session_id: &str,
  cmd: &str,
  request: &crate::commands::delegate_request::SpawnRequest<'_>,
) -> Result<(), CliExit> {
  let body = serde_json::to_value(request).map_err(|error| CliExit::error(error.to_string()))?;
  crate::commands::session_trigger::register_when(session_id, cmd, body)
}
