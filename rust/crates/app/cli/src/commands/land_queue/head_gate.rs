//! The CLI's pre-queue gate for a pull request merge.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::land::{self, PrHeadGate};
use charliebot_tasks::land_queue::{self, Cadence, QueueOrder};
use tokio::runtime::Runtime;

/// Waits for the checks of `head` with no queue entry, then returns the order the merge queues at. A repair goes to the
/// front; any other head queues at its CI pass time. A refusal or unsettled check ends the call before an entry exists.
pub(super) fn queue_order(
  runtime: &Runtime,
  worktree: &Path,
  repo: &str,
  pr: u64,
  base: &str,
  head: &str,
  limit_secs: i64,
) -> Result<QueueOrder, CliExit> {
  let gate = runtime
    .block_on(land::pr_head_gate(worktree, repo, base, head, Cadence::from_env(), limit_secs))
    .map_err(|error| CliExit::error(format!("reading PR {pr} failed: {error:#}")))?;
  let repairs = match gate {
    PrHeadGate::NotHeld => {
      return land_queue::order_now()
        .map_err(|error| CliExit::error(format!("reading PR {pr} failed: {error:#}")));
    }
    PrHeadGate::Clear { repairs } => repairs,
    PrHeadGate::Refused { new } => {
      let failures: Vec<String> = new
        .iter()
        .map(|failure| {
          let detail = failure
            .test
            .as_deref()
            .map(|test| format!(" ({test})"))
            .or_else(|| failure.step.as_deref().map(|step| format!(" (step: {step})")))
            .unwrap_or_default();
          format!("{}{detail} {}", failure.check, failure.url.as_deref().unwrap_or("(no run link)"))
        })
        .collect();
      return Err(CliExit::error(format!(
        "PR {pr} is not merged: its head fails checks that main does not: {}. Repair each failure, or rerun the failed \
         job if it looks unrelated, then merge again; nothing was merged",
        failures.join("; ")
      )));
    }
    PrHeadGate::Unsettled { named } => {
      return Err(CliExit::error(format!("PR {pr} is not merged: {named}; nothing was merged")));
    }
  };
  runtime
    .block_on(async {
      if repairs {
        Ok(land_queue::order_at_front())
      } else {
        land_queue::check_passed_ms(worktree, repo, head).await.map(QueueOrder::Timed)
      }
    })
    .map_err(|error| CliExit::error(format!("reading PR {pr} failed: {error:#}")))
}
