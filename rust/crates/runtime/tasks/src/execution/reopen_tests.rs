//! A worker that a user message reopens: the conversation its next run resumes, the branch it keeps, and the workers
//! that keep today's rules. Most cases close a worker as archived, reopen it, and read the run that follows; the open
//! worker case reads the follow-up run of a worker that no close has ended.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_backends::drivers::{charlie_code, codex};
use charliebot_core::backend_types::{CC_CLAUDE, CHARLIE_CODE, CODEX};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::home::{
  CHARLIE_CODE_HOME_DIR_NAME, CHARLIE_CODE_SESSIONS_DIR_NAME, CODEX_HOME_DIR_NAME,
  CODEX_SESSIONS_DIR_NAME,
};
use charliebot_services::sequence::{
  QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_conclusion::write_run_conclusion;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunRecord};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::reopen::{self, ReopenedCheckout};
use super::worker_run_record;
use crate::handoff::{HandoffSource, SUMMARY_OK};
use crate::land::LANDING_FILE_NAME;
use crate::prompts::PromptSnapshot;
use crate::session_anchors::{
  CONVERSATION_MISSING_RESET_REASON, PROMPT_SNAPSHOT_MISSING_RESET_REASON,
  backend_switch_reset_reason, model_switch_reset_reason,
};
use crate::task_runtime::TaskRuntime;
use crate::test_fixtures;
use crate::test_support::recovery_support::{init_repo_with_origin, synthetic_git};
use crate::test_support::task_runtime_over;

/// The model that the previous run and the reopened option run on.
const MODEL: &str = "claude-fable-5-1";
const PREVIOUS_RUN: &str = "run-previous";
const CURRENT_RUN: &str = "run-current";
/// The Claude conversation that the previous run holds.
const CONVERSATION: &str = "cc-previous";
/// The Codex thread that the previous run holds: its rollout file's name ends with it.
const CODEX_CONVERSATION: &str = "019e1c2a-7b3d-7c4e-9f10-2a3b4c5d6e7f";
const BRANCH: &str = "charliebot/task-old";

fn option(id: &str, model: &str) -> BackendOption {
  option_of(CC_CLAUDE, id, model)
}

/// The option `id` on `model` of the backend type `backend_type`.
fn option_of(backend_type: &str, id: &str, model: &str) -> BackendOption {
  BackendOption {
    id: id.to_string(),
    label: id.to_string(),
    model: model.to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: backend_type.to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  }
}

/// The config.yaml of one option `fable` on `MODEL` of the backend type `backend_type`.
fn option_config(backend_type: &str) -> String {
  format!(
    "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: {backend_type}\n      model: {MODEL}\n"
  )
}

/// A worker dispatched on `repo` for `request_id` that no close has ended.
async fn open_worker(tasks: &TaskRuntime, request_id: &str, repo: &str) -> SessionMetadata {
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    &format!("{request_id}-parent"),
    "fable",
    None,
    "cc-parent",
  )
  .await;
  test_fixtures::dispatched_worker_session(
    features,
    &parent.id,
    request_id,
    "Reopened worker",
    repo,
  )
  .await
}

/// A worker dispatched on `repo` for `request_id`, closed as archived, and reopened by a user message.
async fn closed_then_reopened_worker(
  tasks: &TaskRuntime,
  request_id: &str,
  repo: &str,
) -> SessionMetadata {
  let features = &tasks.features;
  let worker = open_worker(tasks, request_id, repo).await;
  let close = json!({"id": "close-1", "type": "task_closed", "outcome": "archived", "request_id": "close-1-req"});
  let reopen = json!({"id": "reopen-1", "type": "task_reopened", "request_id": "reopen-1-req", "closed_event_id": "close-1"});
  features.store.append_chat_event(&worker.id, close).await.unwrap();
  features.store.append_chat_event(&worker.id, reopen).await.unwrap();
  features.store.get_session(&worker.id).await.unwrap().unwrap()
}

