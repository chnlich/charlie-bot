//! The check of a reported target: before the loop ends on a round's `### Target` of `met`, one run with a new
//! conversation measures the target itself. It works in a throwaway worktree of the work branch's tip, so nothing it
//! changes reaches the next round or the landing. Its verdict is the check report's own `### Target` section. A verdict
//! the loop does not accept is rewritten to `not met`, so the file alone says whether the target was confirmed.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::str_methods::take_chars;
use charliebot_store::control_events;
use charliebot_store::run_records::{RunOutcomeKind, RunRecord};
use charliebot_tasks::{git, prompts, spawner_prompt, worker_blocker};

use crate::command::{self, LoopStatus};
use crate::judgment::{first_entry, first_line, iteration_blocker, starts_with_word};
use crate::launch::{Launcher, Pin, register_iteration_run, render_report_section};
use crate::outside_stop::{Followed, stopped_again_reason};
use crate::round::{self, Chain};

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

fn is_target_heading(line: &str) -> bool {
  line == "### Target"
}

/// The line number of the first entry of the report's `### Target` section, when that entry is `- met`.
fn met_entry(text: &str) -> Option<usize> {
  let (index, entry) = first_entry(text, is_target_heading)?;
  starts_with_word(entry, "met").then_some(index)
}

fn read_report(path: &Path) -> Option<String> {
  let unreadable = |error: &std::io::Error| {
    if error.kind() != ErrorKind::NotFound {
      tracing::warn!(path = %path.display(), %error, "unreadable target report");
    }
  };
  std::fs::read_to_string(path).inspect_err(unreadable).ok()
}

/// Whether a round's report says that the target is met. A round words its verdict freely, so the first word of the
/// `### Target` section counts in any case, with or without a list mark or bold. A wrong start costs one check run.
fn round_says_met(text: &str) -> bool {
  first_line(text, is_target_heading).is_some_and(|(_, line)| {
    let verdict = line.trim_start_matches(['-', '*', ' ']).to_ascii_lowercase();
    starts_with_word(&verdict, "met")
  })
}

/// Whether the round's report at `path` asks for a target check. A report that does not exist asks for none.
pub(crate) fn round_reports_met(path: &Path) -> bool {
  read_report(path).is_some_and(|text| round_says_met(&text))
}

/// Whether the check's report at `path` confirms the target, by the strict entry `- met`: this verdict ends the loop. A
/// report that does not exist says nothing.
pub fn reports_met(path: &Path) -> bool {
  read_report(path).is_some_and(|text| met_entry(&text).is_some())
}

/// What the next round reads of the iteration's check after its summary: nothing when no check wrote a report.
pub(crate) fn check_summary(loop_dir: &Path, iteration: i64) -> String {
  read_report(&check_report_path(loop_dir, iteration)).map_or(String::new(), |text| {
    format!("\n\nTarget check of iteration {iteration}:\n{}", take_chars(&text, 500))
  })
}

/// Rewrites a `met` verdict that the loop does not accept.
fn refuse_verdict(path: &Path, reason: &str) -> anyhow::Result<()> {
  let Some(text) = read_report(path) else { return Ok(()) };
  let Some(entry) = met_entry(&text) else { return Ok(()) };
  let refused = format!("- not met: the loop refused this check's `met`, because {reason}");
  let mut lines: Vec<&str> = text.lines().collect();
  lines[entry] = &refused;
  std::fs::write(path, lines.join("\n") + "\n").with_context(|| format!("write {}", path.display()))
}

/// How one check ended.
pub(crate) enum CheckEnd {
  Confirmed(PathBuf),
  NotConfirmed,
  /// The loop ends with this status and reason.
  Blocked {
    status: LoopStatus,
    reason: String,
  },
  Withheld {
    run_id: String,
    reason: String,
  },
}

