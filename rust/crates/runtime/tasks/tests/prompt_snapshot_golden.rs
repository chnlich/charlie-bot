//! The managed instruction snapshot: the block order of each role's contract, and the refusal of a damaged stored
//! snapshot. The order tests name each block by its source, not its text, so a wording edit in a prompt changes neither.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_core::accounts::AccountsConfig;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CallsConfig, CharlieBotConfig, PathsConfig, RemoteRunConfig,
  Sections, ServerConfig, UiConfig,
};
use charliebot_core::home::PROMPT_BODIES_DIR_NAME;
use charliebot_core::text_repr::sha256_hex;
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::turn::{DELIVERY_FULL, SCOPE_BASE, SCOPE_GOAL, TurnContribution};
use charliebot_store::metadata::{
  ColdReadSpec, SessionMetadata, TaskApprover, TaskProfile, TaskSpec, TaskType,
};
use charliebot_tasks::prompts::{
  ChainLink, HOST_SUPPLEMENT_FILENAME, PromptBlock, PromptEnv, PromptSnapshot, PromptSource,
  RuleInputs, RuleSegment, SessionGoals, assemble_snapshot, build_segments, resolve_launch_overlay,
};
use serde_json::{Value, json};
use serde_yaml::Mapping;
use tempfile::TempDir;

const GOAL: &str = "Add the greeter.";
const REPO: &str = "/synthetic/repo";

/// The rule bodies the chains and node rules name. Each is stored under the hash of its text, as a launch reads it.
const BODIES: [(&str, &str); 4] = [
  ("root_rule", "Root subtree rule for the whole tree."),
  ("mid_rule", "Middle subtree rule."),
  ("leaf_rule", "Leaf subtree rule."),
  ("node_rule", "This node's own rule."),
];

/// A session of a role: a manager, or a worker with its task.
#[derive(Clone, Copy)]
struct Session {
  id: &'static str,
  task: Option<Task>,
}

/// A worker's task: its repo (`None` for a repo-less task) and its task type.
#[derive(Clone, Copy)]
struct Task {
  repo_path: Option<&'static str>,
  task_type: &'static str,
}

/// One role's assembly: its run kind, its session, its declared overlay, the captured chain with each link's subtree
/// rule, this node's rule, and the host supplement.
struct Role {
  kind: &'static str,
  session: Session,
  overlay: Option<&'static str>,
  chain: &'static [(&'static str, Option<&'static str>)],
  node_body: Option<&'static str>,
  host: Option<&'static str>,
}

/// The synthetic turn contribution: one segment for every session, placed after the role's contract.
struct SyntheticContribution;

impl TurnContribution for SyntheticContribution {
  fn instruction_segments(
    &self,
    _meta: &SessionMetadata,
    kind: &str,
    _cfg: &CharlieBotConfig,
    _repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    Ok(vec![RuleSegment {
      text: format!("Synthetic contribution for {kind}."),
      sources: vec![PromptSource {
        scope: SCOPE_BASE.to_string(),
        source_ref: "synthetic/contribution".to_string(),
        source_session_id: None,
      }],
      delivery: DELIVERY_FULL.to_string(),
    }])
  }
}

fn register_synthetic(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.turn_contribution("synthetic", Arc::new(SyntheticContribution))
}

fn registry() -> RuntimeHooks {
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("test.synthetic_contribution", register_synthetic).unwrap();
  registry
}

fn repo_root() -> PathBuf {
  PathBuf::from(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).unwrap().to_path_buf()
}

fn config(home: &Path) -> CharlieBotConfig {
  CharlieBotConfig {
    charliebot_home: home.to_path_buf(),
    headless_chrome_bin: "/bin/false".to_string(),
    timezone: "UTC".to_string(),
    server: ServerConfig {
      host: "127.0.0.1".to_string(),
      port: 18650,
      subprocess_buffer_limit_mb: 1,
      session_memory_max_mb: 0,
      session_swap_max_mb: 0,
      public_url: None,
      session_tasks_max: 0,
      min_free_disk_gib: 0,
      enable_session_cpu_weight: true,
      enable_session_io_weight: true,
      enable_local_work_guard: false,
      backend_check_exempt_files: Vec::new(),
      enable_foreground_guard_alert: false,
      enable_offline_shell: false,
    },
    paths: PathsConfig {
      workspace_dirs: Vec::new(),
      worktree_dir: "/synthetic/worktrees".to_string(),
      scratch_dir: "/synthetic/scripts".to_string(),
      secret_files: Vec::new(),
    },
    backends: BackendsConfig {
      entries: Default::default(),
      routing: None,
      options: Vec::new(),
      pools: Vec::new(),
      calls: CallsConfig::default(),
    },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    remote_run: RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: AccountsConfig::default(),
    sections: Sections::default(),
  }
}

/// The ref of a named rule body: the hash of its text, which names its file under `prompt_bodies`.
fn body_ref(name: &str) -> String {
  let (_, text) = BODIES.iter().find(|(known, _)| *known == name).expect("the body is declared");
  sha256_hex(text)
}

