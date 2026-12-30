//! The launch-time coherent snapshot over the task tree.
//!
//! The ancestor chain, the refs and the Goals of the session and its parent are captured under the control lock.
//! The templates, the supplements, the overlay and the memory are read outside it. Before a pass settles, the view is
//! captured again and the sources are assembled again; any change starts another pass, and a source that keeps moving
//! fails the launch.

use anyhow::{Context, anyhow};
use charliebot_core::RepoRoot;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{ControlGuard, RunRecord, Store};
use std::sync::Arc;

use super::{
  COHERENCE_PASSES, ChainLink, OverlayError, PromptEnv, PromptSnapshot, RuleInputs, RuleSegment,
  SessionGoals, TaskPromptError, assemble_snapshot, build_segments,
};

/// The coherent snapshot of one launch: the snapshot, the overlay read error (if any), and whether the overlay is
/// declared (`declared`). An undeclared overlay is `false`; `none` is declared with no overlay.
pub struct CoherentSnapshot {
  pub snapshot: PromptSnapshot,
  pub overlay_error: Option<OverlayError>,
  pub declared: bool,
}

struct LaunchPromptEnv {
  review_diff: Option<bool>,
  cfg: Arc<CharlieBotConfig>,
  registry: Arc<RuntimeHooks>,
  checkout: Arc<RepoRoot>,
}

/// What one pass captures under the control lock: the ancestor chain, this node's node rule ref, and the Goals.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CapturedView {
  chain: Vec<ChainLink>,
  node_ref: Option<String>,
  goals: SessionGoals,
}

/// The three-state overlay judgment of a launch: `(overlay name or None, declared)`. An undeclared overlay is
/// `(None, false)`; `none` is `(None, true)`; any other name is `(Some(name), true)`.
pub fn resolve_launch_overlay(option: &BackendOption) -> (Option<String>, bool) {
  match option.prompt_overlay.as_deref() {
    None => (None, false),
    Some("none") => (None, true),
    Some(name) => (Some(name.to_string()), true),
  }
}

/// The subtree refs from the root down to `meta`, with `meta`'s own subtree ref last, and `meta`'s node rule ref. The
/// caller holds `control`, so the ancestor walk and the metadata reads see one tree.
pub async fn capture_prompt_chain(
  store: &Store,
  _control: &ControlGuard,
  meta: &SessionMetadata,
) -> anyhow::Result<(Vec<ChainLink>, Option<String>)> {
  let mut chain = Vec::new();
  // `ancestor_ids` lists the nearest ancestor first; the chain starts at the root.
  let ancestor_ids = store.ancestor_ids(&meta.id)?;
  let root_first = ancestor_ids.iter().rev();
  for ancestor_id in root_first {
    let ancestor = store
      .load_meta(ancestor_id)
      .await?
      .ok_or_else(|| anyhow!("task {ancestor_id} vanished during prompt assembly"))?;
    chain.push(ChainLink {
      session_id: ancestor_id.clone(),
      subtree_ref: ancestor.subtree_prompt_ref,
    });
  }
  chain
    .push(ChainLink { session_id: meta.id.clone(), subtree_ref: meta.subtree_prompt_ref.clone() });
  Ok((chain, meta.node_prompt_ref.clone()))
}

/// The metadata field a session's status Goal reads.
const STATUS_GOAL_FIELD: &str = "web_status.goal";
/// The metadata field a session's task-text Goal reads.
const TASK_GOAL_FIELD: &str = "task.goal";

/// A session's own Goal: a worker's comes from the Goal section of its task text, a manager's from its stored status
/// Goal through the registered contribution.
fn own_goal(meta: &SessionMetadata, registry: &RuntimeHooks) -> anyhow::Result<Option<String>> {
  if meta.profile == TaskProfile::Worker {
    return Ok(charliebot_store::task_goal::goal_of_task(meta.task.as_ref()));
  }
  registry.status_goal(meta)
}

/// The metadata field a session's own Goal line reads: `task.goal` for a worker, `web_status.goal` for a manager.
fn own_goal_field(meta: &SessionMetadata) -> &'static str {
  if meta.profile == TaskProfile::Worker { TASK_GOAL_FIELD } else { STATUS_GOAL_FIELD }
}

/// The Goals of `meta` and of its nearest parent, each with the metadata field its line reads. The caller holds the
/// control lock. `meta`'s own unreadable status fails the capture, naming the session. A corrupt parent status is
/// logged with the parent's id and contributes no Goal, so it never fails a child's launch.
pub async fn capture_session_goals(
  store: &Store,
  registry: &RuntimeHooks,
  meta: &SessionMetadata,
) -> anyhow::Result<SessionGoals> {
  let (parent, parent_field) = match store.ancestor_ids(&meta.id)?.first() {
    Some(parent_id) => {
      let parent = store
        .load_meta(parent_id)
        .await?
        .ok_or_else(|| anyhow!("task {parent_id} vanished during prompt assembly"))?;
      let field = own_goal_field(&parent);
      let goal = match own_goal(&parent, registry) {
        Ok(goal) => goal,
        Err(error) => {
          tracing::error!(
            session_id = %meta.id,
            parent_session_id = %parent.id,
            error = %error,
            "parent_web_status_goal_read_failed"
          );
          None
        }
      };
      (goal, field)
    }
    None => (None, STATUS_GOAL_FIELD),
  };
  Ok(SessionGoals {
    parent,
    parent_field,
    own: own_goal(meta, registry)?,
    own_field: own_goal_field(meta),
  })
}

