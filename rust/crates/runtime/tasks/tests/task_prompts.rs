//! The task-tree prompt contract over a real store: one assembler at every depth, inherited subtree rules without
//! ancestor node-rule or sibling leakage, the prompts a reparent keeps, the overlay states of a launch, and the
//! historical run context.
//!
//! Each test builds a task tree in its own temporary home and reads it through `charliebot_store`. The prompt
//! references are written the way the store's prompt-change path writes them. No agent CLI and no server starts.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CharlieBotConfig, PathsConfig, Sections, ServerConfig,
  TelegramConfig, UiConfig,
};
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{
  ColdReadSpec, SessionMetadata, TaskApprover, TaskProfile, TaskSpec, TaskType, UtcDateTime,
};
use charliebot_store::run_records::SNAPSHOT_FILENAME;
use charliebot_store::{
  AccountLabelKeeper, AnchorFieldReconciler, CreateTask, EmptyRuntimeEventHooks, PatchTask,
  RunRecord, SequenceArchiveHook, SequenceBindingMover, SequenceListingFields, Store,
  StoreHookFuture, StoreHooks, StoreResult, StructuralBlockers, TaskCaller,
};
use charliebot_tasks::prompts::{
  CoherentSnapshot, PARENT_GOAL_LABEL, PromptEnv, PromptSnapshot, RuleInputs, SessionGoals,
  assemble_coherent_snapshot, assemble_snapshot, build_segments, capture_prompt_chain,
  capture_session_goals, prompt_task_type, read_run_context, resolve_launch_overlay,
};
use charliebot_tasks::review_text;
use charliebot_tasks::spawner_prompt::{SHARED_RULES_SECTION, WORKER_RUNTIME_GUARDS_SECTION};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const BACKEND_ID: &str = "golden";
/// The own Goal line of a manager that stores no Goal: the not-set state and the `web status set` that stores it.
const MANAGER_GOAL_NOT_SET: &str = "This session's Goal: not set — store it in this turn with `charliebot web status \
                                    set`, as one sentence with the result and the completion condition";

struct NoHooks;

impl AccountLabelKeeper for NoHooks {
  fn record_account_label(
    &self,
    _meta: &mut SessionMetadata,
    _label: Option<&str>,
  ) -> StoreResult<bool> {
    Ok(false)
  }

  fn account_label(&self, _meta: &SessionMetadata) -> Option<String> {
    None
  }
}

impl AnchorFieldReconciler for NoHooks {
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
    attempted.cc_session_id = disk.cc_session_id.clone();
    attempted.cc_session_started_at = disk.cc_session_started_at;
    attempted.native_backend = disk.native_backend.clone();
    Ok(())
  }
}

impl SequenceArchiveHook for NoHooks {
  fn on_archive<'a>(&'a self, _session_id: &'a str) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

impl SequenceBindingMover for NoHooks {
  fn move_bindings<'a>(
    &'a self,
    _source_session_id: &'a str,
    _new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool> {
    Box::pin(async { Ok(false) })
  }
}

impl SequenceListingFields for NoHooks {
  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    Ok(HashMap::new())
  }

  fn sequence_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, String>> {
    Ok(HashMap::new())
  }

  fn view_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
    Ok(HashMap::new())
  }
}

fn config(home: &Path) -> CharlieBotConfig {
  CharlieBotConfig {
    charliebot_home: home.to_path_buf(),
    headless_chrome_bin: "/bin/false".to_string(),
    timezone: "UTC".to_string(),
    server: ServerConfig {
      host: "127.0.0.1".to_string(),
      port: 18651,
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
    },
    backends: BackendsConfig {
      entries: Default::default(),
      pools: charliebot_tasks::test_support::recovery_support::rotation_pools(vec![
        BACKEND_ID.to_string(),
      ])
      .0,
      calls: charliebot_tasks::test_support::recovery_support::rotation_pools(vec![
        BACKEND_ID.to_string(),
      ])
      .1,
      routing: None,
      options: vec![backend_option(None)],
    },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    telegram: TelegramConfig { chat_id: None },
    remote_run: charliebot_core::config::RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: charliebot_core::accounts::AccountsConfig::default(),
    sections: Sections::default(),
  }
}

fn backend_option(prompt_overlay: Option<&str>) -> BackendOption {
  BackendOption {
    id: BACKEND_ID.to_string(),
    label: "Golden".to_string(),
    model: "golden-model".to_string(),
    prompt_overlay: prompt_overlay.map(String::from),
    billing: None,
    backend_type: "codex".to_string(),
    type_fields: serde_yaml::Mapping::new(),
    visible: true,
  }
}

/// A store over a temporary home, with the repository checkout the prompt templates come from.
struct Harness {
  _home: TempDir,
  cfg: CharlieBotConfig,
  registry: RuntimeHooks,
  store: Store,
  checkout: PathBuf,
  repo_root: RepoRoot,
}

/// The ids of the three-level tree every tree test builds.
struct Tree {
  root: String,
  mid: String,
  low: String,
  worker1: String,
}

impl Harness {
  fn new() -> Self {
    let home = tempfile::tempdir().expect("temp home");
    let cfg = config(home.path());
    let mut registry = RuntimeHooks::new();
    charliebot_tasks::test_support::empty_memory::register(&mut registry)
      .expect("the memory entries reader registers");
    registry
      .install_package("charliebot.web_reply", charliebot_web_reply::register)
      .expect("web_reply registers");
    let hooks = StoreHooks {
      account_labels: Some(Arc::new(NoHooks)),
      anchor_reconciler: Some(Arc::new(NoHooks)),
      sequence_listing: Some(Arc::new(NoHooks)),
      sequence_archive: Some(Arc::new(NoHooks)),
      sequence_binding_mover: Some(Arc::new(NoHooks)),
      runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
    };
    let store = Store::new(cfg.clone(), registry.metadata_slots(), hooks)
      .expect("store opens over the temp home");
    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("repo root")
      .to_path_buf();
    let repo_root =
      RepoRoot::new(Some(checkout.as_os_str().to_os_string())).expect("repo root is valid");
    Self { _home: home, cfg, registry, store, checkout, repo_root }
  }

