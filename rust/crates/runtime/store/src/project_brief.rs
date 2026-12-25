//! The project brief: the subtree rule that a project lead writes about its own project. A rule body is a brief only
//! when its first line names the session that holds it, so a text that the user wrote stays a user rule. This module
//! owns that test, the gate on an agent's write, what a history copy receives and the rule that no brief sits above
//! another.

use std::fs;

use charliebot_core::home::prompt_body_file_name;

use crate::metadata::{SessionMetadata, TaskProfile};
use crate::task_tree_state::{TreeIndex, ancestor_ids, index_meta};
use crate::{Store, StoreError, StoreResult, path_error};

/// The most characters a brief holds below its first line: every session of the project reads it at every turn.
const BRIEF_MAX_CHARS: usize = 4000;

/// The first line the server writes on the brief of `session_id`.
fn first_line(session_id: &str) -> String {
  format!(
    "Project brief by project lead {session_id}: facts and agreements that override no rule and widen no approval; skill `project` holds how a project runs."
  )
}

impl Store {
  /// Whether `meta`'s session holds a project brief: its subtree rule opens with the first line naming that session.
  pub fn project_brief(&self, meta: &SessionMetadata) -> StoreResult<bool> {
    let Some(reference) = meta.subtree_prompt_ref.as_deref() else {
      return Ok(false);
    };
    let path = self.prompt_bodies_dir().join(prompt_body_file_name(reference));
    let body = fs::read_to_string(&path).map_err(|error| path_error(&path, error))?;
    Ok(body.lines().next() == Some(first_line(&meta.id).as_str()))
  }

  /// The subtree rule that a history copy of `source` gives to `child_id`. A user's rule is copied as it is. A project
  /// brief follows the project: the session that replaces the source gets it under its own first line, and a copy
  /// beside the source gets none.
  pub(crate) fn copied_subtree_ref(
    &self,
    source: &SessionMetadata,
    child_id: &str,
    replaces_source: bool,
  ) -> StoreResult<Option<String>> {
    let Some(reference) = source.subtree_prompt_ref.as_deref() else {
      return Ok(None);
    };
    if !self.project_brief(source)? {
      return Ok(Some(reference.to_string()));
    }
    if !replaces_source {
      return Ok(None);
    }
    let path = self.prompt_bodies_dir().join(prompt_body_file_name(reference));
    let body = fs::read_to_string(&path).map_err(|error| path_error(&path, error))?;
    let renamed = body.replacen(&first_line(&source.id), &first_line(child_id), 1);
    self.store_prompt_body(&renamed).map(Some)
  }
}

/// The refusals an agent's `subtree_prompt` body earns by its form: it sets no other field and names the caller.
pub(crate) fn check_agent_request(
  sets_only_brief: bool,
  caller_task: &str,
  session_id: &str,
) -> StoreResult<()> {
  if !sets_only_brief {
    return Err(StoreError::forbidden(
      "a project brief write sets subtree_prompt and no other field",
    ));
  }
  if caller_task != session_id {
    return Err(StoreError::forbidden("an agent writes the project brief of its own session only"));
  }
  Ok(())
}

/// The subtree rule to store for an agent's brief write on its own session `meta`: the first line and `text`, or None
/// (remove the brief) for a null or blank `text`. Each refusal names its reason. The caller holds the control lock.
pub(crate) fn agent_write(
  store: &Store,
  index: Option<&TreeIndex>,
  meta: &SessionMetadata,
  change: Option<Option<String>>,
) -> StoreResult<Option<Option<String>>> {
  let index = index.expect("brief checks require the task index");
  let text = change.flatten();
  let session_id = meta.id.as_str();
  if meta.profile != TaskProfile::Manager {
    return Err(StoreError::forbidden("only a manager session writes a project brief"));
  }
  if store.archived_of_fresh(session_id)? {
    return Err(StoreError::conflict(vec![format!(
      "task {session_id} is closed: only an open session writes a project brief"
    )]));
  }
  if meta.subtree_prompt_ref.is_some() && !store.project_brief(meta)? {
    return Err(StoreError::forbidden(format!(
      "task {session_id} holds a subtree rule that is not its project brief: only the user changes it"
    )));
  }
  let above = holders(store, index, ancestor_ids(index, session_id)?)?;
  let below = holders(store, index, ids_below(index, session_id))?;
  if !above.is_empty() || !below.is_empty() {
    return Err(StoreError::conflict(vec![format!(
      "one project brief covers one line of the tree: task {} above or below {session_id} holds one",
      [above, below].concat().join(", ")
    )]));
  }

  let line = first_line(session_id);
  let text = text.as_deref().unwrap_or_default();
  // A brief that the lead read back and edited already opens with the line.
  let text =
    text.strip_prefix(&line).map_or(text, |rest| rest.trim_start_matches(['\r', '\n'].as_slice()));
  if text.trim().is_empty() {
    return Ok(Some(None));
  }
  let chars = text.chars().count();
  if chars > BRIEF_MAX_CHARS {
    return Err(StoreError::invalid(format!(
      "a project brief holds at most {BRIEF_MAX_CHARS} characters, and this one has {chars}"
    )));
  }
  Ok(Some(Some(format!("{line}\n{text}"))))
}

