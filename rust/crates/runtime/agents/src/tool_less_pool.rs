//! The one-shot calls of a call class: the members of its `backends.calls` target run in turn, their native tool-less
//! one-shot for a text call and their lookup run for a lookup call.
//!
//! A member whose backend type lacks the called capability is refused before it is built, so it runs nothing. A member
//! whose call fails records that failure in the pool's shared cooldown when the failure classifies, and the next member
//! runs. When no member answers, the call fails and names each member it refused or lost.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_core::config::{CallClass, CharlieBotConfig};
use charliebot_core::event_types::QUOTA_REASON_TIMEOUT;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{Env, LaunchArgs, LookupRequest};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use tokio::time;

use crate::backend_pool::{self, BackendPool};
use crate::backend_types::{self, BuiltBackend};
use crate::one_shot::{NativeOneShotError, native_one_shot_text};
use crate::provider_refusal;
use crate::slot_environment;
use crate::slot_failure;
use crate::slot_selector::Choice;

/// What one tool-less call on a call class needs: the config and pool, the registry that builds
/// each backend, the environment its child inherits, and the cap on each call.
pub struct ToolLessCall<'a> {
  pub cfg: &'a CharlieBotConfig,
  pub registry: Arc<RuntimeHooks>,
  pub base_env: &'a Env,
  pub pool: Arc<BackendPool>,
  pub class: CallClass,
  pub timeout: Duration,
}

/// What a tool-less call returned, and the `backends.options` id that answered it: a failed member hands the call to the
/// next one, so the id is not fixed by the config.
#[derive(Debug)]
pub struct ToolLessAnswer {
  pub text: String,
  pub option_id: String,
}

/// The answer of the first member of `call.class` that runs its native tool-less one-shot under `system`.
pub async fn tool_less_text(
  call: &ToolLessCall<'_>,
  prompt: &str,
  system: &str,
) -> anyhow::Result<ToolLessAnswer> {
  let registry = &call.registry;
  let capable = |backend_type: &str| registry.backend_type_has_tool_less_one_shot(backend_type);
  first_answer(call, &capable, &|built, env| {
    Box::pin(async move { native_one_shot_text(built, &env, prompt, system, call.timeout).await })
  })
  .await
}

/// The answer of the first member of `call.class` whose lookup run answers `request`. `call.timeout` caps the whole
/// call, every member together; reaching it cools no member, because a long question is not a fault of its login.
/// `request` is built again for each member.
pub async fn lookup_text<'a>(
  call: &ToolLessCall<'_>,
  request: impl Fn() -> LookupRequest<'a> + Send + Sync,
) -> Result<ToolLessAnswer, LookupError> {
  let registry = &call.registry;
  let capable = |backend_type: &str| registry.backend_type_has_lookup(backend_type);
  let run =
    |mut built: BuiltBackend, env: Env| -> BoxFuture<'_, Result<String, NativeOneShotError>> {
      let request = request();
      Box::pin(async move {
        let Some(run) = built.backend.lookup(&env, request) else {
          return Err(NativeOneShotError::other("the backend has no lookup run"));
        };
        run.await.map_err(|error| NativeOneShotError::other(format!("{error:#}")))
      })
    };
  let members = first_answer(call, &capable, &run);
  match time::timeout(call.timeout, members).await {
    Ok(answer) => answer.map_err(LookupError::Failed),
    Err(_) => Err(LookupError::TimedOut),
  }
}

/// Why a lookup call has no answer.
#[derive(Debug)]
pub enum LookupError {
  TimedOut,
  Failed(anyhow::Error),
}

/// Runs `run` on the members of `call.class` that are `capable`, in the pool's order, until one answers.
async fn first_answer<'r>(
  call: &ToolLessCall<'_>,
  capable: &(dyn Fn(&str) -> bool + Send + Sync),
  run: &(
     dyn Fn(BuiltBackend, Env) -> BoxFuture<'r, Result<String, NativeOneShotError>> + Send + Sync
   ),
) -> anyhow::Result<ToolLessAnswer> {
  let key = call.class.key();
  let target = call.cfg.backends.calls.get(call.class);
  if target.is_none() {
    bail!("backends.calls.{key} is unset; name a model or a pool for it");
  }
  let mut refused = Vec::new();
  let mut failed = Vec::new();
  for choice in backend_pool::one_shot_members(call.cfg, Arc::clone(&call.pool), key, target) {
    let choice = choice?;
    let option_id = choice.option.id.clone();
    if !capable(&choice.option.backend_type) {
      refused.push(format!("{option_id} ({})", choice.option.backend_type));
      continue;
    }
    let built = backend_types::build_backend(
      Arc::clone(&call.registry),
      &choice.option,
      call.cfg,
      LaunchArgs::default(),
    )
    .with_context(|| format!("backend {option_id} could not be built"))?;
    let env =
      slot_environment::with_slot_env(call.base_env, &call.registry, call.cfg, &choice.slot)
        .with_context(|| format!("backend {option_id} account environment failed"))?;
    match run(built, env).await {
      Ok(text) => return Ok(ToolLessAnswer { text, option_id }),
      Err(error) => {
        record_member_failure(call, &choice, &error)?;
        failed.push(format!("backend {option_id}: {error}"));
      }
    }
  }
  bail!(
    "no member of backends.calls.{key} answered: failed [{}], refused [{}]",
    failed.join("; "),
    refused.join(", ")
  );
}