/// The run that the worker's last run was: on the option `fable` and `MODEL`, holding the conversation `conversation`,
/// with its prompt hash recorded under `home`, and on `branch` of `repo` when given.
fn previous_run(
  session_id: &str,
  home: &Path,
  branch: Option<&str>,
  repo: &str,
  conversation: &str,
) -> RunRecord {
  let snapshot = home.join("prompt-snapshot.json");
  fs::write(&snapshot, json!({"prompt_hash": PromptSnapshot::default().prompt_hash()}).to_string())
    .unwrap();
  RunRecord {
    native_session_id: Some(conversation.to_string()),
    prompt_snapshot_ref: Some(snapshot.display().to_string()),
    repo_path: Some(repo.to_string()),
    base_branch: Some("main".to_string()),
    branch_name: branch.map(str::to_string),
    worktree_path: branch.map(|_| home.join("old-worktree").display().to_string()),
    ..worker_run_record(session_id, PREVIOUS_RUN, "fable", Some(MODEL))
  }
}

async fn register_run(tasks: &TaskRuntime, session_id: &str, previous: RunRecord) {
  let guard = tasks.features.store.control_lock().await;
  tasks.features.store.register_run_locked(&guard, session_id, previous, None).await.unwrap();
}

/// The native id and the reset reason of the continuation that a reopened worker's next run gets on `option`. The
/// worker's previous run holds `conversation` under `home`, and its prompt snapshot stays there only when `snapshot`.
async fn reopened_continuation(
  tasks: &TaskRuntime,
  home: &Path,
  option: &BackendOption,
  conversation: &str,
  snapshot: bool,
) -> (Option<String>, Option<String>) {
  let worker = closed_then_reopened_worker(tasks, "reopen-continuation", "/synthetic/repo").await;
  let previous = previous_run(&worker.id, home, Some(BRANCH), "/synthetic/repo", conversation);
  if !snapshot {
    fs::remove_file(home.join("prompt-snapshot.json")).unwrap();
  }
  register_run(tasks, &worker.id, previous).await;
  let facts = tasks.features.store.node_state(&worker.id).unwrap();
  assert!(
    reopen::reopened_worker(&tasks.features, &worker, &facts).unwrap(),
    "the message reopened the worker"
  );
  let current = worker_run_record(&worker.id, CURRENT_RUN, "fable", Some(MODEL));
  let continuation = tasks
    .adapter
    .run_continuation(&worker, &current, option, &PromptSnapshot::default(), &facts, &facts.runs)
    .unwrap()
    .expect("a reopened worker's run continues its previous run");
  (continuation.native_id, continuation.reset_reason)
}

/// The continuation of a reopened Claude worker on `option`, whose previous run's transcript is in the login directory
/// when `transcript`.
async fn claude_continuation(
  option: &BackendOption,
  transcript: bool,
  snapshot: bool,
) -> (Option<String>, Option<String>) {
  let home = tempfile::tempdir().unwrap();
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  if transcript {
    test_fixtures::write_transcript(&login, CONVERSATION);
  }
  let tasks = test_fixtures::claude_tasks(
    &home.path().join("home"),
    &test_fixtures::claude_config(Some(login.as_path())),
  );
  reopened_continuation(&tasks, home.path(), option, CONVERSATION, snapshot).await
}

/// The continuation of a reopened Codex worker on `option`, whose previous run's rollout file is under the Codex home
/// when `transcript`.
async fn codex_continuation(
  option: &BackendOption,
  transcript: bool,
) -> (Option<String>, Option<String>) {
  let home = tempfile::tempdir().unwrap();
  let cli_home = home.path().join("cli-home");
  if transcript {
    let day = cli_home.join(CODEX_HOME_DIR_NAME).join(CODEX_SESSIONS_DIR_NAME).join("2026/12/17");
    fs::create_dir_all(&day).unwrap();
    fs::write(day.join(format!("rollout-2026-12-17T00-00-00-{CODEX_CONVERSATION}.jsonl")), "{}\n")
      .unwrap();
  }
  let host = codex::CodexHost { path: "codex".to_string(), home: cli_home };
  let worker_home = home.path().join("home");
  let features =
    test_fixtures::features_with(&worker_home, &worker_home, &option_config(CODEX), |hooks| {
      codex::register_with_host(hooks, &host)
    });
  let tasks = task_runtime_over(features);
  reopened_continuation(&tasks, home.path(), option, CODEX_CONVERSATION, true).await
}

