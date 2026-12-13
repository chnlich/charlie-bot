//! The light-backend probe of a cold read: one prompt, tried on each member of the `backends.calls.probe` target in turn.
//!
//! A read that belongs to a cold read's budget runs every member attempt inside that budget. A cold read that no model
//! answers in time therefore ends at the budget's limit with an error that names the limit, instead of waiting on each
//! member's own timeout.

use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use charliebot_agents::backend_pool;
use charliebot_agents::cli_host::CliHost;
use charliebot_agents::slot_environment;
use charliebot_agents::slot_failure;
use charliebot_agents::{backend_types, one_shot_text};
use charliebot_core::config::CallClass;
use charliebot_services::backend::LaunchArgs;
use charliebot_store::metadata::UtcDateTime;

use crate::cold_read_reread::ReadBudget;
#[path = "cold_read_probe_failure.rs"]
mod cold_read_probe_failure;

/// The bounded timeout for one cold read probe attempt.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// The total time limit of one cold read: every read and reread of its check, with each member attempt inside it.
pub const COLD_READ_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

/// The outcome of one light-backend probe: the failed attempts in order, then the answering backend and its verbatim
/// answer when one answers.
pub struct LightProbe {
  pub attempts: Vec<(String, String)>,
  pub backend_id: Option<String>,
  pub answer: Option<String>,
}

/// `run_probe`: sends `prompt` to each member of the `backends.calls.probe` target in turn, each attempt bounded by
/// `PROBE_TIMEOUT`. A backend that fails is recorded and the next member tried; a quota failure cools that member. Fails
/// when the key is unset.
pub async fn run_probe(host: &CliHost, prompt: &str, system_prompt: &str) -> anyhow::Result<LightProbe> {
  probe_members(host, prompt, system_prompt, None).await
}

/// `run_probe` inside a cold read's budget: each attempt is bounded by the time left in `budget`. When the budget runs
/// out before a member answers, the probe fails with the budget's limit, naming it and each failed attempt.
pub async fn run_probe_within(
  host: &CliHost,
  prompt: &str,
  system_prompt: &str,
  budget: &ReadBudget,
) -> anyhow::Result<LightProbe> {
  probe_members(host, prompt, system_prompt, Some(budget)).await
}

async fn probe_members(
  host: &CliHost,
  prompt: &str,
  system_prompt: &str,
  budget: Option<&ReadBudget>,
) -> anyhow::Result<LightProbe> {
  let target = host.cfg.backends.calls.get(CallClass::Probe);
  if target.is_none() {
    bail!("no probe backend resolvable: backends.calls.probe is unset");
  }
  let mut attempts = Vec::new();
  for choice in backend_pool::one_shot_members(&host.cfg, Arc::clone(&host.pool), CallClass::Probe.key(), target) {
    let choice = choice?;
    let option = choice.option;
    let timeout = match budget {
      Some(budget) => budget_left(budget, &attempts)?.min(PROBE_TIMEOUT),
      None => PROBE_TIMEOUT,
    };
    let selector = host.pool.selector(&host.cfg);
    let env = slot_environment::with_slot_env(&host.base_env.values, &host.registry, &host.cfg, &choice.slot)?;
    let (error_type, outcome) =
      match backend_types::build_backend(Arc::clone(&host.registry), &option, &host.cfg, LaunchArgs::default()) {
        Ok(built) => ("RuntimeError", one_shot_text(built, &env, prompt, system_prompt, Some(timeout)).await),
        Err(error) => ("ValueError", Err(error)),
      };
    let (error_type, message) = match outcome {
      Ok(answer) if cold_read_probe_failure::is_standalone_quota_error(&answer) => {
        ("RuntimeError", format!("provider returned a quota error as the final answer: {answer}"))
      }
      Ok(answer) => {
        return Ok(LightProbe { attempts, backend_id: Some(option.id), answer: Some(answer) });
      }
      Err(error) => (error_type, format!("{error:#}")),
    };
    if let Some(reason) = backend_pool::classify_member_failure(&message, None).availability_reason() {
      let now = UtcDateTime::now();
      let resets_at = cold_read_probe_failure::resets_at(&message, now);
      slot_failure::record_slot_failure(&selector, &choice.slot, reason, &message, resets_at, now)?;
    }
    attempts.push((option.id, format!("{error_type}: {message}")));
    if let Some(budget) = budget {
      budget_left(budget, &attempts)?;
    }
  }
  Ok(LightProbe { attempts, backend_id: None, answer: None })
}

/// The time left in a cold read's budget. Once the budget is spent, fails with its limit and the attempts so far.
pub(crate) fn budget_left(budget: &ReadBudget, attempts: &[(String, String)]) -> anyhow::Result<Duration> {
  let left = budget.remaining();
  if left.is_zero() {
    let tried = attempts.iter().map(|(backend, error)| format!("{backend}: {error}")).collect::<Vec<_>>();
    bail!(
      "cold read reached its total limit of {} s before a light backend answered; attempts: {}",
      budget.total().as_secs_f64(),
      tried.join("; ")
    );
  }
  Ok(left)
}

#[cfg(test)]
#[path = "cold_read_probe_tests.rs"]
mod tests;
