//! Review-chain reads: a run's conclusion, worker log summaries and reviewer backend selection.

use std::collections::HashSet;
use std::path::Path;

use charliebot_agents::backend_pool::BackendRoute;
use charliebot_agents::provider_refusal::NOT_SELECTABLE;
use charliebot_agents::slot_scoring::Tier;
use charliebot_agents::slot_selector::{SelectionContext, SlotSelector};
use charliebot_core::config::{
  BackendOption, CallClass, CallTarget, CharlieBotConfig, PoolBilling,
};
use charliebot_core::event_types::ERROR;
use charliebot_core::model_id::model_key;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_conclusion::read_worker_summary_file;
use charliebot_store::run_event_scan::visit_events_from_end;
use serde_json::Value;

/// A selected backend, its resolved model, and the updated reviewer-attempt list.
pub type ReviewerBackendSelection = (String, Option<String>, Vec<String>);

/// A review selection or the diagnostic for a target with no remaining selectable backend.
#[derive(Debug, PartialEq, Eq)]
pub enum ReviewerBackendDecision {
  Selected(ReviewerBackendSelection),
  Unavailable { reason: String },
}

/// Read the worker summary for review, logging two warning events when evidence is unavailable.
pub async fn extract_review_context(
  session_id: &str,
  run_id: &str,
  worker_log_path: &Path,
) -> Option<String> {
  let session_id = session_id.to_string();
  let run_id = run_id.to_string();
  let worker_log_path = worker_log_path.to_path_buf();
  let result =
    tokio::task::spawn_blocking(move || read_worker_summary_file(&worker_log_path)).await;
  let worker_summary = match result {
    Ok(Ok(summary)) => summary,
    Ok(Err(error)) => {
      tracing::warn!(
        target: "charliebot_tasks",
        session = %session_id,
        thread = %run_id,
        error = %error,
        "review_context_worker_events_failed"
      );
      None
    }
    Err(error) => {
      tracing::warn!(
        target: "charliebot_tasks",
        session = %session_id,
        thread = %run_id,
        error = %error,
        "review_context_worker_events_failed"
      );
      None
    }
  };
  if worker_summary.as_deref().is_none_or(str::is_empty) {
    tracing::warn!(
      target: "charliebot_tasks",
      session = %session_id,
      thread = %run_id,
      "review_context_worker_summary_unavailable"
    );
    None
  } else {
    worker_summary
  }
}

/// Return the newest non-empty message or content from an error event.
pub fn worker_error_from_events_log(events: &[Value]) -> Option<String> {
  events.iter().rev().find_map(|event| {
    if event.get("type").and_then(Value::as_str) != Some(ERROR) {
      return None;
    }
    ["message", "content"].into_iter().find_map(|key| {
      event
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
    })
  })
}

/// The worker-side facts that shape one reviewer selection: the worker session's route, its backend and model, and the
/// backends the worker session used or its reviewers already tried.
pub struct ReviewScope<'a> {
  pub route: Option<&'a BackendRoute>,
  pub worker_backend: &'a str,
  pub worker_model: Option<&'a str>,
  pub tried_backends: &'a [String],
  pub used_backends: &'a HashSet<String>,
  /// The models of the reviews of earlier rounds of this change; empty for a first review.
  pub earlier_review_models: &'a [String],
}