/// The continuation of a reopened charlie-code worker on `option`, whose previous run's transcript is under the CLI
/// home when `transcript`.
async fn charlie_code_continuation(
  option: &BackendOption,
  transcript: bool,
) -> (Option<String>, Option<String>) {
  let home = tempfile::tempdir().unwrap();
  let cli_home = home.path().join("cli-home");
  if transcript {
    let sessions = cli_home.join(CHARLIE_CODE_HOME_DIR_NAME).join(CHARLIE_CODE_SESSIONS_DIR_NAME);
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join(format!("{CONVERSATION}.json")), "{}").unwrap();
  }
  let host = CliHost { path: "charlie-code".to_string(), home: cli_home };
  let worker_home = home.path().join("home");
  let features = test_fixtures::features_with(
    &worker_home,
    &worker_home,
    &option_config(CHARLIE_CODE),
    |hooks| charlie_code::register_with_host(hooks, host),
  );
  let tasks = task_runtime_over(features);
  reopened_continuation(&tasks, home.path(), option, CONVERSATION, true).await
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_resumes_its_conversation_on_the_same_member() {
  let (native_id, reset) = claude_continuation(&option("fable", MODEL), true, true).await;
  assert_eq!(native_id.as_deref(), Some(CONVERSATION));
  assert_eq!(reset, None);
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_on_another_member_starts_fresh_with_the_handoff_reason() {
  let mut other_login = option("fable-b", MODEL);
  other_login.type_fields.insert("account".into(), "other-login".into());
  let (native_id, reset) = claude_continuation(&other_login, true, true).await;
  assert_eq!(native_id, None);
  assert_eq!(reset.as_deref(), Some(backend_switch_reset_reason("fable", "fable-b").as_str()));
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_on_a_changed_model_starts_fresh_with_the_handoff_reason() {
  let (native_id, reset) =
    claude_continuation(&option("fable", "claude-fable-6"), true, true).await;
  assert_eq!(native_id, None);
  assert_eq!(reset.as_deref(), Some(model_switch_reset_reason(MODEL, "claude-fable-6").as_str()));
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_whose_transcript_is_gone_starts_fresh_with_the_handoff_reason() {
  let (native_id, reset) = claude_continuation(&option("fable", MODEL), false, true).await;
  assert_eq!(native_id, None);
  assert_eq!(reset.as_deref(), Some(CONVERSATION_MISSING_RESET_REASON));
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_whose_prompt_snapshot_is_gone_starts_fresh_from_the_chat() {
  // The transcript is still held, but without the snapshot the run cannot show that its prompt matches, so it starts
  // fresh even though the conversation could be resumed.
  let (native_id, reset) = claude_continuation(&option("fable", MODEL), true, false).await;
  assert_eq!(native_id, None);
  assert_eq!(reset.as_deref(), Some(PROMPT_SNAPSHOT_MISSING_RESET_REASON));
}

/// A worker that no close has ended gets the same fallback: its follow-up run starts fresh from the chat instead of
/// failing on the missing snapshot.
#[ignore = "integration"]
#[tokio::test]
async fn open_worker_whose_prompt_snapshot_is_gone_starts_fresh_from_the_chat() {
  let home = tempfile::tempdir().unwrap();
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  test_fixtures::write_transcript(&login, CONVERSATION);
  let tasks = test_fixtures::claude_tasks(
    &home.path().join("home"),
    &test_fixtures::claude_config(Some(login.as_path())),
  );
  let worker = open_worker(&tasks, "open-snapshot-gone", "/synthetic/repo").await;
  register_run(
    &tasks,
    &worker.id,
    previous_run(&worker.id, home.path(), Some(BRANCH), "/synthetic/repo", CONVERSATION),
  )
  .await;
  fs::remove_file(home.path().join("prompt-snapshot.json")).unwrap();

  let facts = tasks.features.store.node_state(&worker.id).unwrap();
  let current = worker_run_record(&worker.id, CURRENT_RUN, "fable", Some(MODEL));
  let continuation = tasks
    .adapter
    .run_continuation(
      &worker,
      &current,
      &option("fable", MODEL),
      &PromptSnapshot::default(),
      &facts,
      &facts.runs,
    )
    .unwrap()
    .expect("an open worker's follow-up run continues its previous run");
  assert!(continuation.snapshot_missing);
  assert_eq!(continuation.native_id, None);
  assert_eq!(continuation.reset_reason.as_deref(), Some(PROMPT_SNAPSHOT_MISSING_RESET_REASON));
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_codex_worker_resumes_its_thread_while_the_rollout_is_kept() {
  let (native_id, reset) = codex_continuation(&option_of(CODEX, "fable", MODEL), true).await;
  assert_eq!(native_id.as_deref(), Some(CODEX_CONVERSATION));
  assert_eq!(reset, None);
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_codex_worker_whose_rollout_is_gone_starts_fresh_from_the_chat() {
  let (native_id, reset) = codex_continuation(&option_of(CODEX, "fable", MODEL), false).await;
  assert_eq!(native_id, None);
  assert_eq!(reset.as_deref(), Some(CONVERSATION_MISSING_RESET_REASON));
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_charlie_code_worker_resumes_its_session_while_the_transcript_is_kept() {
  let (native_id, reset) =
    charlie_code_continuation(&option_of(CHARLIE_CODE, "fable", MODEL), true).await;
  assert_eq!(native_id.as_deref(), Some(CONVERSATION));
  assert_eq!(reset, None);
}

#[ignore = "integration"]
#[tokio::test]
async fn reopened_charlie_code_worker_whose_transcript_is_gone_starts_fresh_from_the_chat() {
  let (native_id, reset) =
    charlie_code_continuation(&option_of(CHARLIE_CODE, "fable", MODEL), false).await;
  assert_eq!(native_id, None);
  assert_eq!(reset.as_deref(), Some(CONVERSATION_MISSING_RESET_REASON));
}

/// A reopened Claude worker whose previous run ended with its events log and prompt snapshot later deleted: the run's
/// conclusion, kept at the run's end, reaches the handoff note, and the run starts fresh from the chat.
#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_whose_events_log_and_snapshot_are_gone_hands_off_its_kept_conclusion() {
  let home = tempfile::tempdir().unwrap();
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  test_fixtures::write_transcript(&login, CONVERSATION);
  let tasks = test_fixtures::claude_tasks(
    &home.path().join("home"),
    &test_fixtures::claude_config(Some(login.as_path())),
  );
  let worker =
    closed_then_reopened_worker(&tasks, "reopen-kept-conclusion", "/synthetic/repo").await;
  register_run(
    &tasks,
    &worker.id,
    previous_run(&worker.id, home.path(), Some(BRANCH), "/synthetic/repo", CONVERSATION),
  )
  .await;
  // The run ended with its conclusion kept, and then its events log and prompt snapshot were deleted.
  let previous_dir = tasks.features.store.run_dir(&worker.id, PREVIOUS_RUN);
  fs::create_dir_all(&previous_dir).unwrap();
  let assistant = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "The fix landed."}]}});
  fs::write(previous_dir.join(RUN_EVENTS_NAME), format!("{assistant}\n")).unwrap();
  write_run_conclusion(&previous_dir).unwrap();
  fs::remove_file(previous_dir.join(RUN_EVENTS_NAME)).unwrap();
  fs::remove_file(home.path().join("prompt-snapshot.json")).unwrap();

  let facts = tasks.features.store.node_state(&worker.id).unwrap();
  assert!(
    reopen::reopened_worker(&tasks.features, &worker, &facts).unwrap(),
    "the message reopened the worker"
  );
  let current = worker_run_record(&worker.id, CURRENT_RUN, "fable", Some(MODEL));
  let option = option("fable", MODEL);
  let continuation = tasks
    .adapter
    .run_continuation(&worker, &current, &option, &PromptSnapshot::default(), &facts, &facts.runs)
    .unwrap()
    .expect("a reopened worker's run continues its previous run");
  assert_eq!(continuation.reset_reason.as_deref(), Some(PROMPT_SNAPSHOT_MISSING_RESET_REASON));

  let handoff = crate::handoff::handoff(
    &tasks.features,
    &worker,
    HandoffSource::WorkerRun { run: &continuation.previous },
    PROMPT_SNAPSHOT_MISSING_RESET_REASON,
  )
  .unwrap();
  assert_eq!(handoff.summary, SUMMARY_OK);
  assert!(
    handoff.note.contains("The previous run's conclusion:\n\nThe fix landed."),
    "{}",
    handoff.note
  );
}

/// A sequence controller that holds the workers of one request id to one round, as the improve loop and a scheduled
/// round hold theirs: their reopen keeps today's rules.
struct OneRoundWorkers {
  request_id: &'static str,
}

const ONE_ROUND_KIND: &str = "one-round-workers";

impl SequenceController for OneRoundWorkers {
  fn sequence_kind(&self) -> &'static str {
    ONE_ROUND_KIND
  }

  fn redrive<'a>(
    &'a self,
    _session_id: &'a str,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _run: &'a RunRecord,
    _launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn after_run<'a>(
    &'a self,
    _session_id: &'a str,
    _run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn recover_run<'a>(
    &'a self,
    _session_id: &'a str,
    _run: &'a RunRecord,
    _outcome: Option<&'a str>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Ok(false) })
  }

  fn reconcile_interrupted<'a>(
    &'a self,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }

  fn resumes_reopened_worker(&self, request_id: Option<&str>) -> bool {
    request_id != Some(self.request_id)
  }
}