/// The home of one role: its host supplement, and every rule body under its hash.
fn home_for(role: &Role) -> TempDir {
  let home = tempfile::tempdir().expect("temp home");
  if let Some(host) = role.host {
    fs::write(home.path().join(HOST_SUPPLEMENT_FILENAME), host).expect("host supplement");
  }
  let bodies_dir = home.path().join(PROMPT_BODIES_DIR_NAME);
  fs::create_dir_all(&bodies_dir).expect("prompt_bodies");
  for (_name, text) in BODIES {
    fs::write(bodies_dir.join(format!("{}.md", sha256_hex(text))), text).expect("rule body");
  }
  home
}

fn session_metadata(session: Session) -> SessionMetadata {
  let Some(task) = session.task else {
    return SessionMetadata::new(session.id, session.id, TaskProfile::Manager);
  };
  let mut meta = SessionMetadata::new(session.id, session.id, TaskProfile::Worker);
  meta.task = Some(TaskSpec {
    goal: GOAL.to_string(),
    repo_path: task.repo_path.map(String::from),
    base_branch: None,
    task_type: Some(
      serde_json::from_value::<TaskType>(json!(task.task_type)).expect("known task type"),
    ),
    keep_worktree: false,
    cold_read: cold_read_spec(task.task_type),
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  });
  meta
}

/// The cold-read payload a cold-read task carries; every other task type carries none.
fn cold_read_spec(task_type: &str) -> Option<ColdReadSpec> {
  (task_type == "cold-read").then(|| ColdReadSpec {
    page_path: "/synthetic/page.html".to_string(),
    genre: "synthetic".to_string(),
    trigger: "synthetic trigger".to_string(),
  })
}

/// The name a block's first source gives it: a base block by its file, the host supplement by its file name, a subtree
/// or node rule by its scope and owning session, and the Goal block by its scope.
fn label(block: &PromptBlock) -> String {
  let source = block.sources.first().expect("a block names its source");
  match source.scope.as_str() {
    SCOPE_BASE if source.source_ref.ends_with(HOST_SUPPLEMENT_FILENAME) => {
      "host supplement".to_string()
    }
    SCOPE_BASE => source.source_ref.clone(),
    SCOPE_GOAL => SCOPE_GOAL.to_string(),
    scope => format!("{scope} {}", source.source_session_id.as_deref().unwrap_or_default()),
  }
}

/// The block labels of one role's snapshot, in the order the launch injects them.
fn block_order(role: &Role) -> Vec<String> {
  let home = home_for(role);
  let cfg = config(home.path());
  let registry = registry();
  let checkout = RepoRoot::new(Some(repo_root().into_os_string())).expect("repo root is valid");
  let meta = session_metadata(role.session);
  let option = BackendOption {
    id: "synthetic".to_string(),
    label: "Synthetic".to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: role.overlay.map(String::from),
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: Mapping::new(),
    visible: true,
    manager_turns_only: false,
  };
  let (overlay, _declared) = resolve_launch_overlay(&option);
  let chain: Vec<ChainLink> = role
    .chain
    .iter()
    .map(|(session_id, body)| ChainLink {
      session_id: session_id.to_string(),
      subtree_ref: body.map(body_ref),
    })
    .collect();
  let node_ref = role.node_body.map(body_ref);
  let goals = SessionGoals::default();
  let inputs = RuleInputs {
    overlay: overlay.as_deref(),
    chain: &chain,
    node_ref: node_ref.as_deref(),
    goals: &goals,
  };
  let env = PromptEnv { cfg: &cfg, registry: &registry, checkout: &checkout };
  let (segments, overlay_error) =
    build_segments(&env, &meta, role.kind, &inputs).expect("the role's contract assembles");
  assert!(overlay_error.is_none(), "the declared overlay reads");
  assemble_snapshot(&segments).blocks.iter().map(label).collect()
}

/// A manager's contract, then its overlay, then the contributions, the subtree rules from the root down to the node, the
/// node rule, and the Goal block.
#[test]
#[ignore = "integration"]
fn manager_blocks_follow_the_manager_contract_then_the_scope_blocks() {
  let role = Role {
    kind: "manager_turn",
    session: Session { id: "mid-session", task: None },
    overlay: Some("Kimi-K3"),
    chain: &[("root-session", Some("root_rule")), ("mid-session", None)],
    node_body: Some("node_rule"),
    host: Some("Host rules for YOUR_SESSION_UUID."),
  };
  assert_eq!(
    block_order(&role),
    [
      "prompts/task_base.md",
      "prompts/master.md",
      "prompts/manager_workflows.md",
      "prompts/task_manager.md",
      "host supplement",
      "prompts/model_overlays/Kimi-K3.md",
      "synthetic/contribution",
      "subtree root-session",
      "node mid-session",
      "goal",
    ]
  );
}