/// Select a reviewer using `backends.calls.review`, or the worker session's route when that call target is unset or
/// names `session`.
///
/// A first review on a pool target takes the first of these that has a selectable member: a member of another model
/// family paid by subscription and in the healthy tier; a member of another model of the author's family — logins
/// and effort levels of a model are one model — on the same terms; a member of another model family on any billing.
/// Without one, the usual selection below decides.
/// A second review takes another model first: a member of the review target on a model that neither the author nor a
/// review of an earlier round used (logins and effort levels of a model are one model), which is paid by subscription,
/// reads images and is in the healthy tier with the reservations counted.
///
/// Prefer a selectable backend the worker session has not used. If none is available, try the
/// worker's backend first, then another selectable member already used by the worker session. Never select a backend
/// that already failed this work run's review. Return a diagnostic when no candidate is selectable.
pub fn select_reviewer_backend(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  scope: ReviewScope<'_>,
) -> anyhow::Result<ReviewerBackendDecision> {
  let ReviewScope { route, worker_backend, worker_model, tried_backends, used_backends, .. } =
    scope;

  let target = match cfg.backends.calls.get(CallClass::Review) {
    Some(CallTarget::Backend(backend)) => Some(ReviewTarget::Backend(backend)),
    None | Some(CallTarget::Session) => route
      .filter(|route| !route.backends.is_empty())
      .map(|route| ReviewTarget::Route(&route.backends)),
  };
  let mut excluded = vec![worker_backend.to_string()];
  excluded.extend(used_backends.iter().cloned());
  excluded.extend(tried_backends.iter().cloned());

  if let Some(target) = target
    && let Some(option) = other_model_reviewer(cfg, selector, target, &scope)?
  {
    return Ok(ReviewerBackendDecision::Selected(reviewer_selection(
      option,
      tried_backends,
      worker_backend,
      worker_model,
    )?));
  }

  if let Some(target) = target
    && let Some(option) = target.select(selector, &excluded)?
  {
    return Ok(ReviewerBackendDecision::Selected(reviewer_selection(
      option,
      tried_backends,
      worker_backend,
      worker_model,
    )?));
  }

  if !tried_backends.iter().any(|backend| backend == worker_backend)
    && let Some(option) = option_of(selector, worker_backend, reviewer_context(tried_backends))?
  {
    return Ok(ReviewerBackendDecision::Selected(reviewer_selection(
      option,
      tried_backends,
      worker_backend,
      worker_model,
    )?));
  }

  if let Some(target) = target
    && let Some(option) = target.select(selector, tried_backends)?
  {
    return Ok(ReviewerBackendDecision::Selected(reviewer_selection(
      option,
      tried_backends,
      worker_backend,
      worker_model,
    )?));
  }

  let reason = reviewer_unavailable_reason(cfg, selector, target, worker_backend, tried_backends)?;
  Ok(ReviewerBackendDecision::Unavailable { reason })
}

/// Prefer, on a first review of a pool target, a subscription member of another model family, then of another model
/// of the author's family, each in the healthy tier, then any member of another family; on a later round, a model
/// neither the author nor an earlier review used, paid by subscription and in the healthy tier.
fn other_model_reviewer(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  target: ReviewTarget<'_>,
  scope: &ReviewScope<'_>,
) -> anyhow::Result<Option<BackendOption>> {
  let &ReviewScope { worker_backend, worker_model, tried_backends, earlier_review_models, .. } =
    scope;
  let author_model = worker_model
    .or_else(|| cfg.get_backend_option(worker_backend).map(|option| option.model.as_str()))
    .and_then(model_key);
  let Some(author_model) = author_model else { return Ok(None) };
  // Model diversity is a preference. Only the usual selection can exhaust the members.
  if earlier_review_models.is_empty() {
    if !target.ids().iter().any(|id| cfg.backends.pool(id).is_some()) {
      return Ok(None);
    }
    return first_review_member(cfg, selector, target, scope, author_model);
  }
  let mut excluded = tried_backends.to_vec();
  let mut used_models =
    earlier_review_models.iter().filter_map(|model| model_key(model)).collect::<HashSet<_>>();
  used_models.insert(author_model);
  excluded.extend(target.members(cfg).into_iter().filter(|member| {
    cfg
      .get_backend_option(member)
      .and_then(|option| model_key(&option.model))
      .is_none_or(|model| used_models.contains(model))
  }));
  healthy_subscription_choice(selector, target, &excluded)
}

