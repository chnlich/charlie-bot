//! The reopen rule of `charliebot session send`: a running manager's message reopens an archived manager session below
//! it, with its conversation, and never reopens a session that the user archived or one outside the sender's subtree.
//! The cron routes that restore a bound session for a calling session apply the same rule, through
//! `restore_chain_for_caller`.
//!
//! `Dispatcher::admit_session_message` runs `check_session_reopen` under the control lock, before the admission restores
//! or appends anything, so a refused send leaves the target archived and its records unchanged. The restore that follows
//! is the one a user message runs, with the sending session as the actor of each reopen record.

use charliebot_core::event_types;
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_SERVER, ACTOR_SYSTEM, ACTOR_USER};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{ChatEvent, Store, StoreError, StoreResult, live_append};
use serde_json::{Map, Value};

use crate::dispatch::{Admission, Dispatcher, deferred_delivery};

/// The archive actors that an agent message may reopen: the session's own archive (`system`), its manager's archive
/// (`agent`) and the server's archive time limit (`server`). Any other actor, and a record with none, keeps the node
/// closed for agents.
const AGENT_REOPENABLE_ARCHIVE_ACTORS: [&str; 3] = [ACTOR_AGENT, ACTOR_SYSTEM, ACTOR_SERVER];

/// What the rule reads of one node on the path from the target up to the sending session.
#[derive(Clone, Debug)]
pub(crate) struct PathNode {
  pub session_id: String,
  pub manager: bool,
  pub task_state: String,
  /// The actor of the node's newest close; None when that record names no actor.
  pub close_actor: Option<String>,
}

/// The rule's answer to one send to an archived target.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
  /// The message reopens each archived node on the path, the target included.
  Reopen,
  /// Refused with the sentence of an ended task.
  Ended,
  /// Refused: the user archived this node, which is the target or an ancestor below the sender.
  ArchivedByUser(String),
  /// Refused: the message is `--no-wake`, which reopens nothing.
  NoWake,
}

/// Decide one send. `path` runs from the target up to, not including, the sender. `sender_is_running_manager` says whether
/// the sender is an open manager, which is the only caller that may reopen.
pub(crate) fn verdict(
  sender_is_running_manager: bool,
  path: &[PathNode],
  no_wake: bool,
) -> Verdict {
  if !sender_is_running_manager || path.iter().any(|node| !node.manager) {
    return Verdict::Ended;
  }
  if let Some(node) =
    path.iter().find(|node| node.task_state == "archived" && !reopenable_by_agent(node))
  {
    return Verdict::ArchivedByUser(node.session_id.clone());
  }
  if path.iter().any(|node| node.task_state != "open" && node.task_state != "archived") {
    return Verdict::Ended;
  }
  if no_wake { Verdict::NoWake } else { Verdict::Reopen }
}

fn reopenable_by_agent(node: &PathNode) -> bool {
  node.close_actor.as_deref().is_some_and(|actor| AGENT_REOPENABLE_ARCHIVE_ACTORS.contains(&actor))
}

/// The refusal for `verdict`, or Ok when the send reopens the target. Each refusal names the action that works for this
/// caller and this target.
pub(crate) fn outcome(target: &str, verdict: Verdict) -> StoreResult<()> {
  match verdict {
    Verdict::Reopen => Ok(()),
    Verdict::Ended => Err(StoreError::archived(target)),
    Verdict::ArchivedByUser(node) => {
      Err(StoreError::archived_refusal(user_archive_sentence(target, &node)))
    }
    Verdict::NoWake => Err(StoreError::archived_refusal(format!(
      "task {target} has ended and is archived; a message without --no-wake reopens the session, so send it without \
       --no-wake."
    ))),
  }
}

fn user_archive_sentence(target: &str, archived: &str) -> String {
  let subject = if archived == target {
    format!("task {target} was archived by the user")
  } else {
    format!("task {target} sits below {archived}, which was archived by the user")
  };
  format!(
    "{subject}; an agent cannot reopen it. The user's Unarchive click on {target} reopens it."
  )
}

impl Dispatcher {
  /// Admit a `session send` message from `sender`, an agent message that reopens an archived manager below the sender
  /// when `check_session_reopen` allows it.
  pub(crate) async fn admit_session_message(
    &self,
    session_id: &str,
    content: &str,
    sender: &str,
    fields: Value,
  ) -> StoreResult<ChatEvent> {
    let admission = Admission { relay_from: Some(sender), on_admitted: || {} };
    self
      .admit_input_with_admission(
        session_id,
        event_types::AGENT_MESSAGE,
        content,
        ACTOR_AGENT,
        fields,
        admission,
      )
      .await
  }

