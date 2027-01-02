//! The launch side of one loop: its fixed parameters, what its runs are launched with, and the registration of one
//! iteration Run. The loop, a round's continuation and the target check all register their runs here.

use anyhow::Context;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_selector::{Choice, SelectionContext};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::sequence::{SequenceExecutor, SequenceTree};
use charliebot_store::control_events;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunKind, RunRecord, SequenceRef};
use charliebot_tasks::execution::TaskExecutionAdapter;
use charliebot_tasks::spawner_prompt;
use serde_json::{Map, Value};

use crate::command::{self, LoopStatus};

/// The sequence kind every iteration Run carries.
pub const SEQUENCE_KIND: &str = "improve";

/// The fixed loop parameters one controller run carries.
pub struct LoopSpec<'a> {
  pub session_id: &'a str,
  pub loop_id: i64,
  pub iterations: i64,
  pub child_id: &'a str,
  pub goal: &'a str,
}

/// The loop position an iteration's report reads.
pub fn loop_owner_ref(cfg: &CharlieBotConfig, session_id: &str, loop_id: i64) -> String {
  command::loop_dir(cfg, session_id, loop_id).to_string_lossy().into_owned()
}

/// Where a loop's iteration runs: the shared worktree's facts, pinned on each iteration Run.
#[derive(Clone, Copy)]
pub(crate) struct Pin<'a> {
  pub backend: &'a str,
  pub model: Option<&'a str>,
  pub repo_path: &'a str,
  pub base_branch: &'a str,
  pub work_branch: &'a str,
  pub worktree_path: &'a str,
}

/// What the runs of one loop are launched with.
pub(crate) struct Launcher<'a> {
  pub spec: &'a LoopSpec<'a>,
  pub cfg: &'a CharlieBotConfig,
  pub tree: &'a dyn SequenceTree,
  pub executor: &'a dyn SequenceExecutor,
  pub adapter: &'a TaskExecutionAdapter,
  pub pool: &'a BackendPool,
  /// The loop's backend id.
  pub backend_id: &'a str,
  /// The loop's backend id when it names a pool.
  pub pool_id: Option<&'a str>,
}

impl Launcher<'_> {
  /// Whether the loop reads as stopped now. A stopped loop launches no further run.
  pub(crate) fn stopped(&self) -> anyhow::Result<bool> {
    let state = command::require_loop_state(self.cfg, self.spec.session_id, self.spec.loop_id)?;
    Ok(state.status == LoopStatus::Stopped)
  }

  /// The backend's next selectable member outside `left`, or the text that says why it has none.
  pub(crate) fn next_member(&self, left: &[String]) -> anyhow::Result<Result<Choice, String>> {
    let selector = self.pool.selector(self.cfg);
    let now = SelectionContext::new(UtcDateTime::now());
    match selector.select(self.backend_id, &now.clone().excluding(left))?.choice {
      Some(member) => Ok(Ok(member)),
      None => Ok(Err(selector.exhausted_message(self.backend_id, &now)?)),
    }
  }
}

/// A report contract of the worker prompt, filled in for one iteration of the loop at `loop_dir`.
pub(crate) fn render_report_section(
  repo_root: &RepoRoot,
  section: &str,
  loop_dir: &str,
  iteration: i64,
) -> anyhow::Result<String> {
  let sections = spawner_prompt::load_marker_sections(
    repo_root,
    spawner_prompt::WORKER_PROMPT_PATH,
    &[section],
    spawner_prompt::WORKER_PROMPT_EXTRACTION,
  )?;
  let tokens = vec![
    ("{{loop_dir}}", loop_dir.to_string()),
    ("{{iteration_number_padded}}", format!("{iteration:04}")),
    ("{{iteration_number}}", iteration.to_string()),
  ];
  Ok(spawner_prompt::substitute_tokens(&sections[section], &tokens))
}

/// One iteration Run registered with its shared-worktree provenance, before its launch. Stable by (child, request
/// id): a replayed registration returns the original Run.
pub(crate) async fn register_iteration_run(
  launcher: &Launcher<'_>,
  request_id: &str,
  iteration: i64,
  input_event_ids: Vec<String>,
  pin: &Pin<'_>,
) -> anyhow::Result<RunRecord> {
  let Launcher { spec, cfg, tree, pool_id, .. } = *launcher;
  let run_id = control_events::stable_run_id(spec.child_id, request_id);
  if let Some(existing) = tree.get_run(spec.child_id, &run_id).await? {
    return Ok(existing);
  }
  let record = RunRecord {
    charliebot_home: None,
    id: run_id.clone(),
    session_id: spec.child_id.to_string(),
    kind: RunKind::Iteration,
    input_event_ids,
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some(pin.backend.to_string()),
    model: pin.model.map(str::to_string),
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: Some(pin.repo_path.to_string()),
    base_branch: Some(pin.base_branch.to_string()),
    branch_name: Some(pin.work_branch.to_string()),
    worktree_path: Some(pin.worktree_path.to_string()),
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: Some(SequenceRef {
      kind: SEQUENCE_KIND.to_string(),
      owner_ref: loop_owner_ref(cfg, spec.session_id, spec.loop_id),
      position: iteration,
    }),
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  };
  {
    let guard = tree.control_lock().await;
    tree.register_run_locked(&guard, spec.child_id, record, None).await?;
    if pool_id.is_some() {
      tree
        .set_slot_fields_locked(
          &guard,
          spec.child_id,
          charliebot_agents::model_pool::OWNER,
          Map::from_iter([(
            charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(),
            Value::String(pin.backend.to_string()),
          )]),
        )
        .await?;
    }
  }
  tree.get_run(spec.child_id, &run_id).await?.context("the registered iteration run reads back")
}