/// A worker that a one-round controller holds keeps today's rules when a message reopens it: its next run inherits
/// neither the branch nor the conversation of its last run.
#[ignore = "integration"]
#[tokio::test]
async fn one_round_worker_keeps_today_rules_when_a_message_reopens_it() {
  let home = tempfile::tempdir().unwrap();
  let features = test_fixtures::features_with(
    &home.path().join("home"),
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
    |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())?;
      hooks.sequence_controller(
        ONE_ROUND_KIND,
        Arc::new(OneRoundWorkers { request_id: "one-round-7" }),
      )
    },
  );
  let tasks = crate::test_support::task_runtime_over(features);
  let worker = closed_then_reopened_worker(&tasks, "one-round-7", "/synthetic/repo").await;
  let previous =
    previous_run(&worker.id, home.path(), Some(BRANCH), "/synthetic/repo", CONVERSATION);
  register_run(&tasks, &worker.id, previous).await;
  let mut current = worker_run_record(&worker.id, CURRENT_RUN, "fable", Some(MODEL));

  tasks.adapter.inherit_worker_continuation(&worker, &mut current).await.unwrap();
  let facts = tasks.features.store.node_state(&worker.id).unwrap();
  let continuation = tasks
    .adapter
    .run_continuation(
      &worker,
      &current,
      &option("fable", MODEL),
      &PromptSnapshot::default(),
      &facts,
      &facts.runs,
    )
    .unwrap();

  assert!(!reopen::reopened_worker(&tasks.features, &worker, &facts).unwrap());
  assert_eq!(current.branch_name, None);
  assert_eq!(current.repo_path, None);
  assert!(continuation.is_none());
}