/// The member a first review of a pool target prefers: a member of another model family paid by subscription and in
/// the healthy tier, then a member of another model of the author's family on the same terms, then a member of
/// another model family on any billing. `None` leaves the choice to the usual selection. Every step keeps the first
/// review's filters: the member reads images, did not already fail this review, and is not a backend the worker
/// session used.
fn first_review_member(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  target: ReviewTarget<'_>,
  scope: &ReviewScope<'_>,
  author_model: &str,
) -> anyhow::Result<Option<BackendOption>> {
  let &ReviewScope { worker_backend, tried_backends, used_backends, .. } = scope;
  let family = review_family(author_model);
  // A member's model comparison form; `None` leaves it out of every step, as the first review always did.
  let keyed = target
    .members(cfg)
    .into_iter()
    .map(|member| {
      let model = cfg.get_backend_option(&member).and_then(|option| model_key(&option.model));
      (member, model)
    })
    .collect::<Vec<_>>();
  let excluded = |keep: &dyn Fn(Option<&str>) -> bool| {
    let mut excluded = tried_backends.to_vec();
    excluded.extend(used_backends.iter().cloned());
    excluded.extend(
      keyed
        .iter()
        .filter(|(member, model)| member.as_str() == worker_backend || !keep(*model))
        .map(|(member, _)| member.clone()),
    );
    excluded
  };
  let another_family =
    |model: Option<&str>| model.is_some_and(|model| review_family(model) != family);
  let another_model = |model: Option<&str>| {
    model.is_some_and(|model| review_family(model) == family && model != author_model)
  };
  if let Some(option) = healthy_subscription_choice(selector, target, &excluded(&another_family))? {
    return Ok(Some(option));
  }
  if let Some(option) = healthy_subscription_choice(selector, target, &excluded(&another_model))? {
    return Ok(Some(option));
  }
  target.select(selector, &excluded(&another_family))
}

/// The first choice `target` selects under `excluded` that is paid by subscription and in the healthy tier, or `None`
/// when the selection offers no such member. A choice that fails the test is left out and the selection runs again.
fn healthy_subscription_choice(
  selector: &SlotSelector<'_>,
  target: ReviewTarget<'_>,
  excluded: &[String],
) -> anyhow::Result<Option<BackendOption>> {
  let mut excluded = excluded.to_vec();
  loop {
    let ctx = reviewer_context(&excluded);
    let choice = match target {
      ReviewTarget::Backend(backend) => selector.peek(backend, &ctx)?.choice,
      ReviewTarget::Route(backends) => {
        let mut choice = None;
        for backend in backends {
          choice = selector.peek(backend, &ctx)?.choice;
          if choice.is_some() {
            break;
          }
        }
        choice
      }
    };
    let Some(choice) = choice else { return Ok(None) };
    if choice.billing == Some(PoolBilling::Subscription) && choice.tier == Tier::Healthy {
      return Ok(Some(choice.option));
    }
    excluded.push(choice.option.id);
  }
}

fn review_family(model: &str) -> String {
  let name = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
  name.split(['-', '.', ':']).next().unwrap_or_default().to_string()
}

/// The selection of a reviewer at the moment, with the option ids `excluded` left out. A reviewer must read the
/// screenshots that the review checks, so only an option whose review runs can read images is selectable.
fn reviewer_context(excluded: &[String]) -> SelectionContext {
  SelectionContext::new(UtcDateTime::now()).excluding(excluded).with_image_reads(true)
}

/// The option a selection of `backend` takes under `ctx`, `None` when no slot of it is selectable.
fn option_of(
  selector: &SlotSelector<'_>,
  backend: &str,
  ctx: SelectionContext,
) -> anyhow::Result<Option<BackendOption>> {
  Ok(selector.select(backend, &ctx)?.choice.map(|choice| choice.option))
}

