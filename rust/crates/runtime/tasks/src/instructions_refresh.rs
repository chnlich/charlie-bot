//! The instruction-file refresh a manager's Goal change triggers. `web status set` calls
//! [`refresh_manager_instructions`] after it stores the new Goal: the running manager turn's backend gets its
//! instruction target file rewritten from a freshly assembled snapshot, so the standing instructions carry the new
//! Goal line. A backend without an instruction target file, or a session with no running manager turn, is skipped;
//! its next run assembles the Goal anyway. A failure is the caller's to log — it never rolls back the status write.

use std::sync::Arc;

use charliebot_agents::backend_types;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::fsutil;
use charliebot_core::run_kind::RunKind;
use charliebot_services::backend::LaunchArgs;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::reply_order::running_manager_run;
use charliebot_store::run_records::RunRecord;

use crate::prompts;
use crate::spawner_backends;

/// Rewrite the instruction target file of `session_id`'s running manager run from a freshly assembled instruction
/// snapshot. `Ok(())` also covers the skips: no running manager run, a backend without an instruction target, and an
/// empty instruction text.
pub async fn refresh_manager_instructions(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<()> {
  let Some(run) = running_manager_run(&features.store, session_id)? else {
    return Ok(());
  };
  let cfg = features.config.get().map_err(|error| anyhow::anyhow!("{error}"))?;
  let meta = features.store.load_task_meta(session_id).await?;
  let option = run_backend_option(&cfg, &run)?;
  let coherent = prompts::assemble_coherent_snapshot_for_launch(
    &features.store,
    Arc::clone(&cfg),
    Arc::clone(&features.hooks),
    Arc::clone(&features.services.repo_root),
    &meta,
    RunKind::ManagerTurn.as_str(),
    &option,
  )
  .await?;
  let launch = launch_args(features, &meta, &run, &option)?;
  let built = backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch)?;
  let Some((name, _event)) = built.backend.instructions_target() else {
    return Ok(());
  };
  let session_dir = cfg.sessions_dir().join(session_id);
  let path = match built.launch.instructions_file.as_deref() {
    Some(path) => path.to_path_buf(),
    None => session_dir.join(name),
  };
  let content = coherent.snapshot.instructions_text();
  if content.is_empty() {
    return Ok(());
  }
  fsutil::atomic_write_text(&path, &content)?;
  tracing::info!(
    target: "charliebot_tasks",
    session_id,
    run_id = %run.id,
    backend = %option.id,
    path = %path.display(),
    "manager_instructions_refreshed"
  );
  Ok(())
}

/// The backend option the run records, resolved the way its launch resolved it.
fn run_backend_option(cfg: &CharlieBotConfig, run: &RunRecord) -> anyhow::Result<BackendOption> {
  let backend = run.backend.as_deref().filter(|backend| !backend.is_empty()).ok_or_else(|| {
    anyhow::anyhow!("run {} records no backend; refusing to substitute one", run.id)
  })?;
  spawner_backends::resolve_backend_option(cfg, backend, run.model.as_deref())
}

