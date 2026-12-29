//! The configured one-shot probe a cold read uses, tried on each member of its call class's target in turn.
//!
//! A read that belongs to a cold read's budget runs every member attempt inside that budget. A cold read that no model
//! answers in time therefore ends at the budget's limit with an error that names the limit, instead of waiting on each
//! member's own timeout.

use std::fmt::{Display, Formatter};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use charliebot_agents::backend_pool;
use charliebot_agents::cli_host::CliHost;
use charliebot_agents::provider_refusal;
use charliebot_agents::slot_environment;
use charliebot_agents::slot_failure;
use charliebot_agents::{backend_types, one_shot_text};
use charliebot_core::config::CallClass;
use charliebot_services::backend::LaunchArgs;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use crate::cold_read;
use crate::cold_read_reread::{self, ReadBudget};
use crate::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use crate::{cold_read_shorthand, reader_vocabulary};
#[path = "cold_read_probe_failure.rs"]
mod cold_read_probe_failure;

/// The bounded timeout for one cold read probe attempt.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// The bounded timeout for one attempt of the Remaining read. A long list needs one generation of 60 s and more, which
/// `PROBE_TIMEOUT` would stop, so this read's attempt runs to this limit, still within the read's total limit.
pub const REMAINING_PROBE_TIMEOUT: Duration = Duration::from_secs(150);
/// The total time limit of one cold read: every read and reread of its check, with each member attempt inside it.
pub const COLD_READ_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

/// The outcome of one light-backend probe: the failed attempts in order, then the answering backend and its verbatim
/// answer when one answers.
pub struct LightProbe {
  pub attempts: Vec<(String, String)>,
  pub backend_id: Option<String>,
  pub answer: Option<String>,
}

/// `run_probe`: sends `prompt` to each member of the `backends.calls` target of `call_class` in turn, each attempt
/// bounded by `PROBE_TIMEOUT`. A backend that fails is recorded and the next member tried; a quota failure cools that
/// member. Fails when the key is unset.
///
/// `backends.calls.probe` serves the checks of the Now line and the Remaining list. `backends.calls.cold_read` serves
/// every other one-shot check.
pub async fn run_probe(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
) -> anyhow::Result<LightProbe> {
  probe_members(host, call_class, prompt, system_prompt, None, PROBE_TIMEOUT).await
}

/// `run_probe` inside a cold read's budget: each attempt is bounded by `PROBE_TIMEOUT` and by the time left in
/// `budget`. When the budget runs out before a member answers, the probe fails with the budget's limit, naming it and
/// each failed attempt.
pub async fn run_probe_within(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
  budget: &ReadBudget,
) -> anyhow::Result<LightProbe> {
  probe_members(host, call_class, prompt, system_prompt, Some(budget), PROBE_TIMEOUT).await
}

/// `run_probe_within` with each attempt bounded by `attempt_limit` instead of `PROBE_TIMEOUT`. An attempt is still
/// bounded by the time left in `budget`, so a later member gets what the earlier attempts left.
pub async fn run_probe_within_limit(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
  budget: &ReadBudget,
  attempt_limit: Duration,
) -> anyhow::Result<LightProbe> {
  probe_members(host, call_class, prompt, system_prompt, Some(budget), attempt_limit).await
}