#[derive(Clone, Copy)]
enum ReviewTarget<'a> {
  Backend(&'a str),
  Route(&'a [String]),
}

impl<'a> ReviewTarget<'a> {
  fn select(
    self,
    selector: &SlotSelector<'_>,
    excluded: &[String],
  ) -> anyhow::Result<Option<BackendOption>> {
    match self {
      Self::Backend(backend) => option_of(selector, backend, reviewer_context(excluded)),
      Self::Route(backends) => {
        let ctx = reviewer_context(excluded);
        Ok(selector.ordered(backends, &ctx)?.map(|choice| choice.option))
      }
    }
  }

  fn ids(self) -> Vec<&'a str> {
    match self {
      Self::Backend(backend) => vec![backend],
      Self::Route(backends) => backends.iter().map(String::as_str).collect(),
    }
  }

  fn members(self, cfg: &CharlieBotConfig) -> Vec<String> {
    let mut members = Vec::new();
    let mut seen = HashSet::new();
    for target in self.ids() {
      if let Some(pool) = cfg.backends.pool(target) {
        for member in &pool.members {
          if seen.insert(member.backend.as_str()) {
            members.push(member.backend.clone());
          }
        }
      } else if seen.insert(target) {
        members.push(target.to_string());
      }
    }
    members
  }
}

fn reviewer_selection(
  option: BackendOption,
  tried_backends: &[String],
  worker_backend: &str,
  worker_model: Option<&str>,
) -> anyhow::Result<ReviewerBackendSelection> {
  let configured_model = option.required_model("reviewer backend").map_err(anyhow::Error::msg)?;
  let model = if option.id == worker_backend {
    worker_model.map(str::to_string).unwrap_or(configured_model)
  } else {
    configured_model
  };
  let mut tried = tried_backends.to_vec();
  tried.push(option.id.clone());
  Ok((option.id, Some(model), tried))
}

fn reviewer_unavailable_reason(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  target: Option<ReviewTarget<'_>>,
  worker_backend: &str,
  tried_backends: &[String],
) -> anyhow::Result<String> {
  let mut members = target.map_or_else(Vec::new, |target| target.members(cfg));
  let mut seen = members.iter().cloned().collect::<HashSet<_>>();
  if seen.insert(worker_backend.to_string()) {
    members.push(worker_backend.to_string());
  }
  let mut lines = Vec::with_capacity(members.len());
  for backend in members {
    let availability = selector.member_state_reason(&backend, &reviewer_context(&[]))?;
    let state = if tried_backends.iter().any(|tried| tried == &backend) {
      // A tried reviewer that is out names its recovery time, as the writer backend does below.
      let role = if backend == worker_backend {
        "failed reviewer (writer backend)"
      } else {
        "failed reviewer"
      };
      if availability == NOT_SELECTABLE {
        role.to_string()
      } else {
        format!("{role}; {availability}")
      }
    } else if backend == worker_backend && availability == NOT_SELECTABLE {
      "writer backend".to_string()
    } else if backend == worker_backend {
      format!("writer backend; {availability}")
    } else {
      availability
    };
    lines.push(format!("- {backend}: {state}"));
  }
  Ok(format!("review target has no selectable backend:\n{}", lines.join("\n")))
}

