//! Daily report of work that has stood still for a day.
use std::collections::HashSet;
use std::sync::Arc;

use charliebot_core::{event_types, instance_zone};
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_store::TaskTreeSnapshot;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_triggers::triggers::TriggerManager;
use time::Duration;

use crate::handoff::OPEN;
use crate::pending_wake::{RUNNING, session_metadata, trigger_holds_wake_sync};
use crate::status_record::{effective_waiting, read_stored};

/// The first line of the message, which the skill `project` matches by its name.
const HEADER: &str = "project-wake: this work in your project stood still for a day. Skill project, section Run, says how to handle it.";

pub fn register(
  hooks: &mut RuntimeHooks,
  triggers: &Late<TriggerManager>,
) -> Result<(), HookError> {
  let triggers = triggers.clone();
  hooks.scheduled_handler("project_wake", move |features, _| {
    let triggers = triggers.get();
    Box::pin(async move { run(features, &triggers, UtcDateTime::now()).await })
  })
}

pub(crate) async fn run(
  features: Arc<FeatureContext>,
  triggers: &TriggerManager,
  now: UtcDateTime,
) -> anyhow::Result<String> {
  let date = instance_zone::day_text_of_stamp(&now.to_str())?;
  let store = features.store.clone();
  let tree = Arc::new(tokio::task::spawn_blocking(move || store.task_tree_snapshot()).await??);
  let mut failures = Vec::new();
  for lead in tree.subtree_prompt_sessions() {
    let id = &lead.id;
    let features = features.clone();
    let tree = tree.clone();
    let project = id.clone();
    let result = async {
      let report =
        tokio::task::spawn_blocking(move || report(&features, &tree, &project, now)).await??;
      if let Some(text) = report {
        let key = format!("project-wake:{id}:{date}");
        triggers.admit_wake(id, &key, &text).await?;
      }
      Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
      tracing::error!(project = %id, %error, "project wake failed");
      failures.push(format!("{id} {error:#}"));
    }
  }
  anyhow::ensure!(failures.is_empty(), "project wake failed for {}", failures.join(", "));
  Ok(String::new())
}

#[derive(Default)]
struct Report {
  lines: Vec<String>,
  waiting: HashSet<String>,
  stopped: bool,
}

fn report(
  features: &FeatureContext,
  tree: &TaskTreeSnapshot,
  id: &str,
  now: UtcDateTime,
) -> anyhow::Result<Option<String>> {
  let store = &features.store;
  let lead = tree.meta(id)?;
  if !store.project_brief(lead)? || store.task_state_fast(id)? != OPEN {
    return Ok(None);
  }
  let mut report = Report::default();
  report.visit(features, tree, lead, true, now)?;
  if !report.stopped {
    if report.waiting.is_empty() {
      return Ok(None);
    }
    let prefix = format!("project-wake:{id}:");
    for event in store.load_all_facts_view_sync(id)?.iter() {
      if event.get("type").and_then(|v| v.as_str()) != Some(event_types::SCHEDULED_TRIGGER)
        || !event.get("id").and_then(|v| v.as_str()).is_some_and(|s| s.starts_with(&prefix))
      {
        continue;
      }
      if let Some(content) = event.get("content").and_then(|v| v.as_str()) {
        for line in content.lines() {
          if let Some(item) =
            line.strip_prefix("Waiting ").and_then(|s| s.split_whitespace().next())
          {
            report.waiting.remove(item);
          }
        }
      }
    }
    if report.waiting.is_empty() {
      return Ok(None);
    }
  }
  Ok(Some(format!("{HEADER}\n{}", report.lines.join("\n"))))
}

impl Report {
  // Return activity to every ancestor, even when this session has no work of its own.
  fn visit(
    &mut self,
    features: &FeatureContext,
    tree: &TaskTreeSnapshot,
    meta: &SessionMetadata,
    root: bool,
    now: UtcDateTime,
  ) -> anyhow::Result<bool> {
    let store = &features.store;
    let id = &meta.id;
    let mut active = store.task_tree_activity(id)?.work_state == RUNNING
      || trigger_holds_wake_sync(features, id, false)?;
    for child in tree.child_ids(Some(id)) {
      active |= self.visit(features, tree, tree.meta(child)?, false, now)?;
    }
    if !root && store.task_state_fast(id)? != OPEN {
      return Ok(active);
    }
    let old = |since: UtcDateTime| now.into_inner() - since.into_inner() >= Duration::DAY;
    let name = meta.name.replace(['\n', '\r'], " ");
    let status = read_stored(&session_metadata(features, id)?)?;
    if let Some(status) = &status {
      for item in effective_waiting(status) {
        let since = item.since.unwrap_or(status.updated_at);
        if old(since) {
          let key = crate::waiting_id::item_id(&item);
          let text = item.text.replace(['\n', '\r'], " ");
          self
            .lines
            .push(format!("Waiting {key} — {name} ({id}) since {} — {text}", since.to_str()));
          self.waiting.insert(key);
        }
      }
      if !status.waiting.is_empty() || status.remaining.is_empty() {
        return Ok(active);
      }
    }
    if !root && !active && crate::reply::is_manager_session(meta) {
      let since = store
        .list_run_records_sync(id)?
        .iter()
        .filter_map(|r| r.ended_at)
        .max()
        .unwrap_or(meta.created_at);
      if old(since) {
        let next = status
          .as_ref()
          .map_or("No stored status", |s| s.remaining[0].as_str())
          .replace(['\n', '\r'], " ");
        self.lines.push(format!("Stopped — {name} ({id}) since {} — {next}", since.to_str()));
        self.stopped = true;
      }
    }
    Ok(active)
  }
}
