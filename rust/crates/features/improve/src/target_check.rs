//! The check of a reported target: before the loop ends on a round's `### Target` of `met`, one run with a new
//! conversation measures the target itself. It works in a throwaway worktree of the work branch's tip, so nothing it
//! changes reaches the next round or the landing. Its verdict is the check report's own `### Target` section. A verdict
//! the loop does not accept is rewritten to `not met`, so the file alone says whether the target was confirmed.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::str_methods::{self, take_chars};
use charliebot_store::control_events;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::RunOutcomeKind;
use charliebot_tasks::{git, prompts, spawner_prompt, worker_blocker};

use crate::judgment::iteration_blocker;
use crate::launch::{Launcher, Pin, register_iteration_run};
use crate::round::{self, Chain, ChainEnd};

const TARGET_HEADING: &str = "### Target";

/// The check report of one iteration under a loop directory.
pub fn check_report_path(loop_dir: &Path, iteration: i64) -> PathBuf {
  loop_dir.join(format!("iter_{iteration:04}_check.md"))
}

/// The throwaway worktree of one iteration's check.
pub fn check_worktree(worktree_dir: &str, work_branch: &str, iteration: i64) -> PathBuf {
  let name = git::git_worktree_dir_name(work_branch);
  Path::new(worktree_dir).join(format!("{name}-check-{iteration}"))
}

/// The request id of one iteration's check.
pub(crate) fn check_request_id(loop_id: i64, iteration: i64) -> String {
  format!("improve:{loop_id}:check:{iteration}")
}

/// The line number of the first entry of the report's `### Target` section, when that entry is `- met`.
fn met_entry(lines: &[&str]) -> Option<usize> {
  let heading = lines.iter().position(|line| line.trim() == TARGET_HEADING)?;
  let (index, entry) =
    lines.iter().enumerate().skip(heading + 1).find(|(_, line)| !line.trim().is_empty())?;
  let rest = entry.trim().strip_prefix("- ")?.trim().strip_prefix("met")?;
  rest.chars().next().is_none_or(|next| !str_methods::is_word_char(next)).then_some(index)
}

fn read_report(path: &Path) -> Option<String> {
  match std::fs::read_to_string(path) {
    Ok(text) => Some(text),
    Err(error) => {
      if error.kind() != ErrorKind::NotFound {
        tracing::warn!(path = %path.display(), %error, "unreadable target report");
      }
      None
    }
  }
}

/// Whether the report at `path` says that the target is met. A report that does not exist says nothing.
pub fn reports_met(path: &Path) -> anyhow::Result<bool> {
  let Some(text) = read_report(path) else {
    return Ok(false);
  };
  Ok(met_entry(&text.lines().collect::<Vec<_>>()).is_some())
}

/// `summary` followed by the iteration's check report, when a check wrote one.
pub(crate) fn with_check_report(
  summary: &str,
  loop_dir: &Path,
  iteration: i64,
) -> anyhow::Result<String> {
  let path = check_report_path(loop_dir, iteration);
  let Some(text) = read_report(&path) else {
    return Ok(summary.to_string());
  };
  Ok(format!("{summary}\n\nTarget check of iteration {iteration}:\n{}", take_chars(&text, 500)))
}

/// Rewrites a `met` verdict that the loop does not accept.
fn refuse_verdict(path: &Path, reason: &str) -> anyhow::Result<()> {
  let Some(text) = read_report(path) else {
    return Ok(());
  };
  let mut lines: Vec<&str> = text.lines().collect();
  let Some(entry) = met_entry(&lines) else { return Ok(()) };
  let refused = format!("- not met: the loop refused this check's `met`, because {reason}");
  lines[entry] = &refused;
  std::fs::write(path, lines.join("\n") + "\n").with_context(|| format!("write {}", path.display()))
}

/// How one check ended.
pub(crate) enum CheckEnd {
  Confirmed(PathBuf),
  NotConfirmed,
  DeclaredStop(String),
  /// The check's backend has no quota left under the loop's rules: the loop is blocked.
  Blocked(String),
  StoppedAgain,
  Withheld {
    run_id: String,
    reason: String,
  },
}

/// The check of one iteration: what it reads and where it runs.
pub(crate) struct Check<'a> {
  pub iteration: i64,
  pub goal: &'a str,
  pub loop_dir: &'a Path,
  pub repo_root: &'a RepoRoot,
  /// The loop's backend id.
  pub backend_id: &'a str,
  pub repo_path: &'a str,
  pub base_branch: &'a str,
  pub work_branch: &'a str,
}

fn check_prompt(check: &Check<'_>, session_name: &str, worktree: &str) -> anyhow::Result<String> {
  let sections = spawner_prompt::load_marker_sections(
    check.repo_root,
    spawner_prompt::WORKER_PROMPT_PATH,
    &[spawner_prompt::TARGET_CHECK_SECTION],
    spawner_prompt::WORKER_PROMPT_EXTRACTION,
  )?;
  let tokens = vec![
    ("{{loop_dir}}", check.loop_dir.to_string_lossy().into_owned()),
    ("{{iteration_number_padded}}", format!("{:04}", check.iteration)),
    ("{{iteration_number}}", check.iteration.to_string()),
  ];
  let section =
    spawner_prompt::substitute_tokens(&sections[spawner_prompt::TARGET_CHECK_SECTION], &tokens);
  Ok(format!(
    "{}\n\n{}\n\nWorktree: {worktree}\n\n{section}",
    prompts::render_session_info(check.repo_root, session_name)?,
    prompts::render_task_body(check.repo_root, check.goal)?,
  ))
}