/// Records one failed call against the slot that failed. A timeout uses the shared default cooldown. A quota or access
/// refusal uses the shared classification's reason. Any other failure records nothing.
fn record_member_failure(
  call: &ToolLessCall<'_>,
  choice: &Choice,
  error: &NativeOneShotError,
) -> anyhow::Result<()> {
  let now = UtcDateTime::now();
  let refusal = provider_refusal::classify(&error.to_string(), None, now);
  let reason = if error.timed_out() {
    Some(QUOTA_REASON_TIMEOUT)
  } else {
    refusal.failure.availability_reason()
  };
  let Some(reason) = reason else { return Ok(()) };
  let selector = call.pool.selector(call.cfg);
  slot_failure::record_slot_failure(
    &selector,
    &choice.slot,
    reason,
    &error.to_string(),
    refusal.resets_at,
    now,
  )?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_core::slot::QuotaBucketKey;

  use super::*;
  use crate::quota_ledger::LedgerEntry;
  use crate::test_scripted::{
    Responder, ScriptedCall, ScriptedHost, TOOL_CAPABLE_TYPE, TOOL_LESS_TYPE, scripted_host,
  };

  const TIMEOUT: Duration = Duration::from_secs(30);

  /// A host whose call class `Thread` selects a pool of all `options`, over the scripted types answering with
  /// `responder`.
  fn scripted_fixture(
    home: &Path,
    options: &[(&str, &str)],
    responder: Arc<Responder>,
  ) -> ScriptedHost {
    let members: Vec<&str> = options.iter().map(|(id, _)| *id).collect();
    let pools = [("thread", members.as_slice())];
    scripted_host(home, options, &pools, &[(CallClass::Thread, "thread")], responder)
  }

  fn call_of(fixture: &ScriptedHost) -> ToolLessCall<'_> {
    ToolLessCall {
      cfg: &fixture.cfg,
      registry: Arc::clone(&fixture.registry),
      base_env: &fixture.env,
      pool: Arc::clone(&fixture.pool),
      class: CallClass::Thread,
      timeout: TIMEOUT,
    }
  }

  fn answer_from_tool_less(call: &ScriptedCall) -> anyhow::Result<String> {
    Ok(format!("answer from {}", call.option_id))
  }

  #[tokio::test]
  async fn a_member_without_a_tool_less_one_shot_is_never_built() {
    let home = tempfile::tempdir().unwrap();
    let fixture = scripted_fixture(
      home.path(),
      &[("cap", TOOL_CAPABLE_TYPE), ("tl", TOOL_LESS_TYPE)],
      Arc::new(answer_from_tool_less),
    );
    let answer = tool_less_text(&call_of(&fixture), "prompt", "system").await.unwrap();
    assert_eq!(answer.text, "answer from tl");
    assert_eq!(fixture.record.tool_capable_builds(), 0);
    assert_eq!(fixture.record.calls().len(), 1);
  }

  #[tokio::test]
  async fn a_pool_of_refused_members_fails_without_a_run() {
    let home = tempfile::tempdir().unwrap();
    let fixture =
      scripted_fixture(home.path(), &[("cap", TOOL_CAPABLE_TYPE)], Arc::new(answer_from_tool_less));
    let error = tool_less_text(&call_of(&fixture), "prompt", "system").await.unwrap_err();
    assert!(error.to_string().contains("refused [cap (scripted_tool_capable)]"), "{error}");
    assert_eq!(fixture.record.tool_capable_builds(), 0);
    assert!(fixture.record.calls().is_empty());
  }

  #[tokio::test]
  async fn a_failed_member_rotates_to_the_next_and_is_cooled_by_its_classified_failure() {
    let home = tempfile::tempdir().unwrap();
    let responder: Arc<Responder> = Arc::new(|call: &ScriptedCall| {
      if call.option_id == "alpha" {
        Err(anyhow::anyhow!(
          "Failed to authenticate. API Error: 401 Not allowed to access model due to tags configuration."
        ))
      } else {
        answer_from_tool_less(call)
      }
    });
    let fixture = scripted_fixture(
      home.path(),
      &[("alpha", TOOL_LESS_TYPE), ("beta", TOOL_LESS_TYPE)],
      responder,
    );
    let answer = tool_less_text(&call_of(&fixture), "prompt", "system").await.unwrap();
    assert_eq!((answer.text.as_str(), answer.option_id.as_str()), ("answer from beta", "beta"));
    let option_ids: Vec<String> =
      fixture.record.calls().into_iter().map(|call| call.option_id).collect();
    assert_eq!(option_ids, ["alpha", "beta"]);
    let key = QuotaBucketKey::Option { option_id: "alpha".to_string() };
    let entry: Option<LedgerEntry> =
      fixture.pool.ledger().active(&key, UtcDateTime::now()).unwrap();
    assert!(entry.is_some(), "the refused member is held out of the shared selection");
  }

  #[tokio::test]
  async fn an_unset_call_class_names_no_member_and_runs_nothing() {
    let home = tempfile::tempdir().unwrap();
    let mut fixture =
      scripted_fixture(home.path(), &[("tl", TOOL_LESS_TYPE)], Arc::new(answer_from_tool_less));
    fixture.cfg.backends.calls = Default::default();
    let error = tool_less_text(&call_of(&fixture), "prompt", "system").await.unwrap_err();
    assert!(error.to_string().contains("backends.calls.thread is unset"), "{error}");
    assert!(fixture.record.calls().is_empty());
  }
}