  /// Opens a store over the same home. Its metadata cache starts empty, so it reads the files this harness wrote.
  fn reopen_store(&mut self) {
    let hooks = StoreHooks {
      account_labels: Some(Arc::new(NoHooks)),
      anchor_reconciler: Some(Arc::new(NoHooks)),
      sequence_listing: Some(Arc::new(NoHooks)),
      sequence_archive: Some(Arc::new(NoHooks)),
      sequence_binding_mover: Some(Arc::new(NoHooks)),
      runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
    };
    self.store =
      Store::new(self.cfg.clone(), self.registry.metadata_slots(), hooks).expect("store reopens");
  }

  fn env(&self) -> PromptEnv<'_> {
    PromptEnv { cfg: &self.cfg, registry: &self.registry, checkout: &self.repo_root }
  }

  async fn node(
    &self,
    request_id: &str,
    parent: Option<&str>,
    profile: TaskProfile,
    task: Option<TaskSpec>,
    name: &str,
  ) -> SessionMetadata {
    let request = CreateTask {
      request_id: request_id.to_string(),
      task_parent_id: parent.map(String::from),
      profile,
      task,
      name: Some(name.to_string()),
      backend: Some(BACKEND_ID.to_string()),
      group: None,
      session_id: None,
    };
    self
      .store
      .create_task(request, TaskCaller::Operator, Map::new())
      .await
      .expect("task node is created")
  }

  async fn tree(&self) -> Tree {
    let root = self.node("root", None, TaskProfile::Manager, None, "Root").await;
    let mid = self.node("mid", Some(&root.id), TaskProfile::Manager, None, "Mid").await;
    let low = self.node("low", Some(&mid.id), TaskProfile::Manager, None, "Low").await;
    let worker1 = self
      .node(
        "w1",
        Some(&low.id),
        TaskProfile::Worker,
        Some(worker_task("worker goal", Some("/tmp/repo-w"))),
        "W1",
      )
      .await;
    // The sibling's goal must never reach the worker's instructions.
    self
      .node("w2", Some(&low.id), TaskProfile::Worker, Some(worker_task("sibling goal", None)), "W2")
      .await;
    Tree { root: root.id, mid: mid.id, low: low.id, worker1: worker1.id }
  }

  /// Stores the bodies, then writes the node's refs into its metadata file. The refs have no store writer yet, so the
  /// file is written directly and the store is reopened, which drops the metadata cache that held the old copy.
  async fn set_refs(&mut self, session_id: &str, subtree: Option<&str>, node: Option<&str>) {
    let mut meta =
      self.store.load_meta(session_id).await.expect("metadata reads").expect("the node exists");
    meta.subtree_prompt_ref =
      subtree.map(|body| self.store.store_prompt_body(body).expect("body stores"));
    meta.node_prompt_ref =
      node.map(|body| self.store.store_prompt_body(body).expect("body stores"));
    fs::write(
      self.store.metadata_path(session_id),
      meta.to_json_string(&self.registry.metadata_slots(), true),
    )
    .expect("metadata writes");
    self.reopen_store();
  }

  /// Stores the session's status Goal the way `charliebot web status set` does, then reopens the store so the next
  /// read sees it.
  async fn set_goal(&mut self, session_id: &str, goal: &str) {
    let mut meta =
      self.store.load_meta(session_id).await.expect("metadata reads").expect("the node exists");
    meta.set_extra("web_status", json!({"goal": goal, "now": null, "waiting": []}));
    fs::write(
      self.store.metadata_path(session_id),
      meta.to_json_string(&self.registry.metadata_slots(), true),
    )
    .expect("metadata writes");
    self.reopen_store();
  }

  /// The snapshot a launch of `kind` for `session_id` would assemble, with the chain and the Goals captured under the
  /// lock.
  async fn snapshot_for(&self, session_id: &str, kind: &str) -> PromptSnapshot {
    let guard = self.store.control_lock().await;
    let meta =
      self.store.load_meta(session_id).await.expect("metadata reads").expect("the node exists");
    let (chain, node_ref) =
      capture_prompt_chain(&self.store, &guard, &meta).await.expect("chain captures");
    let goals =
      capture_session_goals(&self.store, &self.registry, &meta).await.expect("goals capture");
    drop(guard);
    let inputs =
      RuleInputs { overlay: None, chain: &chain, node_ref: node_ref.as_deref(), goals: &goals };
    let (segments, _overlay_error) =
      build_segments(&self.env(), &meta, kind, &inputs).expect("segments build");
    assemble_snapshot(&segments)
  }
}

fn worker_task(goal: &str, repo_path: Option<&str>) -> TaskSpec {
  TaskSpec {
    goal: goal.to_string(),
    repo_path: repo_path.map(String::from),
    base_branch: None,
    task_type: None,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

fn sources_of(snapshot: &PromptSnapshot) -> Vec<(String, String, Option<String>)> {
  snapshot
    .blocks
    .iter()
    .flat_map(|block| block.sources.iter())
    .map(|source| {
      (source.scope.clone(), source.source_ref.clone(), source.source_session_id.clone())
    })
    .collect()
}

fn refs_of(snapshot: &PromptSnapshot) -> Vec<String> {
  sources_of(snapshot).into_iter().map(|(_, source_ref, _)| source_ref).collect()
}

fn has_ref(snapshot: &PromptSnapshot, reference: &str) -> bool {
  refs_of(snapshot).iter().any(|source_ref| source_ref == reference)
}

fn position(snapshot: &PromptSnapshot, reference: &str) -> usize {
  refs_of(snapshot)
    .iter()
    .position(|source_ref| source_ref == reference)
    .expect("the reference is in the snapshot")
}

/// The session memo is the session's own file, not a rule source: writing it changes no prompt block and starts no
/// context reset.
#[tokio::test]
#[ignore = "integration"]
async fn writing_the_session_memo_leaves_the_prompt_hash_unchanged() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let session_dir = harness.cfg.sessions_dir().join(&tree.root);
  let before = harness.snapshot_for(&tree.root, "manager_turn").await;

  fs::write(charliebot_store::layout::memo_path(&session_dir), "agreement: the memo holds it\n")
    .expect("the memo writes");
  let after = harness.snapshot_for(&tree.root, "manager_turn").await;

  assert_eq!(after.prompt_hash(), before.prompt_hash());
}

#[tokio::test]
#[ignore = "integration"]
async fn manager_template_is_identical_at_every_depth_with_no_pm_load() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let mut built = Vec::new();
  for id in [&tree.root, &tree.mid, &tree.low] {
    built.push(harness.snapshot_for(id, "manager_turn").await);
  }
  for snapshot in &built {
    assert!(has_ref(snapshot, "prompts/task_manager.md"));
    assert!(has_ref(snapshot, "prompts/task_base.md"));
    assert!(!snapshot.instructions_text().contains("PM identity"));
  }
  // Every block before the goal block is the same at every depth. The goal block names each session's own Goal, and a
  // child also names its parent's, so it differs by depth.
  let template_len = built[0].blocks.len() - 1;
  assert_eq!(built[1].blocks[..template_len], built[0].blocks[..template_len]);
  assert_eq!(built[2].blocks[..template_len], built[0].blocks[..template_len]);
  assert_ne!(built[1].blocks.last(), built[0].blocks.last());
}