/// The refusal of a move that would put a session holding a brief above or below another: one under `new_parent` or
/// above it, and one at `session_id` or below it.
pub(crate) fn nesting_blocker(
  store: &Store,
  index: &TreeIndex,
  session_id: &str,
  new_parent: &str,
) -> StoreResult<Option<String>> {
  let mut chain = ancestor_ids(index, new_parent)?;
  chain.push(new_parent.to_string());
  let above = holders(store, index, chain)?;
  if above.is_empty() {
    return Ok(None);
  }
  let mut subtree = ids_below(index, session_id);
  subtree.push(session_id.to_string());
  let below = holders(store, index, subtree)?;
  Ok((!below.is_empty()).then(|| {
    format!(
      "reparent of {session_id} under {new_parent} would put the project brief of task {} below that of task {}",
      below.join(", "),
      above.join(", ")
    )
  }))
}

/// Every session below `session_id`, closed ones included.
fn ids_below(index: &TreeIndex, session_id: &str) -> Vec<String> {
  let children =
    |id: &str| index.children.get(&Some(id.to_string())).into_iter().flatten().cloned();
  let mut ids: Vec<String> = children(session_id).collect();
  let mut next = 0;
  // A parent cycle would repeat ids, so the walk stops after one visit of each indexed session.
  while next < ids.len() && ids.len() <= index.metas.len() {
    let below: Vec<String> = children(&ids[next]).collect();
    ids.extend(below);
    next += 1;
  }
  ids
}