/// The launch args the running turn's backend was built with: the mid-turn kwargs its lifecycle returns for a
/// manager turn of this run. A backend type no package registered launches with defaults, as its follow path does.
fn launch_args(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
) -> anyhow::Result<LaunchArgs> {
  let backend_kwargs = crate::midturn_delivery::live_input_kwargs(
    features,
    &option.backend_type,
    meta,
    run.kind,
    &run.id,
  )?;
  Ok(LaunchArgs { backend_kwargs, ..LaunchArgs::default() })
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_core::event_types;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::backend::{
    AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, ResumeStyle,
    ReviewImageReads, Translate, TransportKind,
  };
  use charliebot_store::metadata::{TaskProfile, UtcDateTime};
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::{Map, Value, json};
  use serde_yaml::Value as YamlValue;
  use tempfile::TempDir;

  use super::*;
  use crate::test_fixtures;

  /// The backend type the refresh tests register: its `instructions_target` option field decides whether the built
  /// backend names an instruction file.
  const TARGET_TYPE: &str = "refresh_target";
  const TARGET_NAME: &str = "REFRESH_INSTRUCTIONS.md";

  const CONFIG: &str = "\
backends:
  options:
    - id: refresh-target
      label: Refresh target
      type: refresh_target
      model: target-model
    - id: no-target
      label: No target
      type: refresh_target
      model: target-model
      instructions_target: false
";

  struct TargetBackend {
    target: bool,
  }

  impl AgentBackend for TargetBackend {
    fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
      self.target.then_some((TARGET_NAME, "refresh_instructions_written"))
    }

    fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
      Ok(())
    }

    fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
      Ok(vec!["/bin/true".to_string()])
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
  }

  struct IdentityTranslate;

  impl Translate for IdentityTranslate {
    fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
      Ok(vec![raw])
    }
  }

  struct TargetFactory;

  impl BackendFactory for TargetFactory {
    fn build(
      &self,
      option: Option<&BackendOption>,
      _cfg: &CharlieBotConfig,
      _launch: LaunchArgs,
    ) -> anyhow::Result<Box<dyn AgentBackend>> {
      let target = option
        .and_then(|option| {
          option.type_fields.get(YamlValue::String("instructions_target".to_string()))
        })
        .and_then(YamlValue::as_bool)
        .unwrap_or(true);
      Ok(Box::new(TargetBackend { target }))
    }
  }

  fn register(hooks: &mut RuntimeHooks) -> Result<(), charliebot_services::HookError> {
    hooks.backend_type(BackendTypeRegistration {
      type_name: TARGET_TYPE,
      traits: BackendTraits {
        review_image_reads: ReviewImageReads::ReadTool { per_option: true },
        resume: ResumeStyle::CliFlag,
        restart_reattach: false,
        preassigned_session_id: false,
        family_prefix: None,
        manual_compact: false,
        compact_hint: None,
        resume_reloads_instructions: true,
        worker_resume_reloads_instructions: false,
      },
      option_model: |_| Ok(()),
      factory: Arc::new(TargetFactory),
      lifecycle: None,
      translate_fallback: false,
    })?;
    hooks.install_package("charliebot.web_reply", charliebot_web_reply::register)
  }

  /// The feature context over `home`, with the target backend type and the web-reply package registered and the real
  /// checkout as the prompt source.
  fn features(home: &TempDir) -> Arc<FeatureContext> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the tasks crate has a checkout");
    test_fixtures::features_with(home.path(), checkout, CONFIG, register)
  }

  async fn manager(features: &FeatureContext, request_id: &str, backend: &str) -> SessionMetadata {
    features
      .store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Refresh test".to_string()),
          backend: Some(backend.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await
      .expect("the manager node is created")
  }

  /// The status Goal write of `charliebot web status set`, under the control lock as the route runs it.
  async fn set_goal(features: &FeatureContext, session_id: &str, goal: &str) {
    let guard = features.store.control_lock().await;
    let mut values = Map::new();
    values.insert(event_types::WEB_STATUS.to_string(), json!({ "goal": goal, "waiting": [] }));
    features
      .store
      .update_task_slot_fields_locked(&guard, session_id, event_types::WEB_REPLY, values)
      .await
      .expect("the goal stores");
  }

  /// A running manager turn of `backend`, the run record `web status set` finds.
  async fn running_turn(features: &FeatureContext, session_id: &str, run_id: &str, backend: &str) {
    let mut run = test_fixtures::run_record(session_id, run_id, RunKind::ManagerTurn);
    run.backend = Some(backend.to_string());
    run.model = Some("target-model".to_string());
    run.started_at = Some(UtcDateTime::now());
    let guard = features.store.control_lock().await;
    features
      .store
      .register_run_locked(&guard, session_id, run, None)
      .await
      .expect("the run registers");
  }

  fn instruction_path(features: &FeatureContext, session_id: &str) -> std::path::PathBuf {
    features
      .config
      .get()
      .expect("the config serves")
      .sessions_dir()
      .join(session_id)
      .join(TARGET_NAME)
  }

  /// A Goal change rewrites the running turn's instruction file, so the file the backend already read carries the new
  /// Goal line.
  #[tokio::test]
  async fn a_goal_change_rewrites_the_running_turns_instruction_file() {
    let home = tempfile::tempdir().expect("temp home");
    let features = features(&home);
    let meta = manager(&features, "refresh-goal", "refresh-target").await;
    set_goal(&features, &meta.id, "ship the first goal").await;
    running_turn(&features, &meta.id, "refresh-run", "refresh-target").await;

    refresh_manager_instructions(&features, &meta.id).await.expect("the refresh runs");
    let path = instruction_path(&features, &meta.id);
    let first = std::fs::read_to_string(&path).expect("the instruction file is written");
    assert!(first.contains("This session's Goal: ship the first goal"), "{first}");

    set_goal(&features, &meta.id, "ship the second goal").await;
    refresh_manager_instructions(&features, &meta.id).await.expect("the refresh runs again");
    let second = std::fs::read_to_string(&path).expect("the instruction file is rewritten");
    assert!(second.contains("This session's Goal: ship the second goal"), "{second}");
    assert!(!second.contains("ship the first goal"), "{second}");
  }

  /// A session with no running manager turn keeps its files untouched.
  #[tokio::test]
  async fn a_session_without_a_running_manager_turn_is_skipped() {
    let home = tempfile::tempdir().expect("temp home");
    let features = features(&home);
    let meta = manager(&features, "refresh-idle", "refresh-target").await;
    set_goal(&features, &meta.id, "ship it").await;

    refresh_manager_instructions(&features, &meta.id).await.expect("the refresh runs");

    assert!(!instruction_path(&features, &meta.id).exists());
  }

  /// A backend whose type names no instruction file is skipped, as its next run assembles the Goal anyway.
  #[tokio::test]
  async fn a_backend_without_an_instruction_target_is_skipped() {
    let home = tempfile::tempdir().expect("temp home");
    let features = features(&home);
    let meta = manager(&features, "refresh-no-target", "no-target").await;
    set_goal(&features, &meta.id, "ship it").await;
    running_turn(&features, &meta.id, "refresh-run", "no-target").await;

    refresh_manager_instructions(&features, &meta.id).await.expect("the refresh runs");

    assert!(!instruction_path(&features, &meta.id).exists());
  }
}