/// A worker's workflow contract, then the contributions, the subtree rules from the root down to the node, the node rule,
/// and the Goal block.
#[test]
#[ignore = "integration"]
fn worker_blocks_follow_the_workflow_contract_then_the_scope_blocks() {
  let role = Role {
    kind: "work",
    session: Session {
      id: "leaf-session",
      task: Some(Task { repo_path: Some(REPO), task_type: "implement" }),
    },
    overlay: None,
    chain: &[
      ("root-session", Some("root_rule")),
      ("mid-session", None),
      ("leaf-session", Some("leaf_rule")),
    ],
    node_body: Some("node_rule"),
    host: None,
  };
  assert_eq!(
    block_order(&role),
    [
      "prompts/task_base.md",
      "prompts/worker.md",
      "synthetic/contribution",
      "subtree root-session",
      "subtree leaf-session",
      "node leaf-session",
      "goal",
    ]
  );
}

/// A review's contract, then the contributions and the Goal block.
#[test]
#[ignore = "integration"]
fn review_blocks_follow_the_review_contract_then_the_goal() {
  let role = Role {
    kind: "review",
    session: Session {
      id: "worker-session",
      task: Some(Task { repo_path: Some(REPO), task_type: "implement" }),
    },
    overlay: None,
    chain: &[],
    node_body: None,
    host: None,
  };
  assert_eq!(
    block_order(&role),
    [
      "prompts/task_base.md",
      "rust/crates/runtime/tasks/src/review_text.rs:review_rules_text",
      "synthetic/contribution",
      "goal",
    ]
  );
}

/// A verify task's contract, then the contributions and the Goal block.
#[test]
#[ignore = "integration"]
fn verify_blocks_follow_the_verify_contract_then_the_goal() {
  let role = Role {
    kind: "work",
    session: Session {
      id: "worker-session",
      task: Some(Task { repo_path: Some(REPO), task_type: "verify" }),
    },
    overlay: None,
    chain: &[],
    node_body: None,
    host: None,
  };
  assert_eq!(
    block_order(&role),
    ["prompts/task_base.md", "prompts/verify.md", "synthetic/contribution", "goal"]
  );
}

/// A cold-read run's managed instructions are one block: the cold-reader contract, with no contribution or Goal block.
#[test]
#[ignore = "integration"]
fn cold_read_blocks_are_the_cold_reader_contract_alone() {
  let role = Role {
    kind: "work",
    session: Session {
      id: "worker-session",
      task: Some(Task { repo_path: None, task_type: "cold-read" }),
    },
    overlay: None,
    chain: &[],
    node_body: None,
    host: None,
  };
  assert_eq!(block_order(&role), ["prompts/cold_read.md"]);
}

/// A snapshot of two blocks, the stored form of which every damaged copy below starts from.
fn stored_snapshot() -> PromptSnapshot {
  let segment = |text: &str, path: &str| RuleSegment {
    text: text.to_string(),
    sources: vec![PromptSource {
      scope: SCOPE_BASE.to_string(),
      source_ref: path.to_string(),
      source_session_id: None,
    }],
    delivery: DELIVERY_FULL.to_string(),
  };
  assemble_snapshot(&[
    segment("First block.", "prompts/a.md"),
    segment("Second block.", "prompts/b.md"),
  ])
}

fn with_field(value: &Value, key: &str, replacement: Value) -> Value {
  let mut changed = value.clone();
  changed[key] = replacement;
  changed
}

fn load_error(value: &Value) -> String {
  PromptSnapshot::from_json_dict(value).expect_err("the damaged snapshot must not load").to_string()
}

#[test]
fn a_stored_snapshot_loads_back_unchanged() {
  let snapshot = stored_snapshot();
  assert_eq!(
    PromptSnapshot::from_json_dict(&snapshot.to_json_dict()).expect("the stored form loads"),
    snapshot
  );
}

#[test]
fn a_stored_prompt_hash_that_is_not_the_content_hash_is_refused() {
  let damaged = with_field(&stored_snapshot().to_json_dict(), "prompt_hash", json!("0".repeat(64)));
  let error = load_error(&damaged);
  assert!(error.starts_with("stored prompt snapshot hash mismatch"), "{error}");
}

#[test]
fn a_stored_char_count_that_is_not_the_measured_count_is_refused() {
  let snapshot = stored_snapshot();
  let damaged =
    with_field(&snapshot.to_json_dict(), "char_count", json!(snapshot.char_count() + 1));
  let error = load_error(&damaged);
  assert!(error.starts_with("stored prompt snapshot char_count mismatch"), "{error}");
}

#[test]
fn a_stored_body_ref_that_does_not_hash_its_block_is_refused() {
  let mut snapshot = stored_snapshot();
  snapshot.blocks[0].body_ref = "1".repeat(64);
  // The stored hash is recomputed over the damaged refs, so only the body-ref check can refuse this copy.
  let error = load_error(&snapshot.to_json_dict());
  assert!(error.starts_with("stored prompt snapshot body_ref mismatch"), "{error}");
}