/// Select a verify checker or cold reader with the call class's configured exclusions.
pub fn select_checker_backend(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  class: CallClass,
  needs_images: bool,
  scope: ReviewScope<'_>,
) -> anyhow::Result<Option<ReviewerBackendSelection>> {
  let ReviewScope { route, worker_backend, worker_model, tried_backends, used_backends, .. } =
    scope;
  let caller = class.key();
  let base = SelectionContext::new(UtcDateTime::now()).with_image_reads(needs_images);
  let worker_fallback = || -> anyhow::Result<_> {
    // The fallback takes the caller's backend without a selection, so the check of a manager-only option is here.
    if cfg.get_backend_option(worker_backend).is_some_and(|option| option.manager_turns_only) {
      if tried_backends.is_empty() {
        anyhow::bail!(selector.exhausted_message(worker_backend, &base)?);
      }
      return Ok(None);
    }
    if needs_images && selector.peek(worker_backend, &base)?.choice.is_none() {
      return Ok(None);
    }
    let mut tried = tried_backends.to_vec();
    tried.push(worker_backend.to_string());
    Ok(Some((worker_backend.to_string(), worker_model.map(str::to_string), tried)))
  };
  let mut excluded = vec![worker_backend.to_string()];
  excluded.extend(used_backends.iter().cloned());
  excluded.extend(tried_backends.iter().cloned());
  if class == CallClass::Verify
    && let Some(CallTarget::Backend(target)) = cfg.backends.calls.get(class)
    && target == worker_backend
  {
    anyhow::bail!(
      "backends.calls.verify names '{target}', the backend of the session that starts the verify; name another model or a pool"
    );
  }
  match cfg.backends.calls.get(class) {
    None | Some(CallTarget::Session) => {
      let Some(route) = route.filter(|route| !route.backends.is_empty()) else {
        return worker_fallback();
      };
      let ctx = base.clone().excluding(&excluded);
      let picked = selector.ordered(&route.backends, &ctx)?.map(|choice| choice.option);
      let Some(option) = picked else {
        return worker_fallback();
      };
      let model = option.required_model("route member").map_err(anyhow::Error::msg)?;
      return Ok(Some((option.id, Some(model), tried_backends.to_vec())));
    }
    Some(CallTarget::Backend(target)) => {
      if let Some(option) = option_of(selector, target, base.clone().excluding(&excluded))? {
        let model = option.required_model("calls target").map_err(anyhow::Error::msg)?;
        let mut tried = tried_backends.to_vec();
        tried.push(option.id.clone());
        return Ok(Some((option.id, Some(model), tried)));
      }
    }
  }
  if tried_backends.iter().any(|backend| backend == worker_backend)
    || used_backends.contains(worker_backend)
  {
    tracing::warn!(target: "charliebot_tasks", caller, tried = ?tried_backends, "reviewer_all_backends_exhausted");
    return Ok(None);
  }
  tracing::info!(
    target: "charliebot_tasks",
    caller,
    worker_backend,
    tried = ?tried_backends,
    "reviewer_fallback_to_worker_backend"
  );
  worker_fallback()
}

