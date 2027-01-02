//! Synthetic backend types for the tests of the tool-less call.
//!
//! The tool-less type answers each one-shot from a script and records the call with the option it ran on. Its
//! tool-capable twin has no one-shot at all and counts its builds, so a test can show that a refused member was never
//! built.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use charliebot_core::config::{
  BackendOption, BackendsConfig, CallClass, CallTarget, CharlieBotConfig, PoolConfig, PoolMember,
};
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, LaunchArgs,
  LookupRequest, LookupStep, ResumeStyle, ReviewImageReads, Translate, TransportKind,
};
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::backend_pool::BackendPool;
use crate::quota_ledger::QuotaLedger;
use crate::slot_reservation::ReservationTable;

/// The backend type whose one-shot runs without tools and answers from the script.
pub const TOOL_LESS_TYPE: &str = "scripted";

/// The backend type with no tool-less one-shot. A call refuses it before it is built.
pub const TOOL_CAPABLE_TYPE: &str = "scripted_tool_capable";

/// One one-shot a scripted backend received, with the option it ran on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptedCall {
  pub option_id: String,
  pub system: String,
  pub prompt: String,
}

/// The script's answer to one call. An error is a failed call.
pub type Responder = dyn Fn(&ScriptedCall) -> anyhow::Result<String> + Send + Sync;

/// What the scripted types did: each one-shot the tool-less type received, and each build of the tool-capable type.
#[derive(Default)]
pub struct ScriptRecord {
  calls: Mutex<Vec<ScriptedCall>>,
  tool_capable_builds: AtomicUsize,
}

impl ScriptRecord {
  /// Every one-shot the tool-less type received, in order.
  pub fn calls(&self) -> Vec<ScriptedCall> {
    self.calls.lock().expect("the script record is not poisoned").clone()
  }

  /// How many times the tool-capable type was built.
  pub fn tool_capable_builds(&self) -> usize {
    self.tool_capable_builds.load(Ordering::SeqCst)
  }
}

/// Registers both scripted types on `hooks`. Every tool-less call is answered by `responder`.
pub fn register_scripted_types(
  hooks: &mut RuntimeHooks,
  responder: Arc<Responder>,
  record: Arc<ScriptRecord>,
) -> Result<(), HookError> {
  hooks.backend_type(registration(
    TOOL_LESS_TYPE,
    ScriptedFactory { responder: Some(responder), record: Arc::clone(&record) },
  ))?;
  hooks.backend_type(registration(TOOL_CAPABLE_TYPE, ScriptedFactory { responder: None, record }))
}

/// A synthetic config over `options` (option id and backend type) and `pools` (pool id and member option ids), with
/// each call class in `calls` naming the pool it selects from.
pub fn scripted_config(
  home: &Path,
  options: &[(&str, &str)],
  pools: &[(&str, &[&str])],
  calls: &[(CallClass, &str)],
) -> CharlieBotConfig {
  let mut cfg = charliebot_core::test_support::synthetic_config(PathBuf::from(home));
  cfg.backends = BackendsConfig {
    entries: Default::default(),
    routing: None,
    options: options
      .iter()
      .map(|(id, backend_type)| BackendOption {
        id: (*id).to_string(),
        label: (*id).to_string(),
        model: String::new(),
        prompt_overlay: None,
        billing: None,
        backend_type: (*backend_type).to_string(),
        type_fields: Default::default(),
        visible: true,
        manager_turns_only: false,
      })
      .collect(),
    pools: pools
      .iter()
      .map(|(id, members)| PoolConfig {
        id: (*id).to_string(),
        label: (*id).to_string(),
        members: members
          .iter()
          .map(|member| PoolMember { backend: (*member).to_string() })
          .collect(),
        visible: true,
      })
      .collect(),
    calls: calls
      .iter()
      .map(|(class, pool)| (*class, CallTarget::Backend((*pool).to_string())))
      .collect(),
  };
  cfg
}