/// Reloads `session_id` and captures its view inside one control-lock hold, so the view and the body built from the
/// returned metadata come from the same tree. A task that vanished mid-assembly fails.
async fn capture_under_control_lock(
  store: &Store,
  registry: &RuntimeHooks,
  session_id: &str,
) -> anyhow::Result<(CapturedView, SessionMetadata)> {
  let guard = store.control_lock_after_tree_index_with_facts(&[session_id]).await?;
  let fresh = store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| anyhow!("task {session_id} vanished during prompt assembly"))?;
  let (chain, node_ref) = capture_prompt_chain(store, &guard, &fresh).await?;
  let goals = capture_session_goals(store, registry, &fresh).await?;
  Ok((CapturedView { chain, node_ref, goals }, fresh))
}

/// The assembly inputs of one captured view under the launch's overlay.
fn view_inputs<'a>(view: &'a CapturedView, overlay: Option<&'a str>) -> RuleInputs<'a> {
  RuleInputs { overlay, chain: &view.chain, node_ref: view.node_ref.as_deref(), goals: &view.goals }
}

/// Where a coherence pass builds the prompt parts: on the caller's thread from a borrowed environment (the API
/// preview), or on a blocking thread from an owned one (the launch path).
enum PartsBuilder<'a> {
  Preview(&'a PromptEnv<'a>),
  Launch(LaunchPromptEnv),
}

impl PartsBuilder<'_> {
  fn registry(&self) -> &RuntimeHooks {
    match self {
      Self::Preview(env) => env.registry,
      Self::Launch(env) => &env.registry,
    }
  }

  async fn build(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    overlay: Option<&str>,
    view: &CapturedView,
  ) -> anyhow::Result<(Vec<RuleSegment>, Option<OverlayError>)> {
    match self {
      Self::Preview(env) => build_segments(env, meta, kind, &view_inputs(view, overlay)),
      Self::Launch(env) => {
        build_segments_off_thread(env, meta.clone(), kind, overlay, view.clone()).await
      }
    }
  }
}

/// The bounded coherence passes over `session_id`: capture the view, build twice, capture again, and settle on the
/// first pass where nothing moved.
async fn settle_snapshot(
  store: &Store,
  builder: &PartsBuilder<'_>,
  session_id: &str,
  kind: &str,
  option: &BackendOption,
) -> anyhow::Result<CoherentSnapshot> {
  let (overlay, declared) = resolve_launch_overlay(option);
  let overlay = overlay.as_deref();
  for _ in 0..COHERENCE_PASSES {
    let (view, fresh) = capture_under_control_lock(store, builder.registry(), session_id).await?;
    let (built, overlay_error) = builder.build(&fresh, kind, overlay, &view).await?;
    let candidate = assemble_snapshot(&built);
    // The mutable-source recheck: assemble again, and any difference means no coherent view existed yet.
    let (rebuilt, overlay_error_again) = builder.build(&fresh, kind, overlay, &view).await?;
    if candidate != assemble_snapshot(&rebuilt) {
      continue;
    }
    let (view_again, _) = capture_under_control_lock(store, builder.registry(), session_id).await?;
    if view_again != view {
      // A rule, an ancestor or a Goal moved: rebuild from the new view.
      continue;
    }
    return Ok(CoherentSnapshot {
      snapshot: candidate,
      overlay_error: overlay_error.or(overlay_error_again),
      declared,
    });
  }
  Err(
    TaskPromptError::new(format!(
      "prompt sources for task {session_id} did not settle across {COHERENCE_PASSES} coherent-view attempts"
    ))
    .into(),
  )
}

/// The coherent snapshot for one run kind of `meta` under `option` (`assemble_coherent_snapshot`). A snapshot whose
/// sources do not settle within the bounded passes is a launch-blocking error.
pub async fn assemble_coherent_snapshot(
  store: &Store,
  env: &PromptEnv<'_>,
  meta: &SessionMetadata,
  kind: &str,
  option: &BackendOption,
) -> anyhow::Result<CoherentSnapshot> {
  settle_snapshot(store, &PartsBuilder::Preview(env), &meta.id, kind, option).await
}

/// The launch path's coherent snapshot, offloading each blocking source read to a blocking thread.
/// The API preview keeps its borrowed environment and existing path.
pub async fn assemble_coherent_snapshot_for_launch(
  store: &Store,
  cfg: Arc<CharlieBotConfig>,
  registry: Arc<RuntimeHooks>,
  checkout: Arc<RepoRoot>,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
) -> anyhow::Result<CoherentSnapshot> {
  let review_diff = super::sources::review_diff(run).await;
  let env = LaunchPromptEnv { cfg, registry, checkout, review_diff };
  settle_snapshot(store, &PartsBuilder::Launch(env), &meta.id, run.kind.as_str(), option).await
}

async fn build_segments_off_thread(
  env: &LaunchPromptEnv,
  meta: SessionMetadata,
  kind: &str,
  overlay: Option<&str>,
  view: CapturedView,
) -> anyhow::Result<(Vec<RuleSegment>, Option<OverlayError>)> {
  let review_diff = env.review_diff;
  let cfg = Arc::clone(&env.cfg);
  let registry = Arc::clone(&env.registry);
  let checkout = Arc::clone(&env.checkout);
  let kind = kind.to_string();
  let overlay = overlay.map(str::to_string);
  tokio::task::spawn_blocking(move || {
    let env = PromptEnv { cfg: &cfg, registry: &registry, checkout: &checkout };
    super::sources::build_for_run(
      &env,
      &meta,
      &kind,
      &view_inputs(&view, overlay.as_deref()),
      review_diff,
    )
  })
  .await
  .map_err(anyhow::Error::new)
  .context("joining blocking prompt source builder")?
}