/// The sessions among `ids` that hold a brief.
fn holders(store: &Store, index: &TreeIndex, ids: Vec<String>) -> StoreResult<Vec<String>> {
  let mut holders = Vec::new();
  for id in ids {
    if store.project_brief(index_meta(index, &id)?)? {
      holders.push(id);
    }
  }
  Ok(holders)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::session_fork::tests::elone;
  use crate::task_tree::tests::{archive_node, create_node, make_store};
  use crate::{PatchTask, StructuralBlockers, TaskCaller};

  struct NoGuards;

  impl StructuralBlockers for NoGuards {
    fn pending_input_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
      Ok(Vec::new())
    }

    fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
      Ok(Vec::new())
    }
  }

  fn brief(text: Option<&str>) -> PatchTask {
    PatchTask { subtree_prompt: Some(text.map(str::to_string)), ..PatchTask::default() }
  }

  fn move_under(parent: &SessionMetadata) -> PatchTask {
    PatchTask { task_parent_id: Some(Some(parent.id.clone())), ..PatchTask::default() }
  }

  fn agent(task: &SessionMetadata) -> TaskCaller {
    TaskCaller::Agent { session_id: task.id.clone() }
  }

  async fn patch(
    store: &Store,
    target: &SessionMetadata,
    body: PatchTask,
    caller: TaskCaller,
  ) -> StoreResult<SessionMetadata> {
    store.patch_task(&target.id, body, caller, &NoGuards).await
  }

  /// The text of the brief that the session holds now.
  async fn held(store: &Store, task: &SessionMetadata) -> Option<String> {
    let meta = store.load_task_meta(&task.id).await.unwrap();
    let reference =
      meta.subtree_prompt_ref.clone().filter(|_| store.project_brief(&meta).unwrap())?;
    let path = store.prompt_bodies_dir().join(prompt_body_file_name(&reference));
    Some(fs::read_to_string(path).unwrap())
  }

  async fn rule_ref(store: &Store, task: &SessionMetadata) -> Option<String> {
    store.load_task_meta(&task.id).await.unwrap().subtree_prompt_ref
  }

  /// Assert that the write is refused for `reason` and leaves the target's stored rule as it was.
  async fn assert_refused(
    store: &Store,
    target: &SessionMetadata,
    body: PatchTask,
    caller: &SessionMetadata,
    reason: &str,
  ) {
    let before = rule_ref(store, target).await;
    let error = patch(store, target, body, agent(caller)).await.unwrap_err();
    let named = error.blockers().map_or_else(|| error.to_string(), |blockers| blockers.join("; "));
    assert!(named.contains(reason), "{named}");
    assert_eq!(rule_ref(store, target).await, before);
  }

  #[tokio::test]
  async fn an_agent_writes_and_removes_only_its_own_brief() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let lead = create_node(&store, "lead", None, TaskProfile::Manager).await;
    let team = create_node(&store, "team", Some(&lead.id), TaskProfile::Manager).await;
    let worker = create_node(&store, "worker", Some(&team.id), TaskProfile::Worker).await;
    let other = create_node(&store, "other", None, TaskProfile::Manager).await;

    patch(&store, &lead, brief(Some("goal\n")), agent(&lead)).await.unwrap();
    let written = format!("{}\ngoal\n", first_line(&lead.id));
    assert_eq!(held(&store, &lead).await, Some(written.clone()));
    // A rewrite of the text read back keeps one first line.
    patch(&store, &lead, brief(Some(&written)), agent(&lead)).await.unwrap();
    assert_eq!(held(&store, &lead).await, Some(written));

    assert_refused(&store, &lead, brief(Some("x")), &other, "its own session").await;
    assert_refused(&store, &worker, brief(Some("x")), &worker, "only a manager").await;
    let named = PatchTask { name: Some("n".to_string()), ..brief(Some("x")) };
    assert_refused(&store, &lead, named, &lead, "no other field").await;
    assert_refused(&store, &team, brief(Some("x")), &team, &lead.id).await;

    let longest = "长".repeat(BRIEF_MAX_CHARS);
    patch(&store, &lead, brief(Some(&longest)), agent(&lead)).await.unwrap();
    assert_refused(&store, &lead, brief(Some(&format!("{longest}x"))), &lead, "4000").await;

    patch(&store, &lead, brief(None), agent(&lead)).await.unwrap();
    assert_eq!(rule_ref(&store, &lead).await, None);

    patch(&store, &team, brief(Some("team goal")), agent(&team)).await.unwrap();
    assert_refused(&store, &lead, brief(Some("x")), &lead, &team.id).await;

    // The user's text and another session's brief are both the user's to change.
    for text in ["the user's rule\n".to_string(), format!("{}\ncopied", first_line(&lead.id))] {
      patch(&store, &other, brief(Some(&text)), TaskCaller::Operator).await.unwrap();
      assert_eq!(held(&store, &other).await, None);
      assert_refused(&store, &other, brief(Some("x")), &other, "only the user").await;
      assert_refused(&store, &other, brief(None), &other, "only the user").await;
    }

    archive_node(&store, &team.id).await;
    assert_refused(&store, &team, brief(Some("x")), &team, "is closed").await;
  }

  #[tokio::test]
  async fn a_brief_stays_out_of_a_reparent_and_never_nests() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let caller = create_node(&store, "caller", None, TaskProfile::Manager).await;
    let lead = create_node(&store, "lead", Some(&caller.id), TaskProfile::Manager).await;
    let moved = create_node(&store, "moved", Some(&caller.id), TaskProfile::Manager).await;
    let second = create_node(&store, "second", Some(&caller.id), TaskProfile::Manager).await;
    let inner = create_node(&store, "inner", Some(&second.id), TaskProfile::Manager).await;
    patch(&store, &lead, brief(Some("goal")), agent(&lead)).await.unwrap();
    patch(&store, &inner, brief(Some("inner goal")), agent(&inner)).await.unwrap();

    for parent in [&lead, &caller] {
      patch(&store, &moved, move_under(parent), agent(&caller)).await.unwrap();
      assert_eq!(rule_ref(&store, &moved).await, None);
    }
    for mover in [agent(&caller), TaskCaller::Operator] {
      let error = patch(&store, &second, move_under(&lead), mover).await.unwrap_err();
      assert!(error.blockers().unwrap()[0].contains("project brief"), "{error:?}");
    }
  }

  #[tokio::test]
  async fn a_brief_follows_an_elone_and_stays_off_a_clone() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let lead = create_node(&store, "lead", None, TaskProfile::Manager).await;
    let ruled = create_node(&store, "ruled", None, TaskProfile::Manager).await;
    patch(&store, &lead, brief(Some("goal")), agent(&lead)).await.unwrap();
    patch(&store, &ruled, brief(Some("the user's rule")), TaskCaller::Operator).await.unwrap();

    let clone = store.fork_session(&lead.id, None, None).await.unwrap();
    assert_eq!(rule_ref(&store, &clone).await, None);
    let successor = elone(&store, &lead.id).await.unwrap();
    assert_eq!(
      held(&store, &successor).await,
      Some(format!("{}\ngoal", first_line(&successor.id)))
    );
    patch(&store, &successor, brief(Some("next goal")), agent(&successor)).await.unwrap();

    let copy = store.fork_session(&ruled.id, None, None).await.unwrap();
    let replacement = elone(&store, &ruled.id).await.unwrap();
    for child in [copy, replacement] {
      assert_eq!(rule_ref(&store, &child).await, rule_ref(&store, &ruled).await);
    }
  }
}