pub(crate) fn read_worker_error_file(worker_log_path: &Path) -> anyhow::Result<Option<String>> {
  let (error, _) = visit_events_from_end(worker_log_path, &[ERROR], |event| {
    worker_error_from_events_log(std::slice::from_ref(&event))
  })?;
  Ok(error)
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::sync::Arc;

  use charliebot_agents::backend_pool::BackendPool;
  use charliebot_agents::quota_ledger::QuotaLedger;
  use charliebot_agents::slot_reservation::ReservationTable;
  use charliebot_core::slot::QuotaBucketKey;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::account_usage::{
    AccountProvider, AccountUsageReading, ProviderAccount, QuotaWindowReading, option_bucket,
  };
  use charliebot_services::backend::{BackendTraits, Env, ResumeStyle, ReviewImageReads};

  use super::*;
  use crate::test_support::recovery_support::scripted_type;

  /// One login per option. The login of option `b` is `FILL` spent for the week.
  struct Readings<const FILL: u8>;

  impl<const FILL: u8> AccountProvider for Readings<FILL> {
    fn provider_id(&self) -> &'static str {
      "fake"
    }

    fn accounts_for_option(
      &self,
      _cfg: &CharlieBotConfig,
      _option: &BackendOption,
    ) -> anyhow::Result<Vec<ProviderAccount>> {
      Ok(vec![ProviderAccount { label: "main".to_string(), config_dir: None }])
    }

    fn quota_buckets(
      &self,
      _cfg: &CharlieBotConfig,
      option: &BackendOption,
      _label: Option<&str>,
    ) -> anyhow::Result<Vec<QuotaBucketKey>> {
      Ok(option_bucket(option))
    }

    fn read_usage(
      &self,
      _cfg: &CharlieBotConfig,
      option: &BackendOption,
      _label: &str,
      _now: UtcDateTime,
    ) -> anyhow::Result<Option<AccountUsageReading>> {
      let used = if option.id == "b" { f64::from(FILL) / 100.0 } else { 0.0 };
      Ok(Some(AccountUsageReading {
        sampled_at: None,
        windows: vec![QuotaWindowReading {
          utilization: used,
          resets_at: Some(UtcDateTime::parse("2099-01-01T00:00:00Z")?),
          window_minutes: Some(10080),
          scope: "*".to_string(),
        }],
        last_event_at: None,
        credentials_present: true,
        token_ttl_seconds: None,
      }))
    }

    fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
      Ok(Env::new())
    }
  }

  /// One login per option. `spent` maps an option id to its weekly utilization in percent; every other option reads
  /// an empty week.
  struct SpentReadings {
    spent: HashMap<String, u8>,
  }

  impl AccountProvider for SpentReadings {
    fn provider_id(&self) -> &'static str {
      "fake"
    }

    fn accounts_for_option(
      &self,
      _cfg: &CharlieBotConfig,
      _option: &BackendOption,
    ) -> anyhow::Result<Vec<ProviderAccount>> {
      Ok(vec![ProviderAccount { label: "main".to_string(), config_dir: None }])
    }

    fn quota_buckets(
      &self,
      _cfg: &CharlieBotConfig,
      option: &BackendOption,
      _label: Option<&str>,
    ) -> anyhow::Result<Vec<QuotaBucketKey>> {
      Ok(option_bucket(option))
    }

    fn read_usage(
      &self,
      _cfg: &CharlieBotConfig,
      option: &BackendOption,
      _label: &str,
      _now: UtcDateTime,
    ) -> anyhow::Result<Option<AccountUsageReading>> {
      let used = self.spent.get(&option.id).map_or(0.0, |fill| f64::from(*fill) / 100.0);
      Ok(Some(AccountUsageReading {
        sampled_at: None,
        windows: vec![QuotaWindowReading {
          utilization: used,
          resets_at: Some(UtcDateTime::parse("2099-01-01T00:00:00Z")?),
          window_minutes: Some(10080),
          scope: "*".to_string(),
        }],
        last_event_at: None,
        credentials_present: true,
        token_ttl_seconds: None,
      }))
    }

    fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
      Ok(Env::new())
    }
  }

  fn fake_traits() -> BackendTraits {
    BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::ReadTool { per_option: false },
    }
  }

  /// The reviewer that the pool of `a1`, `a2`, `a3` (model `m-a`), `b` (model `m-b`) and `c` (model `m-c`) gives a review of a run of
  /// `a1`, after reviews on `tried` that ran `earlier`.
  fn reviewer<const FILL: u8>(
    b_billing: &str,
    c_billing: &str,
    tried: &[&str],
    earlier: &[&str],
  ) -> anyhow::Result<String> {
    let option = |id: &str, model: &str, billing: &str| {
      format!("    - {{id: {id}, label: {id}, type: fake, model: '{model}', billing: {billing}}}\n")
    };
    let config = format!(
      "backends:\n  options:\n{}{}{}{}{}  pools:\n    - id: p\n      label: P\n      members: \
       [a1, a2, a3, b, c]\n  calls:\n    review: p\n",
      option("a1", "m-a", "subscription"),
      option("a2", "m-a", "subscription"),
      option("a3", "m-a[1m]", "subscription"),
      option("b", "m-b", b_billing),
      option("c", "m-c", c_billing),
    );
    let decision = review_decision::<FILL>(config, "a1", tried, earlier)?;
    let ReviewerBackendDecision::Selected((backend, _, _)) = decision else {
      anyhow::bail!("no reviewer: {decision:?}")
    };
    Ok(backend)
  }

  fn review_decision<const FILL: u8>(
    config: String,
    writer: &str,
    tried: &[&str],
    earlier: &[&str],
  ) -> anyhow::Result<ReviewerBackendDecision> {
    review_decision_after_use::<FILL>(config, writer, &[], tried, earlier)
  }

  /// `review_decision` for a writer session that also used the backends `session_used`.
  fn review_decision_after_use<const FILL: u8>(
    config: String,
    writer: &str,
    session_used: &[&str],
    tried: &[&str],
    earlier: &[&str],
  ) -> anyhow::Result<ReviewerBackendDecision> {
    decision_with_provider(config, writer, session_used, tried, earlier, Arc::new(Readings::<FILL>))
  }

  /// `review_decision_after_use` with the account provider `provider` in place of `Readings`.
  fn decision_with_provider(
    config: String,
    writer: &str,
    session_used: &[&str],
    tried: &[&str],
    earlier: &[&str],
    provider: Arc<dyn AccountProvider>,
  ) -> anyhow::Result<ReviewerBackendDecision> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("config.yaml"), config)?;
    std::fs::write(home.path().join("credentials.yaml"), "charliebot: {}\n")?;
    let mut registry = RuntimeHooks::new();
    registry.install_package("test.review", move |registry| {
      registry.backend_type(scripted_type("fake", fake_traits(), None))?;
      registry.account_provider("fake", provider)
    })?;
    let cfg = registry.load_config(home.path())?;
    let registry = Arc::new(registry);
    let pool = BackendPool::new(
      Arc::clone(&registry),
      Arc::new(QuotaLedger::open(home.path())),
      Arc::new(ReservationTable::new(true)),
    );
    let tried = tried.iter().map(ToString::to_string).collect::<Vec<_>>();
    let earlier = earlier.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut used = tried.iter().cloned().collect::<HashSet<_>>();
    used.insert(writer.to_string());
    used.extend(session_used.iter().map(ToString::to_string));
    select_reviewer_backend(
      &cfg,
      &pool.selector(&cfg),
      ReviewScope {
        route: None,
        worker_backend: writer,
        worker_model: cfg.get_backend_option(writer).map(|option| option.model.as_str()),
        tried_backends: &tried,
        used_backends: &used,
        earlier_review_models: &earlier,
      },
    )
  }

  #[test]
  fn first_review_prefers_another_family_when_selectable() -> anyhow::Result<()> {
    let config = "backends:
  options:
    - {id: a, label: A, type: fake, model: alpha-one, billing: subscription}
    - {id: b, label: B, type: fake, model: beta-one, billing: subscription}
    - {id: c, label: C, type: fake, model: alpha-two, billing: subscription}
  pools:
    - {id: p, label: P, members: [a, c, b]}
  calls:
    review: p
";
    let first = review_decision::<0>(config.into(), "a", &[], &[])?;
    assert!(matches!(first, ReviewerBackendDecision::Selected((id, _, _)) if id == "b"));
    let fallback = review_decision::<100>(config.into(), "a", &[], &[])?;
    assert!(matches!(fallback, ReviewerBackendDecision::Selected((id, _, _)) if id == "c"));
    // With the only other-family member already used by the writer session, the usual selection decides.
    let after_use = review_decision_after_use::<0>(config.into(), "a", &["b"], &[], &[])?;
    assert!(matches!(after_use, ReviewerBackendDecision::Selected((id, _, _)) if id == "c"));
    Ok(())
  }

  #[test]
  fn a_second_review_takes_another_model_after_reviews_on_the_authors() -> anyhow::Result<()> {
    assert_eq!(reviewer::<0>("subscription", "payg", &["a2"], &["m-a"])?, "b");
    Ok(())
  }

  #[test]
  fn a_second_review_keeps_the_usual_choice_without_a_healthy_subscription_member()
  -> anyhow::Result<()> {
    // Near full, out of quota, and pay-as-you-go.
    assert!(reviewer::<95>("subscription", "payg", &["a2"], &["m-a"])?.starts_with('a'));
    assert!(reviewer::<100>("subscription", "payg", &["a2"], &["m-a"])?.starts_with('a'));
    assert!(reviewer::<0>("payg", "payg", &["a2"], &["m-a"])?.starts_with('a'));
    Ok(())
  }

  #[test]
  fn a_second_review_after_another_model_takes_a_third() -> anyhow::Result<()> {
    assert_eq!(reviewer::<0>("subscription", "subscription", &["a2"], &["m-b"])?, "c");
    Ok(())
  }

  #[test]
  fn a_first_review_without_another_family_takes_a_healthy_subscription_member_of_another_model()
  -> anyhow::Result<()> {
    // Every member shares the author's family `m`; `b` is another model, paid by subscription and healthy, so it
    // wins over the pay-as-you-go `c` and the usual ranking that would put an `a` option ahead.
    assert_eq!(reviewer::<50>("subscription", "payg", &[], &[])?, "b");
    Ok(())
  }

  #[test]
  fn a_second_review_without_an_unused_model_chooses_as_usual() -> anyhow::Result<()> {
    // `b` is half spent, so the usual ranking puts an `a` option ahead of it.
    assert!(reviewer::<50>("subscription", "payg", &["a2"], &["m-b"])?.starts_with('a'));
    Ok(())
  }

  /// The reviewer that a first review of a run on `writer` takes from a pool of Sonnet and Astra subscriptions and a
  /// pay-as-you-go Gemini, where `spent` maps an option id to its weekly utilization in percent.
  fn subscription_pool_reviewer(writer: &str, spent: &[(&str, u8)]) -> anyhow::Result<String> {
    let config = "backends:
  options:
    - {id: opus, label: Opus, type: fake, model: 'claude-opus-5-6', billing: subscription}
    - {id: sonnet, label: Sonnet, type: fake, model: 'claude-sonnet-5-6', billing: subscription}
    - {id: sonnet-low, label: Sonnet low, type: fake, model: 'claude-sonnet-5-6', billing: subscription}
    - {id: astra, label: Astra, type: fake, model: 'gpt-6.3-astra', billing: subscription}
    - {id: gemini, label: Gemini, type: fake, model: 'gemini-4-hydrogen', billing: payg}
  pools:
    - {id: p, label: P, members: [sonnet, sonnet-low, astra, gemini]}
  calls:
    review: p
";
    let spent = spent.iter().map(|(id, fill)| (id.to_string(), *fill)).collect();
    let decision = decision_with_provider(
      config.to_string(),
      writer,
      &[],
      &[],
      &[],
      Arc::new(SpentReadings { spent }),
    )?;
    let ReviewerBackendDecision::Selected((backend, _, _)) = decision else {
      anyhow::bail!("no reviewer: {decision:?}")
    };
    Ok(backend)
  }

  #[test]
  fn a_first_review_takes_a_subscription_member_of_another_family() -> anyhow::Result<()> {
    assert_eq!(subscription_pool_reviewer("opus", &[])?, "astra");
    Ok(())
  }

  #[test]
  fn a_first_review_takes_a_subscription_member_of_another_model_when_the_other_family_is_spent()
  -> anyhow::Result<()> {
    // With Astra out of quota the only other-family member that reads images is the pay-as-you-go Gemini; the
    // Sonnet subscriptions of the author's family serve the review instead.
    assert_eq!(subscription_pool_reviewer("opus", &[("astra", 100)])?, "sonnet");
    Ok(())
  }

  #[test]
  fn a_first_review_of_a_sonnet_author_takes_the_pay_as_you_go_member_when_astra_is_spent()
  -> anyhow::Result<()> {
    // Sonnet's own model is no other model, so no subscription member qualifies and the usual pick serves.
    assert_eq!(subscription_pool_reviewer("sonnet", &[("astra", 100)])?, "gemini");
    Ok(())
  }

  #[test]
  fn a_first_review_takes_the_pay_as_you_go_member_when_no_subscription_member_is_healthy()
  -> anyhow::Result<()> {
    for fill in [95, 100] {
      assert_eq!(
        subscription_pool_reviewer(
          "opus",
          &[("astra", 100), ("sonnet", fill), ("sonnet-low", fill)],
        )?,
        "gemini"
      );
    }
    Ok(())
  }
}