/// Runs `git` in `dir` through the test helper, for the branch setup of the checkout cases.
fn git(dir: &Path, args: &[&str]) -> String {
  synthetic_git(dir, args).unwrap()
}

/// A repository with its origin, and on it `branch` with one commit of its own, which no worktree checks out. The
/// repository stays on `main`. Returns the repository and the branch's commit.
fn repo_with_branch(dir: &Path, branch: &str) -> (PathBuf, String) {
  fs::create_dir_all(dir).unwrap();
  let (repo, _origin) = init_repo_with_origin(dir).unwrap();
  git(&repo, &["switch", "-q", "-c", branch]);
  fs::write(repo.join("worked.txt"), "work of the old branch\n").unwrap();
  git(&repo, &["add", "."]);
  git(&repo, &["commit", "-q", "-m", "old work"]);
  let head = git(&repo, &["rev-parse", "HEAD"]);
  git(&repo, &["switch", "-q", "main"]);
  (repo, head)
}

/// A reopened worker whose last run worked on `branch` of `repo`, with the run that its next run starts from. The
/// worktree root is under `home`, so no test touches the host's worktrees.
struct ReopenedRepo {
  tasks: Arc<TaskRuntime>,
  worker: SessionMetadata,
  cfg: CharlieBotConfig,
  current: RunRecord,
}

