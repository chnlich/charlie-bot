//! Checks the manager prompt sources assembled for bound thread sessions.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_services::child_env::Env;
use charliebot_services::test_home;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::prompts::{PromptEnv, RuleInputs, SessionGoals, build_segments};
use serde_json::{Map, json};

/// `rust/crates/app/server` sits four levels below the checkout root.
fn checkout_root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the crate sits under the checkout")
    .to_path_buf()
}

fn slack_thread_session() -> SessionMetadata {
  let mut meta =
    SessionMetadata::new("synthetic-slack-session", "Synthetic Slack thread", TaskProfile::Manager);
  meta.set_extra(
    "slack_origin",
    json!({"team_id": "T0SYNTHETIC", "channel_id": "C0SYNTHETIC", "thread_ts": "1700000000.000100"}),
  );
  meta
}

fn discord_thread_session() -> SessionMetadata {
  let mut meta = SessionMetadata::new(
    "synthetic-discord-session",
    "Synthetic Discord thread",
    TaskProfile::Manager,
  );
  meta.set_extra(
    "discord_origin",
    json!({"guild_id": "G0SYNTHETIC", "parent_channel_id": "C0SYNTHETIC", "thread_id": "900000000000000030"}),
  );
  meta
}

fn feishu_thread_session() -> SessionMetadata {
  let mut meta = SessionMetadata::new(
    "synthetic-feishu-session",
    "Synthetic Feishu thread",
    TaskProfile::Manager,
  );
  meta.set_extra(
    "feishu_origin",
    json!({"tenant_key": "T0SYNTHETIC", "chat_id": "oc_0synthetic", "root_id": "om_0synthetic_root"}),
  );
  meta
}

/// The source refs of a manager turn, in the order they enter the prompt.
async fn manager_turn_sources(meta: &SessionMetadata) -> Vec<String> {
  let wired = charliebot_wiring::register_all().expect("the listed packages register");
  let registry = wired.hooks;
  let checkout =
    RepoRoot::new(Some(checkout_root().into_os_string())).expect("the checkout path is valid");
  let home = tempfile::tempdir().expect("temp home");
  let features = test_home::features_at(
    home.path(),
    checkout_root().as_path(),
    Env::new(),
    Arc::clone(&registry),
  );
  charliebot_wiring::build_objects(Arc::clone(&features), &wired.late)
    .expect("the task objects build");
  features
    .store
    .create_task(
      CreateTask {
        request_id: format!("create-{}", meta.id),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some(meta.name.clone()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: Some(meta.id.clone()),
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the session's store record");
  let cfg = registry.load_config(home.path()).expect("an empty home loads the registered defaults");
  let env = PromptEnv { cfg: &cfg, registry: &registry, checkout: &checkout };
  let inputs =
    RuleInputs { overlay: None, chain: &[], node_ref: None, goals: &SessionGoals::default() };
  let (segments, _overlay_error) = build_segments(&env, meta, "manager_turn", &inputs)
    .expect("the manager turn assembles from the checkout");
  segments
    .iter()
    .flat_map(|segment| segment.sources.iter().map(|source| source.source_ref.clone()))
    .collect()
}

async fn assert_thread_manager_sources(platform: &str, scope_source: &str, meta: &SessionMetadata) {
  let sources = manager_turn_sources(meta).await;
  let expected_sources = [
    "prompts/task_base.md",
    "prompts/master.md",
    "prompts/manager_workflows.md",
    "prompts/task_manager.md",
    "prompts/web_reply.md",
    "metadata.json#web_status.goal",
    scope_source,
    "prompts/thread_reply_redline.md",
    "prompts/thread_reply_format.md",
  ];
  assert_eq!(
    sources.len(),
    expected_sources.len(),
    "{platform} thread manager prompt sources: {sources:?}"
  );
  for expected in expected_sources {
    assert!(
      sources.iter().any(|source| source.as_str() == expected),
      "{platform} thread manager prompt lacks {expected}"
    );
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn slack_thread_manager_loads_the_shared_core_and_platform_supplements() {
  assert_thread_manager_sources("Slack", "prompts/slack_reply_scope.md", &slack_thread_session())
    .await;
}

#[tokio::test]
#[ignore = "integration"]
async fn discord_thread_manager_loads_the_shared_core_and_platform_supplements() {
  assert_thread_manager_sources(
    "Discord",
    "prompts/discord_reply_scope.md",
    &discord_thread_session(),
  )
  .await;
}

#[tokio::test]
#[ignore = "integration"]
async fn feishu_thread_manager_loads_the_shared_core_and_platform_supplements() {
  assert_thread_manager_sources(
    "Feishu",
    "prompts/feishu_reply_scope.md",
    &feishu_thread_session(),
  )
  .await;
}