#[tokio::test]
#[ignore = "integration"]
async fn manager_prompt_carries_the_shared_master_rules_in_order() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let snapshot = harness.snapshot_for(&tree.root, "manager_turn").await;
  assert!(position(&snapshot, "prompts/task_base.md") < position(&snapshot, "prompts/master.md"));
  assert!(
    position(&snapshot, "prompts/master.md") < position(&snapshot, "prompts/task_manager.md")
  );
  assert_eq!(
    position(&snapshot, "prompts/manager_workflows.md"),
    position(&snapshot, "prompts/master.md") + 1
  );
  let joined = snapshot.instructions_text();
  assert!(joined.contains("Every repository write goes to a worker through `charliebot delegate`"));
  for filename in ["master.md", "manager_workflows.md"] {
    let text =
      fs::read_to_string(harness.checkout.join("prompts").join(filename)).expect("template reads");
    let headings = text.lines().filter(|line| line.starts_with("## "));
    for line in headings {
      assert!(joined.contains(line), "{line}");
    }
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn default_empty_local_rules_launch_cleanly() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  for id in [&tree.root, &tree.worker1] {
    let meta = harness.store.load_meta(id).await.expect("metadata reads").expect("the node exists");
    assert!(meta.subtree_prompt_ref.is_none() && meta.node_prompt_ref.is_none());
    let snapshot = harness.snapshot_for(id, "manager_turn").await;
    assert!(!snapshot.blocks.is_empty());
    assert!(
      sources_of(&snapshot).iter().all(|(scope, _, _)| scope != "subtree" && scope != "node")
    );
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_kinds_get_their_applicable_contracts() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  for kind in ["work", "review", "iteration", "scheduled_step"] {
    let snapshot = harness.snapshot_for(&tree.worker1, kind).await;
    assert!(has_ref(&snapshot, "prompts/task_base.md"), "{kind}");
    if kind == "review" {
      assert!(
        has_ref(&snapshot, "rust/crates/runtime/tasks/src/review_text.rs:review_rules_text"),
        "{kind}"
      );
    } else {
      assert!(has_ref(&snapshot, "prompts/worker.md"), "{kind}");
    }
    assert!(!has_ref(&snapshot, "prompts/verify.md"), "{kind}");
    assert_eq!(
      snapshot.instructions_text().contains(review_text::REVIEW_WRITE_RULE),
      kind == "review",
      "{kind}"
    );
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn the_base_contract_splits_by_run_role() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  // A manager edits no repository, so its base carries no coding principles and no worker guards; it alone carries
  // the browser-login watch. A worker and a reviewer carry the coding principles. Every role carries the schema rule
  // and the shared runtime rules.
  let manager = harness.snapshot_for(&tree.root, "manager_turn").await.instructions_text();
  assert!(
    !has_heading(&manager, "Coding Principles") && has_heading(&manager, "Browser Login Watch")
  );
  assert!(has_heading(&manager, "Runtime Guards") && has_heading(&manager, "Minimal Schema"));
  for kind in ["work", "review"] {
    let worker = harness.snapshot_for(&tree.worker1, kind).await.instructions_text();
    assert!(
      has_heading(&worker, "Coding Principles") && !has_heading(&worker, "Browser Login Watch"),
      "{kind}"
    );
    assert!(
      has_heading(&worker, "Minimal Schema") && has_heading(&worker, "Runtime Guards"),
      "{kind}"
    );
  }
}

/// Whether the text has a line that is the level-2 heading `title`.
fn has_heading(text: &str, title: &str) -> bool {
  text.lines().any(|line| line == format!("## {title}"))
}

#[tokio::test]
#[ignore = "integration"]
async fn verify_task_gets_the_verify_contract() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let verify = harness
    .node(
      "verify-leaf",
      Some(&tree.low),
      TaskProfile::Worker,
      Some(TaskSpec {
        goal: "verify goal".to_string(),
        repo_path: None,
        base_branch: None,
        task_type: Some(TaskType::Verify),
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::User,
        improve_host: None,
        needs_images: false,
        force_push_branch: None,
      }),
      "V",
    )
    .await;
  let snapshot = harness.snapshot_for(&verify.id, "work").await;
  assert!(has_ref(&snapshot, "prompts/verify.md"));
  assert!(!has_ref(&snapshot, "prompts/worker.md"));
}

#[test]
fn type_less_task_renders_the_implement_contract() {
  assert_eq!(prompt_task_type(None), TaskType::Implement);
  assert_eq!(prompt_task_type(Some(&worker_task("sweep", None))), TaskType::Implement);
  let quick = TaskSpec {
    goal: "bump".to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(TaskType::QuickEdit),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  assert_eq!(prompt_task_type(Some(&quick)), TaskType::QuickEdit);
}

/// The harness promises a reviewer exactly when the after-run branch spawns one: its workflow sections end with the
/// implement STOP section only for a task that `reviewer_run_follows` sends to review.
#[test]
fn harness_sections_and_after_run_branch_agree_on_reviewer_presence() {
  let typed = |task_type: Option<TaskType>| TaskSpec {
    goal: "goal".to_string(),
    repo_path: Some("/tmp/repo".to_string()),
    base_branch: None,
    task_type,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let cases: [(&str, Option<TaskSpec>, bool); 6] = [
    ("no task record", None, true),
    ("type-less record", Some(typed(None)), false),
    ("implement", Some(typed(Some(TaskType::Implement))), true),
    ("quick-edit", Some(typed(Some(TaskType::QuickEdit))), false),
    ("script-run", Some(typed(Some(TaskType::ScriptRun))), false),
    ("verify", Some(typed(Some(TaskType::Verify))), false),
  ];
  for (name, task, reviewer) in cases {
    assert_eq!(charliebot_tasks::prompts::reviewer_run_follows(task.as_ref()), reviewer, "{name}");
    let ends_with_implement_stop =
      charliebot_tasks::spawner_prompt::task_workflow_sections(task.as_ref())
        .is_some_and(|sections| sections.last() == Some(&"workflow_implement"));
    assert_eq!(ends_with_implement_stop, reviewer, "{name}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn type_less_work_harness_states_the_no_reviewer_contract() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let snapshot = harness.snapshot_for(&tree.worker1, "work").await;
  let worker = worker_block(&snapshot);
  assert!(!worker.contains("A reviewer will handle that"), "{worker}");
  assert!(worker.contains("No reviewer run follows this run."), "{worker}");
  assert!(
    worker.contains("stop after your commit and report the commit and its branch"),
    "{worker}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn implement_work_harness_keeps_the_reviewer_stop_line() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let implement = TaskSpec {
    goal: "implement goal".to_string(),
    repo_path: Some("/tmp/repo-w".to_string()),
    base_branch: None,
    task_type: Some(TaskType::Implement),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let leaf =
    harness.node("w-implement", Some(&tree.low), TaskProfile::Worker, Some(implement), "WI").await;
  let snapshot = harness.snapshot_for(&leaf.id, "work").await;
  let sections = charliebot_tasks::spawner_prompt::load_worker_prompt_sections(&harness.repo_root)
    .expect("worker sections");
  let implement_section = sections["workflow_implement"].trim();
  assert!(!implement_section.is_empty());
  let worker = worker_block(&snapshot);
  assert!(worker.contains(implement_section), "{worker}");
  assert!(!worker.contains(sections["workflow_no_reviewer"].trim()), "{worker}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_script_run_that_lists_a_test_condition_gets_the_test_conditions_rule() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let rule = charliebot_tasks::spawner_prompt::load_worker_prompt_sections(&harness.repo_root)
    .expect("worker sections")[charliebot_tasks::spawner_prompt::TEST_CONDITIONS_SECTION]
    .trim()
    .to_string();
  // The request ids give both sessions ids outside the short half (`prompts/short_rules.rs`), so both read `worker.md`,
  // the file `rule` comes from.
  let listed =
    script_run_task("## Goal\n\nRun.\n\n## Test Conditions\n\n- timeout of 30 seconds | own\n");
  let listed = harness
    .node("w-listed-condition", Some(&tree.low), TaskProfile::Worker, Some(listed), "WL")
    .await;
  let none = script_run_task("## Goal\n\nRun.\n\n## Test Conditions\n\n- (none)\n");
  let none = harness
    .node("w-without-conditions", Some(&tree.low), TaskProfile::Worker, Some(none), "WN")
    .await;
  assert!(harness.snapshot_for(&listed.id, "work").await.instructions_text().contains(&rule));
  assert!(!harness.snapshot_for(&none.id, "work").await.instructions_text().contains(&rule));
}

/// A script-run task with no repo, whose spec is `goal`.
fn script_run_task(goal: &str) -> TaskSpec {
  TaskSpec { task_type: Some(TaskType::ScriptRun), ..worker_task(goal, None) }
}

/// The repo task of each type this test renders: a repo is set, so the repo workflow applies.
fn repo_task(task_type: Option<TaskType>) -> TaskSpec {
  TaskSpec {
    goal: "goal".to_string(),
    repo_path: Some("/tmp/repo".to_string()),
    base_branch: None,
    task_type,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

/// Every work contract that may push its task branch carries the origin-push rule once: implement, quick-edit, and the
/// type-less implement that no reviewer follows.
#[test]
fn origin_push_rule_renders_once_in_every_pushing_work_contract() {
  let checkout = RepoRoot::new(Some(
    Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("repo root")
      .as_os_str()
      .to_os_string(),
  ))
  .expect("repo root is valid");
  let sections = charliebot_tasks::spawner_prompt::load_worker_prompt_sections(&checkout)
    .expect("worker sections");
  let rule = sections["workflow_origin_push"].trim();
  assert!(!rule.is_empty());
  let cases = [
    ("implement", Some(repo_task(Some(TaskType::Implement)))),
    ("quick-edit", Some(repo_task(Some(TaskType::QuickEdit)))),
    ("type-less implement without a reviewer", Some(repo_task(None))),
  ];
  for (name, spec) in cases {
    let ids = charliebot_tasks::spawner_prompt::task_workflow_sections(spec.as_ref())
      .unwrap_or_else(|| panic!("{name} renders workflow sections"));
    assert!(ids.contains(&"workflow_origin_push"), "{name}: {ids:?}");
    let rendered: String =
      ids.iter().map(|id| sections[*id].as_str()).collect::<Vec<_>>().join("\n");
    assert_eq!(rendered.matches(rule).count(), 1, "{name}");
  }
}

/// The origin-push rule renders in a repo workflow exactly where the push guard admits a work run's branch push, for
/// every task type that has a workflow. A script-run task pushes nothing, so its contract never asks for one.
#[test]
fn origin_push_rule_follows_the_push_guard_for_every_task_type() {
  let task_types =
    [None, Some(TaskType::Implement), Some(TaskType::QuickEdit), Some(TaskType::ScriptRun)];
  for task_type in task_types {
    let spec = repo_task(task_type);
    let ids = charliebot_tasks::spawner_prompt::workflow_rule_section_ids(Some(&spec), false)
      .unwrap_or_else(|error| panic!("{task_type:?} renders workflow sections: {error}"));
    let renders = ids.contains(&"workflow_origin_push");
    assert_eq!(
      renders,
      charliebot_tasks::push_guard::task_type_allows_branch_push(task_type),
      "{task_type:?}"
    );
  }
  let script_run = charliebot_tasks::spawner_prompt::task_workflow_sections(Some(&repo_task(
    Some(TaskType::ScriptRun),
  )))
  .expect("a script-run task renders workflow sections");
  assert!(!script_run.contains(&"workflow_origin_push"), "{script_run:?}");
}

/// The units of one section of a template: each level-two heading and each top-level bullet opens a unit, and the lines
/// under it, indented or unbulleted, belong to that unit.
fn rule_units(section: &str) -> Vec<String> {
  let mut units: Vec<String> = Vec::new();
  for line in section.lines() {
    if units.is_empty() || line.starts_with("## ") || line.starts_with("- ") {
      units.push(String::new());
    }
    let unit = units.last_mut().expect("a unit is open");
    if !unit.is_empty() {
      unit.push('\n');
    }
    unit.push_str(line);
  }
  units.into_iter().map(|unit| unit.trim().to_string()).filter(|unit| !unit.is_empty()).collect()
}

/// The repository checkout that holds this test's prompt templates.
fn repo_checkout() -> RepoRoot {
  let checkout =
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root").to_path_buf();
  RepoRoot::new(Some(checkout.into_os_string())).expect("repo root is valid")
}

/// The instructions a launch of `kind` assembles for `meta` from the checkout, with no host supplement and no store.
fn assembled_instructions(meta: &SessionMetadata, kind: &str) -> String {
  assembled_instructions_from(&repo_checkout(), meta, kind).expect("the prompt assembles")
}

/// The instructions a launch of `kind` assembles for `meta` from `checkout`, or the error that stops the launch.
fn assembled_instructions_from(
  checkout: &RepoRoot,
  meta: &SessionMetadata,
  kind: &str,
) -> anyhow::Result<String> {
  let home = tempfile::tempdir().expect("temp home");
  let cfg = config(home.path());
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  let env = PromptEnv { cfg: &cfg, registry: &registry, checkout };
  let goals = SessionGoals::default();
  let inputs = RuleInputs { overlay: None, chain: &[], node_ref: None, goals: &goals };
  let (segments, _overlay_error) = build_segments(&env, meta, kind, &inputs)?;
  Ok(assemble_snapshot(&segments).instructions_text())
}

/// Each shared rule of `prompts/task_base.md` renders once in the manager's prompt and once in the worker's, and each
/// worker-only rule renders once, in the worker's prompt alone.
#[test]
fn shared_rules_render_once_per_role_and_worker_rules_only_in_the_worker() {
  let checkout = RepoRoot::new(Some(
    Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("repo root")
      .as_os_str()
      .to_os_string(),
  ))
  .expect("repo root is valid");
  let sections = charliebot_tasks::spawner_prompt::load_worker_prompt_sections(&checkout)
    .expect("worker sections");
  let shared = rule_units(&sections[SHARED_RULES_SECTION]);
  let worker_only = rule_units(&sections[WORKER_RUNTIME_GUARDS_SECTION]);
  assert!(!shared.is_empty() && !worker_only.is_empty());

  let manager_meta = SessionMetadata::new("manager-session", "Manager", TaskProfile::Manager);
  let mut worker_meta = SessionMetadata::new("worker-session", "Worker", TaskProfile::Worker);
  worker_meta.task = Some(repo_task(Some(TaskType::Implement)));
  let manager = assembled_instructions(&manager_meta, "manager_turn");
  let worker = assembled_instructions(&worker_meta, "work");

  for unit in &shared {
    assert_eq!(manager.matches(unit.as_str()).count(), 1, "manager: {unit}");
    assert_eq!(worker.matches(unit.as_str()).count(), 1, "worker: {unit}");
  }
  for unit in &worker_only {
    assert_eq!(worker.matches(unit.as_str()).count(), 1, "worker: {unit}");
    assert_eq!(manager.matches(unit.as_str()).count(), 0, "manager: {unit}");
  }
}

/// A launch reads the prompt documents of its running release. A checkout whose `prompts/task_base.md` lost a required
/// section leaves the text the run starts with unchanged: the release directory supplies it.
#[test]
#[ignore = "integration"]
fn a_run_starts_with_its_release_prompt_text_when_the_checkout_is_elsewhere() {
  let source = repo_checkout();
  let release = tempfile::tempdir().expect("temp release");
  let checkout = tempfile::tempdir().expect("temp checkout");
  for home in [release.path(), checkout.path()] {
    let prompts = home.join("prompts");
    fs::create_dir_all(&prompts).expect("prompts directory");
    for entry in fs::read_dir(source.path().join("prompts")).expect("prompt templates read") {
      let entry = entry.expect("prompt template entry");
      if entry.file_type().expect("entry type").is_file() {
        fs::copy(entry.path(), prompts.join(entry.file_name())).expect("prompt template copies");
      }
    }
  }

  // The checkout moves on: its task base loses the shared rules section.
  let task_base = checkout.path().join("prompts").join("task_base.md");
  let text = fs::read_to_string(&task_base).expect("task base reads");
  let marker = format!("<!-- section: {SHARED_RULES_SECTION} -->");
  assert!(text.contains(&marker), "the template carries the shared rules section");
  fs::write(&task_base, text.replace(&marker, "<!-- section: moved -->"))
    .expect("moved task base writes");

  let checkout_root =
    || RepoRoot::new(Some(checkout.path().as_os_str().to_os_string())).expect("checkout is valid");
  let mut worker_meta = SessionMetadata::new("worker-session", "Worker", TaskProfile::Worker);
  worker_meta.task = Some(repo_task(Some(TaskType::Implement)));
  assert!(
    assembled_instructions_from(&checkout_root(), &worker_meta, "work").is_err(),
    "the moved checkout alone fails the launch"
  );

  let released = checkout_root().with_release_dir(release.path().to_path_buf());
  let instructions = assembled_instructions_from(&released, &worker_meta, "work")
    .expect("the release's prompt assembles");
  let sections = charliebot_tasks::spawner_prompt::load_worker_prompt_sections(&source)
    .expect("worker sections");
  for unit in rule_units(&sections[SHARED_RULES_SECTION]) {
    assert!(instructions.contains(unit.as_str()), "the run starts with the release's rule: {unit}");
  }
}

/// The joined task_base and worker blocks are separate segments; the workflow contract lives in the worker block.
fn worker_block(snapshot: &PromptSnapshot) -> &str {
  snapshot
    .blocks
    .iter()
    .find(|block| block.sources.iter().any(|source| source.source_ref == "prompts/worker.md"))
    .map(|block| block.text.as_str())
    .expect("the worker contract block")
}

#[tokio::test]
#[ignore = "integration"]
async fn three_levels_with_both_scopes_prove_inheritance_and_ordering() {
  let mut harness = Harness::new();
  let tree = harness.tree().await;
  harness.set_refs(&tree.root, Some("root subtree rule"), Some("root node rule")).await;
  harness.set_refs(&tree.mid, Some("mid subtree rule"), Some("mid node rule")).await;
  harness.set_refs(&tree.low, None, Some("low node rule")).await;

  let worker = harness.snapshot_for(&tree.worker1, "work").await;
  let scoped: Vec<(String, Option<String>)> = sources_of(&worker)
    .into_iter()
    .filter(|(scope, _, _)| scope == "subtree" || scope == "node")
    .map(|(scope, _, owner)| (scope, owner))
    .collect();
  assert_eq!(
    scoped,
    [
      ("subtree".to_string(), Some(tree.root.clone())),
      ("subtree".to_string(), Some(tree.mid.clone()))
    ]
  );
  let subtree_texts: Vec<&str> = worker
    .blocks
    .iter()
    .filter(|block| block.sources.iter().any(|source| source.scope == "subtree"))
    .map(|block| block.text.as_str())
    .collect();
  assert_eq!(subtree_texts, ["root subtree rule", "mid subtree rule"]);
  let joined = worker.instructions_text();
  assert!(!joined.contains("root node rule"));
  assert!(!joined.contains("mid node rule"));
  assert!(!joined.contains("sibling goal"));

  let mid = harness.snapshot_for(&tree.mid, "manager_turn").await;
  let mid_scoped: Vec<(String, Option<String>)> = sources_of(&mid)
    .into_iter()
    .filter(|(scope, _, _)| scope == "subtree" || scope == "node")
    .map(|(scope, _, owner)| (scope, owner))
    .collect();
  assert_eq!(
    mid_scoped,
    [
      ("subtree".to_string(), Some(tree.root.clone())),
      ("subtree".to_string(), Some(tree.mid.clone())),
      ("node".to_string(), Some(tree.mid.clone())),
    ]
  );
}

/// The structural guards a reparent reads: no node in these trees holds a pending input or an owed report.
struct NoGuards;

impl StructuralBlockers for NoGuards {
  fn pending_input_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(Vec::new())
  }

  fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(Vec::new())
  }
}

/// An agent reparent keeps each moved session's instructions word for word. The move of `moved` drops the rule of
/// `holder`, which the store carries onto `moved`; the move of `wanderer` drops no rule, and its hash moves only with
/// the parent that its goal block cites.
#[tokio::test]
#[ignore = "integration"]
async fn an_agent_reparent_keeps_each_moved_prompt_word_for_word() {
  let mut harness = Harness::new();
  let caller = harness.node("caller", None, TaskProfile::Manager, None, "Caller").await;
  let holder = harness.node("holder", Some(&caller.id), TaskProfile::Manager, None, "Holder").await;
  let moved = harness.node("moved", Some(&holder.id), TaskProfile::Manager, None, "Moved").await;
  let leaf_task = worker_task("leaf goal", Some("/tmp/repo-leaf"));
  let leaf =
    harness.node("leaf", Some(&moved.id), TaskProfile::Worker, Some(leaf_task), "Leaf").await;
  let target = harness.node("target", Some(&caller.id), TaskProfile::Manager, None, "Target").await;
  let wanderer =
    harness.node("wanderer", Some(&target.id), TaskProfile::Manager, None, "Wanderer").await;
  let spare = harness.node("spare", Some(&caller.id), TaskProfile::Manager, None, "Spare").await;
  harness.set_refs(&caller.id, Some("caller subtree rule"), None).await;
  harness.set_refs(&holder.id, Some("holder subtree rule"), None).await;
  harness.set_refs(&leaf.id, Some("leaf subtree rule"), Some("leaf node rule")).await;
  let agent = || TaskCaller::Agent { session_id: caller.id.clone() };
  let move_under = |parent: &SessionMetadata| PatchTask {
    name: None,
    task_parent_id: Some(Some(parent.id.clone())),
    profile: None,
    task: None,
    subtree_prompt: None,
    node_prompt: None,
    approver: None,
  };

  let moved_before = harness.snapshot_for(&moved.id, "manager_turn").await;
  let leaf_before = harness.snapshot_for(&leaf.id, "work").await;
  harness
    .store
    .patch_task(&moved.id, move_under(&target), agent(), &NoGuards)
    .await
    .expect("the carried move lands");
  let moved_after = harness.snapshot_for(&moved.id, "manager_turn").await;
  let leaf_after = harness.snapshot_for(&leaf.id, "work").await;
  assert_eq!(moved_after.instructions_text(), moved_before.instructions_text());
  assert_eq!(leaf_after.instructions_text(), leaf_before.instructions_text());
  assert!(moved_before.instructions_text().contains("holder subtree rule"));
  let holder_ref =
    harness.store.load_meta(&holder.id).await.unwrap().unwrap().subtree_prompt_ref.unwrap();
  let carried =
    ("subtree".to_string(), format!("prompt_bodies/{holder_ref}.md"), Some(moved.id.clone()));
  assert!(sources_of(&moved_after).contains(&carried));

  let wanderer_before = harness.snapshot_for(&wanderer.id, "manager_turn").await;
  harness
    .store
    .patch_task(&wanderer.id, move_under(&spare), agent(), &NoGuards)
    .await
    .expect("the plain move lands");
  let wanderer_after = harness.snapshot_for(&wanderer.id, "manager_turn").await;
  // Both parents hold no Goal, so the words stay. The goal block cites its parent session, and the hash covers sources,
  // so the new parent starts a fresh native conversation.
  assert_eq!(wanderer_after.instructions_text(), wanderer_before.instructions_text());
  assert_ne!(wanderer_after.prompt_hash(), wanderer_before.prompt_hash());
}

#[tokio::test]
#[ignore = "integration"]
async fn a_project_brief_reaches_its_session_and_every_session_below() {
  let harness = Harness::new();
  let lead = harness.node("lead", None, TaskProfile::Manager, None, "Lead").await;
  let team = harness.node("team", Some(&lead.id), TaskProfile::Manager, None, "Team").await;
  let task = worker_task("leaf goal", Some("/tmp/repo-leaf"));
  let leaf = harness.node("leaf", Some(&team.id), TaskProfile::Worker, Some(task), "Leaf").await;
  let write =
    PatchTask { subtree_prompt: Some(Some("ship on Fridays".to_string())), ..PatchTask::default() };

  harness
    .store
    .patch_task(&lead.id, write, TaskCaller::Agent { session_id: lead.id.clone() }, &NoGuards)
    .await
    .expect("the brief is written");

  let expected = format!("Project brief by project lead {}:", lead.id);
  for (id, kind) in [(&lead.id, "manager_turn"), (&team.id, "manager_turn"), (&leaf.id, "work")] {
    let text = harness.snapshot_for(id, kind).await.instructions_text();
    assert!(text.contains(&expected) && text.contains("ship on Fridays"), "{id}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn manager_prompt_fills_every_token() {
  let harness = Harness::new();
  let root = harness.node("root", None, TaskProfile::Manager, None, "Root").await;
  let snapshot = harness.snapshot_for(&root.id, "manager_turn").await;
  let joined = snapshot.instructions_text();
  assert!(!joined.contains("{{"), "the manager prompt keeps an unfilled template token");
}

#[tokio::test]
#[ignore = "integration"]
async fn overlay_states_of_a_launch_are_judged_and_reported() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let meta =
    harness.store.load_meta(&tree.root).await.expect("metadata reads").expect("the node exists");

  let undeclared = assemble_overlay(&harness, &meta, None).await;
  assert!(!undeclared.declared);
  assert!(undeclared.overlay_error.is_none());

  let none = assemble_overlay(&harness, &meta, Some("none")).await;
  assert!(none.declared);
  assert!(none.overlay_error.is_none());

  let present = assemble_overlay(&harness, &meta, Some("Kimi-K3")).await;
  assert!(present.declared);
  assert!(present.overlay_error.is_none());
  assert!(has_ref(&present.snapshot, "prompts/model_overlays/Kimi-K3.md"));

  let missing = assemble_overlay(&harness, &meta, Some("no-such-overlay")).await;
  assert!(missing.declared);
  assert_eq!(
    missing.overlay_error.as_ref().map(|error| error.class_name()),
    Some("FileNotFoundError")
  );
  assert!(!has_ref(&missing.snapshot, "prompts/model_overlays/no-such-overlay.md"));
  assert_eq!(resolve_launch_overlay(&backend_option(Some("none"))), (None, true));
}

/// The coherent snapshot of a manager launch under `overlay`, as the launch path assembles it.
async fn assemble_overlay(
  harness: &Harness,
  meta: &SessionMetadata,
  overlay: Option<&str>,
) -> CoherentSnapshot {
  let option = backend_option(overlay);
  assemble_coherent_snapshot(&harness.store, &harness.env(), meta, "manager_turn", &option)
    .await
    .expect("the snapshot assembles")
}

/// Registers a run pinned to `task_spec` under the control lock, the way the launch path does.
async fn register_run(harness: &Harness, session_id: &str, run_id: &str, task_spec: Option<&str>) {
  let run: RunRecord =
    serde_json::from_value(json!({"id": run_id, "session_id": session_id, "kind": "work"}))
      .expect("a run record");
  let guard = harness.store.control_lock().await;
  harness
    .store
    .register_run_locked(&guard, session_id, run, task_spec)
    .await
    .expect("the run registers");
}

async fn record_snapshot_ref(harness: &Harness, session_id: &str, run_id: &str, path: &Path) {
  let fields: Map<String, Value> = json!({"prompt_snapshot_ref": path.display().to_string()})
    .as_object()
    .cloned()
    .expect("an object");
  harness
    .store
    .record_observation(session_id, run_id, fields)
    .await
    .expect("the snapshot ref records");
}

#[tokio::test]
#[ignore = "integration"]
async fn run_context_returns_the_stored_snapshot() {
  let mut harness = Harness::new();
  let tree = harness.tree().await;
  harness.set_refs(&tree.root, Some("the root subtree rule"), None).await;
  register_run(&harness, &tree.worker1, "ctx-run", Some("pinned spec")).await;
  let snapshot = harness.snapshot_for(&tree.worker1, "work").await;
  let path = harness.store.run_dir(&tree.worker1, "ctx-run").join(SNAPSHOT_FILENAME);
  fs::create_dir_all(path.parent().expect("run directory")).expect("run directory");
  fs::write(&path, serde_json::to_string_pretty(&snapshot.to_json_dict()).expect("json"))
    .expect("snapshot writes");
  record_snapshot_ref(&harness, &tree.worker1, "ctx-run", &path).await;

  let run = harness
    .store
    .read_run_sync(&tree.worker1, "ctx-run")
    .expect("run reads")
    .expect("the run exists");
  let payload =
    read_run_context(&harness.store, &tree.worker1, "ctx-run").expect("the context reads");
  assert_eq!(payload["mode"], "historical");
  assert_eq!(payload["snapshot"]["prompt_hash"], json!(snapshot.prompt_hash()));
  assert_eq!(payload["snapshot"]["char_count"], json!(snapshot.char_count()));
  assert!(payload.get("legacy_prompt").is_none());
  assert_eq!(payload["task_spec"], json!({"ref": run.task_spec_ref, "sha256": run.task_spec_hash}));
  let logs: Vec<&str> =
    payload["logs"].as_object().expect("logs").keys().map(String::as_str).collect();
  assert_eq!(logs, ["raw_log_ref", "events_ref", "result_ref"]);
  assert_eq!(
    read_run_context(&harness.store, &tree.worker1, "ctx-run").expect("reads again"),
    payload
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn corrupt_new_snapshot_is_an_error() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  register_run(&harness, &tree.worker1, "corrupt-snapshot", None).await;
  let path = harness.store.run_dir(&tree.worker1, "corrupt-snapshot").join(SNAPSHOT_FILENAME);
  fs::create_dir_all(path.parent().expect("run directory")).expect("run directory");
  fs::write(&path, "not json at all").expect("snapshot writes");
  record_snapshot_ref(&harness, &tree.worker1, "corrupt-snapshot", &path).await;

  let error = read_run_context(&harness.store, &tree.worker1, "corrupt-snapshot")
    .expect_err("a corrupt snapshot fails");
  assert_eq!(error.status, 500);
  assert_eq!(
    error.detail,
    format!(
      "stored prompt snapshot unreadable at {}: expected ident at line 1 column 2",
      path.display()
    )
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn unknown_run_is_a_404_with_the_task_text() {
  let harness = Harness::new();
  let tree = harness.tree().await;
  let error =
    read_run_context(&harness.store, &tree.worker1, "no-such-run").expect_err("the run is missing");
  assert_eq!(error.status, 404);
  assert_eq!(error.detail, format!("run no-such-run not found in task {}", tree.worker1));
}

/// The goal block of a snapshot: the last block, when it carries a goal source.
fn goal_block_text(snapshot: &PromptSnapshot) -> Option<String> {
  let last = snapshot.blocks.last()?;
  last.sources.iter().any(|source| source.scope == "goal").then(|| last.text.clone())
}

fn cold_read_task() -> TaskSpec {
  TaskSpec {
    goal: "read the synthetic page".to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(TaskType::ColdRead),
    keep_worktree: false,
    cold_read: Some(ColdReadSpec {
      page_path: "/synthetic/page.html".to_string(),
      genre: "synthetic".to_string(),
      trigger: "synthetic trigger".to_string(),
    }),
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

/// The goal block closes each role's prompt with the Goals that role reads, `not set` where a side has none; the cold
/// reader carries none; and a Goal change starts a new prompt hash in every prompt that names it.
#[tokio::test]
#[ignore = "integration"]
async fn the_goal_block_closes_each_role_prompt_with_the_goals_it_names() {
  let mut harness = Harness::new();
  let tree = harness.tree().await;
  let cold = harness
    .node("cold", Some(&tree.low), TaskProfile::Worker, Some(cold_read_task()), "Cold")
    .await;
  harness.set_goal(&tree.root, "Root goal").await;
  harness.set_goal(&tree.mid, "Mid goal").await;

  assert_eq!(
    goal_block_text(&harness.snapshot_for(&tree.root, "manager_turn").await).as_deref(),
    Some("This session's Goal: Root goal"),
    "the root has no parent line"
  );
  assert_eq!(
    goal_block_text(&harness.snapshot_for(&tree.mid, "manager_turn").await).as_deref(),
    Some(format!("{PARENT_GOAL_LABEL}: Root goal\nThis session's Goal: Mid goal").as_str())
  );
  assert_eq!(
    goal_block_text(&harness.snapshot_for(&tree.low, "manager_turn").await).as_deref(),
    Some(format!("{PARENT_GOAL_LABEL}: Mid goal\n{MANAGER_GOAL_NOT_SET}").as_str()),
    "the low manager has set no Goal"
  );
  assert_eq!(
    goal_block_text(&harness.snapshot_for(&tree.worker1, "work").await).as_deref(),
    Some(format!("{PARENT_GOAL_LABEL}: not set\nThis session's Goal: worker goal").as_str()),
    "a worker's own Goal comes from its task text"
  );
  let cold_snapshot = harness.snapshot_for(&cold.id, "work").await;
  assert!(goal_block_text(&cold_snapshot).is_none(), "a cold reader carries no goal block");
  assert!(
    cold_snapshot
      .blocks
      .iter()
      .all(|block| block.sources.iter().all(|source| source.scope != "goal"))
  );

  let root_before = harness.snapshot_for(&tree.root, "manager_turn").await.prompt_hash();
  let mid_before = harness.snapshot_for(&tree.mid, "manager_turn").await.prompt_hash();
  let low_before = harness.snapshot_for(&tree.low, "manager_turn").await.prompt_hash();
  let worker_before = harness.snapshot_for(&tree.worker1, "work").await.prompt_hash();

  harness.set_goal(&tree.mid, "Mid goal, revised").await;
  assert_ne!(
    harness.snapshot_for(&tree.mid, "manager_turn").await.prompt_hash(),
    mid_before,
    "own Goal"
  );
  assert_ne!(
    harness.snapshot_for(&tree.low, "manager_turn").await.prompt_hash(),
    low_before,
    "parent Goal"
  );
  assert_eq!(
    harness.snapshot_for(&tree.root, "manager_turn").await.prompt_hash(),
    root_before,
    "unrelated Goal"
  );
  assert_eq!(
    harness.snapshot_for(&tree.worker1, "work").await.prompt_hash(),
    worker_before,
    "unrelated Goal"
  );

  harness.set_goal(&tree.low, "Low goal").await;
  assert_ne!(
    harness.snapshot_for(&tree.worker1, "work").await.prompt_hash(),
    worker_before,
    "worker's parent Goal"
  );
}

/// A parent whose stored status does not parse degrades its Goal to none instead of failing the child's capture: the
/// failure is logged naming the parent, and the child's own Goal still reads.
#[tokio::test]
async fn an_unreadable_parent_status_degrades_the_goal_and_logs_it() {
  let mut harness = Harness::new();
  let tree = harness.tree().await;
  harness.set_goal(&tree.low, "Low goal").await;
  // The corrupt status a direct metadata write leaves: the file parses, the stored status does not.
  let mut meta =
    harness.store.load_meta(&tree.mid).await.expect("metadata reads").expect("the node exists");
  meta.set_extra("web_status", json!({"waiting": ["waiting on pipeline"]}));
  fs::write(
    harness.store.metadata_path(&tree.mid),
    meta.to_json_string(&harness.registry.metadata_slots(), true),
  )
  .expect("metadata writes");
  harness.reopen_store();

  let logs = charliebot_core::test_support::LogCapture::default();
  let _guard = logs.install();
  let meta =
    harness.store.load_meta(&tree.low).await.expect("metadata reads").expect("the node exists");
  let goals =
    capture_session_goals(&harness.store, &harness.registry, &meta).await.expect("goals capture");

  assert_eq!(goals.parent, None, "the corrupt parent's Goal degrades to none");
  assert_eq!(goals.own.as_deref(), Some("Low goal"), "the child's own Goal still reads");
  assert!(logs.text().contains(&tree.mid), "the failure log names the parent: {}", logs.text());
}

/// A session whose own stored status does not parse fails its capture, naming the session.
#[tokio::test]
async fn an_unreadable_own_status_fails_the_goal_capture() {
  let mut harness = Harness::new();
  let tree = harness.tree().await;
  let mut meta =
    harness.store.load_meta(&tree.low).await.expect("metadata reads").expect("the node exists");
  meta.set_extra("web_status", json!({"waiting": ["waiting on pipeline"]}));
  fs::write(
    harness.store.metadata_path(&tree.low),
    meta.to_json_string(&harness.registry.metadata_slots(), true),
  )
  .expect("metadata writes");
  harness.reopen_store();

  let meta =
    harness.store.load_meta(&tree.low).await.expect("metadata reads").expect("the node exists");
  let error = capture_session_goals(&harness.store, &harness.registry, &meta)
    .await
    .expect_err("own status fails");
  assert!(format!("{error:#}").contains(&tree.low), "the failure names the session: {error:#}");
}