async fn reopen_with_branch(home: &Path, repo: &Path, branch: &str) -> ReopenedRepo {
  let config = test_fixtures::claude_config(None);
  let tasks = test_fixtures::claude_tasks(&home.join("home"), &config);
  let repo_text = repo.display().to_string();
  let worker = closed_then_reopened_worker(&tasks, "reopen-checkout", &repo_text).await;
  let previous = previous_run(&worker.id, home, Some(branch), &repo_text, CONVERSATION);
  register_run(&tasks, &worker.id, previous).await;
  let mut cfg = (*tasks.features.config.get().unwrap()).clone();
  cfg.paths.worktree_dir = home.join("worktrees").display().to_string();
  let mut current = worker_run_record(&worker.id, CURRENT_RUN, "fable", Some(MODEL));
  tasks.adapter.inherit_worker_continuation(&worker, &mut current).await.unwrap();
  let facts = tasks.features.store.node_state(&worker.id).unwrap();
  assert!(
    reopen::reopened_worker(&tasks.features, &worker, &facts).unwrap(),
    "the message reopened the worker"
  );
  register_run(&tasks, &worker.id, current.clone()).await;
  ReopenedRepo { tasks, worker, cfg, current }
}

impl ReopenedRepo {
  async fn checkout(&self) -> ReopenedCheckout {
    self.tasks.adapter.reopened_checkout(&self.cfg, &self.worker, &self.current).await.unwrap()
  }

  /// Writes the task session's landing record, `state` naming the commit `sha`.
  fn write_landing(&self, state: &str, sha: &str) {
    let record = json!({"state": state, "repo": "repo", "base": "main", "sha": sha, "checks": [], "rebase_retries": 0});
    let dir = self.tasks.features.store.session_dir(&self.worker.id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(LANDING_FILE_NAME), record.to_string()).unwrap();
  }
}

/// A reopened worker whose branch still exists, with no worktree, gets a worktree of that branch under the worktree
/// root, and its HEAD is the branch's last commit.
#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_with_a_live_branch_gets_a_worktree_of_it() {
  let home = tempfile::tempdir().unwrap();
  let (repo, head) = repo_with_branch(&home.path().join("git"), BRANCH);
  let reopened = reopen_with_branch(home.path(), &repo, BRANCH).await;

  let checkout = reopened.checkout().await;

  assert_eq!(checkout.note, None);
  assert_eq!(checkout.run.branch_name.as_deref(), Some(BRANCH));
  let worktree =
    PathBuf::from(checkout.run.worktree_path.as_deref().expect("the run names its worktree"));
  let root = fs::canonicalize(home.path().join("worktrees")).unwrap();
  assert!(worktree.starts_with(&root), "{} is under {}", worktree.display(), root.display());
  assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), head);
  assert_eq!(
    git(&repo, &["rev-parse", &format!("refs/heads/{BRANCH}")]),
    head,
    "the branch keeps its commit"
  );
}