async fn probe_members(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
  budget: Option<&ReadBudget>,
  attempt_limit: Duration,
) -> anyhow::Result<LightProbe> {
  let target = host.cfg.backends.calls.get(call_class);
  if target.is_none() {
    bail!(
      "no {} backend resolvable: backends.calls.{} is unset",
      call_class.key(),
      call_class.key()
    );
  }
  let mut attempts = Vec::new();
  for choice in
    backend_pool::one_shot_members(&host.cfg, Arc::clone(&host.pool), call_class.key(), target)
  {
    let choice = choice?;
    let option = choice.option;
    let timeout = match budget {
      Some(budget) => budget_left(budget, &attempts)?.min(attempt_limit),
      None => attempt_limit,
    };
    let selector = host.pool.selector(&host.cfg);
    let env = slot_environment::with_slot_env(
      &host.base_env.values,
      &host.registry,
      &host.cfg,
      &choice.slot,
    )?;
    let (error_type, outcome) = match backend_types::build_backend(
      Arc::clone(&host.registry),
      &option,
      &host.cfg,
      LaunchArgs::default(),
    ) {
      Ok(built) => (
        "RuntimeError",
        one_shot_text(built, &env, prompt, system_prompt, Some(timeout), &host.startup_stop).await,
      ),
      Err(error) => ("ValueError", Err(error)),
    };
    let (error_type, message) = match outcome {
      Ok(answer) if cold_read_probe_failure::is_standalone_quota_error(&answer) => {
        ("RuntimeError", format!("provider returned a quota error as the final answer: {answer}"))
      }
      // A provider refusal returned as the final answer (exit 0) is a backend fault, not reader material: it records
      // the member's failure below like any other refusal text.
      Ok(answer) if provider_refusal::bare_answer_refusal(&answer).is_some() => {
        ("RuntimeError", format!("provider returned a refusal as the final answer: {answer}"))
      }
      Ok(answer) => {
        return Ok(LightProbe { attempts, backend_id: Some(option.id), answer: Some(answer) });
      }
      Err(error) => (error_type, format!("{error:#}")),
    };
    let now = UtcDateTime::now();
    let refusal = provider_refusal::classify(&message, None, now);
    if let Some(reason) = refusal.failure.availability_reason() {
      slot_failure::record_slot_failure(
        &selector,
        &choice.slot,
        reason,
        &message,
        refusal.resets_at,
        now,
      )?;
    }
    attempts.push((option.id, format!("{error_type}: {message}")));
    if let Some(budget) = budget {
      budget_left(budget, &attempts)?;
    }
  }
  Ok(LightProbe { attempts, backend_id: None, answer: None })
}

/// The cold read's total limit ran out before a light backend answered. A thread reply records it as unanswered,
/// so the caller tells it apart from a configuration or store fault by this type.
#[derive(Debug)]
pub struct ReadBudgetSpent {
  message: String,
}

impl Display for ReadBudgetSpent {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for ReadBudgetSpent {}

/// The cold read's reads all gave answers that the parser refused, so the read ended with no verdict. The caller records
/// such a read as unanswered, as it does a read that ran out of time.
#[derive(Debug)]
pub struct ReaderFaultSpent {
  tries: usize,
  reason: String,
}

impl Display for ReaderFaultSpent {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&cold_read_reread::reader_fault_message(self.tries, &self.reason))
  }
}

impl std::error::Error for ReaderFaultSpent {}

/// The time left in a cold read's budget. Once the budget is spent, fails with its limit and the attempts so far.
pub fn budget_left(budget: &ReadBudget, attempts: &[(String, String)]) -> anyhow::Result<Duration> {
  let left = budget.remaining();
  if left.is_zero() {
    let tried =
      attempts.iter().map(|(backend, error)| format!("{backend}: {error}")).collect::<Vec<_>>();
    return Err(
      ReadBudgetSpent {
        message: format!(
          "cold read reached its total limit of {} s before a light backend answered; attempts: {}",
          budget.total().as_secs_f64(),
          tried.join("; ")
        ),
      }
      .into(),
    );
  }
  Ok(left)
}

/// Runs `future` to completion on a single-threaded runtime owned by this process.
pub fn block_on<T>(future: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
  let runtime = Builder::new_current_thread().enable_all().build()?;
  runtime.block_on(future)
}