/// Runs, or follows, the check of one iteration and judges its verdict.
pub(crate) async fn run_check(
  launcher: &Launcher<'_>,
  check: &Check<'_>,
) -> anyhow::Result<CheckEnd> {
  let Launcher { spec, cfg, tree, executor, .. } = *launcher;
  let report = check_report_path(check.loop_dir, check.iteration);
  let worktree = check_worktree(&cfg.paths.worktree_dir, check.work_branch, check.iteration);
  let worktree_text = worktree.to_string_lossy().into_owned();
  let repo = Path::new(check.repo_path);
  let request_id = check_request_id(spec.loop_id, check.iteration);
  let run_id = control_events::stable_run_id(spec.child_id, &request_id);
  let registered = tree.get_run(spec.child_id, &run_id).await?;
  let started = registered.as_ref().is_some_and(|run| run.pid.is_some())
    || tree.terminal_outcome_of(spec.child_id, &run_id).await?.is_some();
  if !started {
    if launcher.stopped()? {
      return Ok(CheckEnd::NotConfirmed);
    }
    git::git_add_detached_worktree(repo, check.work_branch, &worktree).await?;
  }
  let run = match registered {
    Some(run) => run,
    None => {
      let selector = launcher.pool.selector(cfg);
      let context = SelectionContext::new(UtcDateTime::now());
      let Some(member) = selector.select(check.backend_id, &context)?.choice else {
        return Ok(CheckEnd::Blocked(selector.exhausted_message(check.backend_id, &context)?));
      };
      let pin = Pin {
        backend: &member.option.id,
        model: Some(&member.option.model),
        repo_path: check.repo_path,
        base_branch: check.base_branch,
        work_branch: check.work_branch,
        worktree_path: &worktree_text,
      };
      register_iteration_run(launcher, &request_id, check.iteration, Vec::new(), &pin).await?
    }
  };
  let meta = tree.load_meta(spec.child_id).await?.context("the loop's child has no metadata")?;
  let prompt = check_prompt(check, &meta.name, &worktree_text)?;
  let mut outcome = tree.terminal_outcome_of(spec.child_id, &run.id).await?;
  if outcome.is_none() {
    let settlement = executor.launch_and_settle(spec.child_id, &run.id, Some(&prompt)).await?;
    if let Some(reason) = settlement.withheld {
      if launcher.stopped()? {
        return Ok(CheckEnd::NotConfirmed);
      }
      return Ok(CheckEnd::Withheld { run_id: run.id, reason });
    }
    outcome = settlement.outcome;
  }
  let run = tree
    .read_run_sync(spec.child_id, &run.id)?
    .context("the check run disappeared after its launch settled")?;
  let outcome = outcome.context("the check's launch settled with no outcome")?;
  let chain =
    Chain { request_id, position: check.iteration, prompt: &prompt, relaunches_first: true };
  let end = match round::follow(launcher, &chain, run, outcome, true).await? {
    ChainEnd::Judged { run, outcome } => {
      judge(launcher, check, &run.id, &outcome, &report, &worktree).await?
    }
    ChainEnd::StoppedAgain { .. } => CheckEnd::StoppedAgain,
    ChainEnd::Withheld { run_id, reason } => return Ok(CheckEnd::Withheld { run_id, reason }),
    ChainEnd::Exhausted { reason } => CheckEnd::Blocked(reason),
  };
  git::git_remove_detached_worktree(repo, &worktree).await?;
  Ok(end)
}

async fn judge(
  launcher: &Launcher<'_>,
  check: &Check<'_>,
  run_id: &str,
  outcome: &str,
  report: &Path,
  worktree: &Path,
) -> anyhow::Result<CheckEnd> {
  let Launcher { spec, tree, .. } = *launcher;
  if outcome != RunOutcomeKind::Success.as_str() {
    refuse_verdict(report, "its run failed")?;
    let failure = launcher.adapter.take_quota_failure(spec.child_id, run_id);
    let (blocker, _) = iteration_blocker(tree, spec.child_id, run_id, check.iteration, outcome)?;
    if launcher.pool_id.is_some() {
      if let Some(failure) = failure {
        let run = tree.read_run_sync(spec.child_id, run_id)?.context("the check run reads back")?;
        let backend = run.backend.context("an iteration run records its backend")?;
        round::record_failure(launcher, &backend, &failure).await?;
      }
      return Ok(CheckEnd::NotConfirmed);
    }
    return Ok(blocker.map_or(CheckEnd::NotConfirmed, CheckEnd::Blocked));
  }
  if let Some(declared) = worker_blocker::read_report(&tree.run_dir(spec.child_id, run_id))? {
    refuse_verdict(report, "its run declared a blocker")?;
    return Ok(CheckEnd::DeclaredStop(declared));
  }
  if !reports_met(report)? {
    return Ok(CheckEnd::NotConfirmed);
  }
  // A worktree that is gone was judged and removed before a restart, and the report holds that judgment.
  if worktree.exists() {
    let tip = git::git_rev_parse(Path::new(check.repo_path), check.work_branch)
      .await
      .context("the work branch has no tip")?;
    if !git::git_worktree_unchanged(worktree, &tip).await? {
      refuse_verdict(report, "the check left commits or changed files in its worktree")?;
      return Ok(CheckEnd::NotConfirmed);
    }
  }
  Ok(CheckEnd::Confirmed(report.to_path_buf()))
}