  /// The reopen that an input to a node in state `task_state` needs, or None for an open node. A `session send` from a
  /// running manager reopens an archived node below it, and `check_session_reopen` decides its refusals. A user message
  /// reopens any archived node. Any other input to an archived node is refused before anything is written.
  pub(crate) async fn reopen_for_input<'a>(
    &self,
    session_id: &str,
    task_state: &str,
    event_type: &str,
    relay_from: Option<&'a str>,
    extra_fields: &Map<String, Value>,
  ) -> StoreResult<Option<(&'a str, &'static str)>> {
    if task_state == "open" {
      return Ok(None);
    }
    if let Some(sender) = relay_from {
      let no_wake = deferred_delivery::fields_mark_deferred(extra_fields);
      check_session_reopen(&self.store, sender, session_id, no_wake).await?;
      return Ok(Some((sender, "agent message")));
    }
    if event_type == event_types::USER {
      return Ok(Some((ACTOR_USER, "user message")));
    }
    Err(StoreError::archived(session_id))
  }

  /// Restore the archived chain of `session_id` for a cron route that enables or runs a task bound to it. `sender` is the
  /// calling session, or None for the operator. The operator's restore records the user as the actor. A session's restore
  /// records the sender, and an archived target goes through `check_session_reopen` first, as a `session send` from the
  /// sender would.
  pub async fn restore_chain_for_caller(
    &self,
    session_id: &str,
    request_id: &str,
    sender: Option<&str>,
    reason: &str,
  ) -> StoreResult<Vec<String>> {
    // The sender's check reads the states of the nodes between the two, so it is read ahead too.
    let open = self.store.task_state(session_id).is_ok_and(|state| state == "open");
    if let Some(sender) = sender.filter(|_| !open) {
      let _ = check_session_reopen(&self.store, sender, session_id, false).await;
    }
    let _ = crate::restore_chain::read_ahead(&self.store, session_id).await;
    let (restored, announcements) = {
      let guard = if sender.is_some() {
        self.store.control_lock_after_tree_index_with_facts(&[session_id]).await?
      } else {
        self.store.control_lock_with_facts(&[session_id]).await?
      };
      let actor = match sender {
        None => ACTOR_USER,
        Some(sender) => {
          if self.store.task_state(session_id)? != "open" {
            check_session_reopen(&self.store, sender, session_id, false).await?;
          }
          sender
        }
      };
      let out = self
        .sequence_completion
        .restore_chain_locked(&guard, session_id, request_id, actor, reason)
        .await?;
      guard.release().await?;
      out
    };
    for (node_id, event, epoch) in announcements {
      live_append::announce_without_cold_build(&self.store, &node_id, &event, epoch).await?;
    }
    Ok(restored)
  }
}

/// Refuse a `session send` from `sender` to the archived `target` unless the sender is a running manager and the target and
/// every node between it and the sender is a manager that no user archived. Reads the store and writes nothing; the caller
/// holds the control lock.
pub async fn check_session_reopen(
  store: &Store,
  sender: &str,
  target: &str,
  no_wake: bool,
) -> StoreResult<()> {
  if !store.task_below_caller(sender, target)? {
    return Err(StoreError::archived(target));
  }
  let ancestors = store.ancestor_ids(target)?;
  let mut path = vec![path_node(store, target).await?];
  for node_id in ancestors.iter().take_while(|id| id.as_str() != sender) {
    path.push(path_node(store, node_id).await?);
  }
  let sender_node = path_node(store, sender).await?;
  let sender_is_running_manager = sender_node.manager && sender_node.task_state == "open";
  outcome(target, verdict(sender_is_running_manager, &path, no_wake))
}

async fn path_node(store: &Store, session_id: &str) -> StoreResult<PathNode> {
  let meta = store.load_task_meta(session_id).await?;
  let state = store.node_state(session_id)?;
  Ok(PathNode {
    session_id: session_id.to_string(),
    manager: meta.profile == TaskProfile::Manager,
    task_state: state.task_state()?.to_string(),
    close_actor: state.latest_close_actor()?,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn node(session_id: &str, task_state: &str, close_actor: Option<&str>) -> PathNode {
    PathNode {
      session_id: session_id.to_string(),
      manager: true,
      task_state: task_state.to_string(),
      close_actor: close_actor.map(str::to_string),
    }
  }

  #[test]
  fn an_archive_by_the_session_its_manager_or_the_server_reopens_each_archived_node() {
    for actor in [ACTOR_SYSTEM, ACTOR_AGENT, ACTOR_SERVER] {
      let path =
        [node("grandchild", "archived", Some(actor)), node("child", "archived", Some(actor))];
      assert_eq!(verdict(true, &path, false), Verdict::Reopen, "{actor}");
    }
  }

  #[test]
  fn a_user_archive_or_a_record_without_an_actor_refuses_and_names_the_node_the_user_archived() {
    let by_user = [node("child", "archived", Some(ACTOR_USER))];
    assert_eq!(verdict(true, &by_user, false), Verdict::ArchivedByUser("child".to_string()));
    let unknown = [node("child", "archived", None)];
    assert_eq!(verdict(true, &unknown, false), Verdict::ArchivedByUser("child".to_string()));
    let ancestor =
      [node("child", "archived", Some(ACTOR_AGENT)), node("parent", "archived", Some(ACTOR_USER))];
    assert_eq!(verdict(true, &ancestor, false), Verdict::ArchivedByUser("parent".to_string()));
  }

  #[test]
  fn no_wake_reopens_nothing_and_a_sender_or_path_that_is_not_a_running_manager_is_ended() {
    let path = [node("child", "archived", Some(ACTOR_SYSTEM))];
    assert_eq!(verdict(true, &path, true), Verdict::NoWake);
    assert_eq!(verdict(false, &path, false), Verdict::Ended);
    let worker = [PathNode { manager: false, ..node("worker", "archived", Some(ACTOR_AGENT)) }];
    assert_eq!(verdict(true, &worker, false), Verdict::Ended);
    let completed = [node("child", "completed", Some(ACTOR_AGENT))];
    assert_eq!(verdict(true, &completed, false), Verdict::Ended);
  }

  #[test]
  fn the_refusal_for_a_user_archive_names_the_user_and_the_unarchive_click() {
    let refusal = outcome("child", Verdict::ArchivedByUser("child".to_string())).unwrap_err();
    let text = refusal.to_string();
    assert!(
      text.contains("archived by the user") && text.contains("Unarchive click on child"),
      "{text}"
    );
    let below =
      outcome("child", Verdict::ArchivedByUser("parent".to_string())).unwrap_err().to_string();
    assert!(
      below.contains("sits below parent") && below.contains("Unarchive click on child"),
      "{below}"
    );
  }
}