/// Runs, or follows, the check of the iteration that ran at `round`, and judges its verdict.
pub(crate) async fn run_check(
  launcher: &Launcher<'_>,
  round: &Pin<'_>,
  iteration: i64,
  goal: &str,
  repo_root: &RepoRoot,
) -> anyhow::Result<CheckEnd> {
  let Launcher { spec, cfg, tree, .. } = *launcher;
  let loop_dir = command::loop_dir(cfg, spec.session_id, spec.loop_id);
  let worktree = check_worktree(&cfg.paths.worktree_dir, round.work_branch, iteration);
  let worktree_text = worktree.to_string_lossy().into_owned();
  let pin = Pin { worktree_path: &worktree_text, ..*round };
  let repo = Path::new(pin.repo_path);
  let request_id = check_request_id(spec.loop_id, iteration);
  let run_id = control_events::stable_run_id(spec.child_id, &request_id);
  let run = match tree.get_run(spec.child_id, &run_id).await? {
    Some(run) => {
      // A crash after cleanup can leave a withheld launch queued before the loop records its end.
      if run.pid.is_none()
        && (!worktree.try_exists()? || git::checkout_is_unfinished(&worktree))
        && tree.terminal_outcome_of(spec.child_id, &run_id).await?.is_none()
      {
        git::git_add_detached_worktree(repo, pin.work_branch, &worktree).await?;
      }
      run
    }
    None => {
      let option = match launcher.next_member(&[])? {
        Ok(member) => member.option,
        Err(reason) => return Ok(CheckEnd::Blocked { status: LoopStatus::Failed, reason }),
      };
      git::git_add_detached_worktree(repo, pin.work_branch, &worktree).await?;
      let pin = Pin { backend: &option.id, model: Some(&option.model), ..pin };
      register_iteration_run(launcher, &request_id, iteration, Vec::new(), &pin).await?
    }
  };
  let meta = tree.load_meta(spec.child_id).await?.context("the loop's child has no metadata")?;
  let prompt = format!(
    "{}\n\n{}\n\nWorktree: {worktree_text}\n\n{}",
    prompts::render_session_info(repo_root, &meta.name)?,
    prompts::render_task_body(repo_root, goal)?,
    render_report_section(
      repo_root,
      spawner_prompt::TARGET_CHECK_SECTION,
      &loop_dir.to_string_lossy(),
      iteration
    )?,
  );
  let chain = Chain {
    request_id: &request_id,
    position: iteration,
    pin,
    prompt: &prompt,
    relaunches_first: true,
  };
  let end = match round::follow(launcher, &chain, &run, true).await? {
    None => CheckEnd::NotConfirmed,
    Some(Followed::Judged { run, outcome }) => {
      judge(launcher, &pin, iteration, &run, &outcome, check_report_path(&loop_dir, iteration))
        .await?
    }
    Some(Followed::StoppedAgain { first, again, .. }) => {
      CheckEnd::Blocked { status: LoopStatus::Failed, reason: stopped_again_reason(first, again) }
    }
    Some(Followed::Withheld { run_id, reason }) => CheckEnd::Withheld { run_id, reason },
    Some(Followed::Exhausted { reason }) => {
      CheckEnd::Blocked { status: LoopStatus::Failed, reason }
    }
  };
  git::git_remove_detached_worktree(repo, &worktree).await?;
  Ok(end)
}

/// Judges the check that worked at `pin` by its last run.
async fn judge(
  launcher: &Launcher<'_>,
  pin: &Pin<'_>,
  iteration: i64,
  run: &RunRecord,
  outcome: &str,
  report: PathBuf,
) -> anyhow::Result<CheckEnd> {
  let Launcher { spec, tree, .. } = *launcher;
  if outcome != RunOutcomeKind::Success.as_str() {
    refuse_verdict(&report, "its run failed")?;
    let failure = launcher.adapter.take_quota_failure(spec.child_id, &run.id);
    if launcher.pool_id.is_some() {
      if let Some(failure) = failure {
        let backend = run.backend.as_deref().context("an iteration run records its backend")?;
        round::record_failure(launcher, backend, &failure).await?;
      }
      return Ok(CheckEnd::NotConfirmed);
    }
    // A loop without a pool has no other backend to go on with, so a spent quota ends it.
    let (blocker, _) = iteration_blocker(tree, spec.child_id, &run.id, iteration, outcome)?;
    return Ok(blocker.map_or(CheckEnd::NotConfirmed, |reason| CheckEnd::Blocked {
      status: LoopStatus::Failed,
      reason,
    }));
  }
  if let Some(reason) = worker_blocker::read_report(&tree.run_dir(spec.child_id, &run.id))? {
    refuse_verdict(&report, "its run declared a blocker")?;
    return Ok(CheckEnd::Blocked { status: LoopStatus::Blocked, reason });
  }
  if !reports_met(&report) {
    return Ok(CheckEnd::NotConfirmed);
  }
  // A worktree that is gone was judged and removed before a restart, and the report holds that judgment.
  let worktree = Path::new(pin.worktree_path);
  if worktree.exists() && !git::git_worktree_unchanged(worktree, pin.work_branch).await? {
    refuse_verdict(&report, "the check left commits or changed files in its worktree")?;
    return Ok(CheckEnd::NotConfirmed);
  }
  Ok(CheckEnd::Confirmed(report))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_round_starts_a_check_on_common_forms_of_met() {
    let report = |line: &str| format!("## Iter 1\n### Target\n\n{line}\n");
    for line in ["- met", "- Met", "**Met.**", "- **Met**: 1.8 s", "* met"] {
      assert!(round_says_met(&report(line)), "{line}");
    }
    for line in [
      "- not met",
      "- **Not met",
      "**Not met.**",
      "**Outcome 1 met: ...**",
      "Metrics are below",
      "",
    ] {
      assert!(!round_says_met(&report(line)), "{line}");
    }
    assert!(!round_says_met("## Iter 1\n- met\n"));
    // The check's own verdict stays strict.
    assert_eq!(met_entry(&report("**Met.**")), None);
  }
}