/// Reads with `read` until `parse` accepts the answer, all reads within one total limit. The last refused read ends the
/// check with a `ReaderFaultSpent` error.
pub fn read_until_answer<T>(
  read: impl FnMut(&ReadBudget) -> anyhow::Result<LightProbe>,
  parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<LightProbe> {
  cold_read_reread::read_until_readable(
    COLD_READ_TOTAL_TIMEOUT,
    read,
    |probe| cold_read_reread::answer_fault(probe.answer.as_deref(), &parse),
    |tries, reason| ReaderFaultSpent { tries, reason: reason.to_string() }.into(),
  )
}

/// One cold-read probe through its configured call class, read until `parse` accepts its answer.
pub fn read_probe<T>(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
  parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<LightProbe> {
  read_until_answer(
    |budget| block_on(run_probe_within(host, call_class, prompt, system_prompt, budget)),
    parse,
  )
}

/// One read whose answer lists findings: the backend that answered, its verbatim answer, and the findings of that answer.
pub struct FindingsRead {
  pub backend: String,
  pub answer: String,
  pub findings: Vec<String>,
}

/// The body that records `read` with the cold-read check route, under the check `name` and its `target`. A read that gave
/// no answer records the finding that names its reason.
pub fn check_body(
  session_id: &str,
  name: &str,
  target: &str,
  read: &Result<FindingsRead, String>,
) -> Value {
  let mut body = json!({"session_id": session_id, "name": name, "target": target});
  match read {
    Ok(read) => {
      body["backend"] = json!(read.backend);
      body["findings"] = json!(read.findings);
      body["answer"] = json!(read.answer);
    }
    Err(reason) => {
      body["backend"] = json!(UNANSWERED_READ_BACKEND);
      body["findings"] = json!([unanswered_finding(reason)]);
    }
  }
  body
}

/// `read_probe` for a check whose `parse` answers its findings. `Err` carries the read's true reason, for a read that
/// gives no answer.
pub fn read_findings(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
  parse: impl Fn(&str) -> anyhow::Result<Vec<String>>,
) -> Result<FindingsRead, String> {
  let probe = read_probe(host, call_class, prompt, system_prompt, &parse)
    .map_err(|error| no_verdict_reason(&error))?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(format!(
      "no {} backend answered; attempts: [{}]",
      call_class.key().replace('_', "-"),
      attempts_text(&probe.attempts)
    ));
  };
  let findings = parse(&answer).map_err(|error| format!("{error:#}"))?;
  Ok(FindingsRead { backend, answer, findings })
}

/// The reason of a read that gave no verdict, from the error that ended it. A read that ran out of its limit did not
/// answer in time; a read whose answers all broke the format gave off-form answers; any other error is a reader or
/// configuration fault that stopped the reader from starting.
pub fn no_verdict_reason(error: &anyhow::Error) -> String {
  if error.is::<ReadBudgetSpent>() {
    format!("did not answer in time: {error:#}")
  } else if error.is::<ReaderFaultSpent>() {
    "gave three answers the reader could not read".to_string()
  } else {
    format!("could not start a reader: {error:#}")
  }
}

/// The failed attempts of a probe, each with its backend, in order.
pub fn attempts_text(attempts: &[(String, String)]) -> String {
  attempts
    .iter()
    .map(|(backend, error)| format!("{backend}: {error}"))
    .collect::<Vec<_>>()
    .join("; ")
}

/// The probe input of a draft card: the text, the READER VOCABULARY block, the SHORTHAND RULE block, then `questions`.
pub fn text_probe_prompt(host: &CliHost, text: &str, questions: &str) -> anyhow::Result<String> {
  let rule = cold_read_shorthand::text_rule(host, text)?;
  let vocabulary = reader_vocabulary::load(
    &host.repo_root,
    host.cfg.ui.user_name.as_deref(),
    &host.cfg.ui.known_terms,
  )?;
  Ok(cold_read::draft_probe_input(text, &vocabulary.block, &rule, questions))
}

#[cfg(test)]
#[path = "cold_read_probe_tests.rs"]
mod tests;