/// A reopened worker whose branch is gone starts a new branch from the base, and its input names both branches.
#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_whose_branch_is_gone_starts_a_new_branch_and_says_so() {
  let home = tempfile::tempdir().unwrap();
  let git_dir = home.path().join("git");
  fs::create_dir_all(&git_dir).unwrap();
  let (repo, _origin) = init_repo_with_origin(&git_dir).unwrap();
  let reopened = reopen_with_branch(home.path(), &repo, BRANCH).await;

  let checkout = reopened.checkout().await;

  let new_branch = checkout.run.branch_name.clone().expect("the run names its new branch");
  assert_ne!(new_branch, BRANCH);
  assert_eq!(checkout.run.base_branch.as_deref(), Some("main"));
  let note = checkout.note.expect("the run's input says the branch is gone");
  assert!(note.contains(BRANCH) && note.contains(&new_branch), "{note}");
  let worktree = PathBuf::from(checkout.run.worktree_path.as_deref().unwrap());
  assert!(worktree.is_dir());
}

/// A reopened worker whose pull request merged counts its branch as gone: the landing record names the branch's
/// commit, and the branch keeps its commit while the run starts a new branch.
#[ignore = "integration"]
#[tokio::test]
async fn reopened_worker_whose_pull_request_merged_starts_a_new_branch() {
  let home = tempfile::tempdir().unwrap();
  let (repo, head) = repo_with_branch(&home.path().join("git"), BRANCH);
  let reopened = reopen_with_branch(home.path(), &repo, BRANCH).await;
  reopened.write_landing("landed", &head);

  let checkout = reopened.checkout().await;

  let new_branch = checkout.run.branch_name.clone().expect("the run names its new branch");
  assert_ne!(new_branch, BRANCH);
  assert!(checkout.note.is_some_and(|note| note.contains(BRANCH)));
  assert_eq!(
    git(&repo, &["rev-parse", &format!("refs/heads/{BRANCH}")]),
    head,
    "the merged branch is kept"
  );
}

/// A landing record whose commit predates the branch belongs to an earlier branch of the task, so the branch is live.
#[ignore = "integration"]
#[tokio::test]
async fn landing_record_of_an_earlier_branch_does_not_end_a_live_branch() {
  let home = tempfile::tempdir().unwrap();
  let (repo, head) = repo_with_branch(&home.path().join("git"), BRANCH);
  let seed = git(&repo, &["rev-parse", "main"]);
  let reopened = reopen_with_branch(home.path(), &repo, BRANCH).await;
  reopened.write_landing("landed", &seed);

  let checkout = reopened.checkout().await;

  assert_eq!(checkout.note, None);
  assert_eq!(checkout.run.branch_name.as_deref(), Some(BRANCH));
  assert_eq!(git(&repo, &["rev-parse", &format!("refs/heads/{BRANCH}")]), head);
}

/// A head that the gate refused before its write leaves a `ci-failed` record with no `pushed_at`: the record names no
/// landed commit, so the worker's branch stays live.
#[ignore = "integration"]
#[tokio::test]
async fn a_refused_head_record_does_not_end_a_live_branch() {
  let home = tempfile::tempdir().unwrap();
  let (repo, head) = repo_with_branch(&home.path().join("git"), BRANCH);
  let reopened = reopen_with_branch(home.path(), &repo, BRANCH).await;
  reopened.write_landing("ci-failed", &head);

  let checkout = reopened.checkout().await;

  assert_eq!(checkout.note, None);
  assert_eq!(checkout.run.branch_name.as_deref(), Some(BRANCH));
  assert_eq!(git(&repo, &["rev-parse", &format!("refs/heads/{BRANCH}")]), head);
}

/// A git failure is an error, not a missing branch: git cannot start in a directory that does not exist.
#[ignore = "integration"]
#[tokio::test]
async fn a_git_failure_is_an_error_not_a_missing_branch() {
  let home = tempfile::tempdir().unwrap();
  assert!(
    crate::git::local_branch_exists(&home.path().join("no-such-repo"), BRANCH).await.is_err()
  );
}