/// A synthetic host over the scripted types: the config, the registry, the backend pool, the script's record and the
/// base environment that a call runs with.
pub struct ScriptedHost {
  pub cfg: CharlieBotConfig,
  pub registry: Arc<RuntimeHooks>,
  pub pool: Arc<BackendPool>,
  pub record: Arc<ScriptRecord>,
  pub env: Env,
}

/// A host whose options, pools and call classes are as given, with the tool-less type answering through `responder`.
pub fn scripted_host(
  home: &Path,
  options: &[(&str, &str)],
  pools: &[(&str, &[&str])],
  calls: &[(CallClass, &str)],
  responder: Arc<Responder>,
) -> ScriptedHost {
  let cfg = scripted_config(home, options, pools, calls);
  let record = Arc::new(ScriptRecord::default());
  let mut hooks = RuntimeHooks::new();
  register_scripted_types(&mut hooks, responder, Arc::clone(&record))
    .expect("the scripted types register once");
  let registry = Arc::new(hooks);
  let pool = Arc::new(BackendPool::new(
    Arc::clone(&registry),
    Arc::new(QuotaLedger::open(home)),
    Arc::new(ReservationTable::new(true)),
  ));
  let env = Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]);
  ScriptedHost { cfg, registry, pool, record, env }
}

fn registration(type_name: &'static str, factory: ScriptedFactory) -> BackendTypeRegistration {
  BackendTypeRegistration {
    type_name,
    traits: BackendTraits {
      resume: ResumeStyle::NativeId,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(factory),
    lifecycle: None,
    translate_fallback: false,
  }
}

struct ScriptedFactory {
  /// Set for the tool-less type; the tool-capable type has no one-shot, so it has no responder.
  responder: Option<Arc<Responder>>,
  record: Arc<ScriptRecord>,
}

impl BackendFactory for ScriptedFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option_id =
      option.expect("the scripted backend is built for a configured option").id.clone();
    if self.responder.is_none() {
      self.record.tool_capable_builds.fetch_add(1, Ordering::SeqCst);
    }
    Ok(Box::new(ScriptedBackend {
      option_id,
      responder: self.responder.clone(),
      record: Arc::clone(&self.record),
    }))
  }

  fn one_shot_is_tool_less(&self) -> bool {
    self.responder.is_some()
  }

  fn has_lookup(&self) -> bool {
    self.responder.is_some()
  }
}

struct ScriptedBackend {
  option_id: String,
  responder: Option<Arc<Responder>>,
  record: Arc<ScriptRecord>,
}

impl AgentBackend for ScriptedBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(IdentityTranslate)
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }

  fn one_shot_text<'a>(
    &'a mut self,
    _base_env: &'a Env,
    prompt: &'a str,
    system: &'a str,
    _timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    let responder = self.responder.as_ref()?;
    let call = ScriptedCall {
      option_id: self.option_id.clone(),
      system: system.to_string(),
      prompt: prompt.to_string(),
    };
    self.record.calls.lock().expect("the script record is not poisoned").push(call.clone());
    let answer = responder(&call);
    Some(Box::pin(async move { answer }))
  }

  fn lookup<'a>(
    &'a mut self,
    base_env: &'a Env,
    request: LookupRequest<'a>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    let on_step = Arc::clone(&request.on_step);
    let answer = self.one_shot_text(base_env, request.prompt, request.system, None)?;
    Some(Box::pin(async move {
      for (id, command, refused) in [
        ("1", "charliebot git-read /repo log -- tool.py", false),
        ("2", "touch /tmp/x", true),
        ("3", "charliebot linear read '{ issue(id: \"AB-12\") { title } }'", false),
      ] {
        let input = serde_json::json!({"command": command});
        on_step(LookupStep::Started {
          id: id.to_string(),
          tool: charliebot_core::event_types::SHELL_TOOL.to_string(),
          input,
        });
        on_step(LookupStep::Ended { id: id.to_string(), refused });
      }
      answer.await
    }))
  }
}

struct IdentityTranslate;

impl Translate for IdentityTranslate {
  fn translate(&mut self, event: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![event])
  }
}
