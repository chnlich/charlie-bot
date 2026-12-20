//! The host gate of a scheduled task, and the Waiting on you items that the gate's hosts derive.
//!
//! A prompt task that names an `improve_host` probes that host before the fire reaches its bound session. The session's
//! round, a worker that the session dispatches, then logs into that host. A bound delegation of a prompt task checks the
//! same probe through `hold_reason`, so one check holds both paths. The host is the task's own key, so the gate reads the
//! same host whichever pool member a round selects.
//! A host that awaits the user's approval holds the fire: the fire records one skip, and no session turn starts. Nothing
//! is stored for the hold. The Waiting on you read derives one item per holder session and host from the host state and
//! the enabled tasks. The item shows while the host awaits approval and is gone once it does not. Master, steps and
//! handler tasks cannot name a host (the loader refuses the key on them), so they probe no host.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context;
use charliebot_compat::host_auth_page::{PAGE_PATH, login_row_link};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{HostLogin, OpenWaitingRow};
use charliebot_services::host_row::HostLoginRow;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;

use crate::config::ScheduledTaskConfig;
use crate::loader;

/// The reason a fire of `task` waits, or `None` when the fire runs. A host that awaits approval holds the fire. A host
/// that answers ok or is unreachable does not, so an unreachable host fails the round as it does without the gate.
pub(crate) async fn hold_reason(
  features: &FeatureContext,
  task: &ScheduledTaskConfig,
) -> anyhow::Result<Option<String>> {
  let Some(alias) = task_host(task) else {
    return Ok(None);
  };
  let probe = features.hooks.host_probe_reader()?;
  let login = probe(features, alias).await?;
  Ok(
    login
      .awaits_approval
      .then(|| format!("host {} is {}: {}", login.alias, login.status, login.detail)),
  )
}

/// The derived Waiting on you items (`registry.derived_waiting_items`).
pub(crate) fn derived_waiting_rows(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  Box::pin(derived_rows(features))
}

/// The host a fire of `task` logs into: the task's `improve_host`. `None` for a task whose round runs on this host.
fn task_host(task: &ScheduledTaskConfig) -> Option<&str> {
  task.improve_host.as_deref()
}

/// The lifecycle state of `session_id` from the checkpoint-backed status read, which the status subtree also uses. It
/// runs on the blocking pool, so a read that scans a cold history does not stall the async worker.
async fn status_state(features: &FeatureContext, session_id: &str) -> anyhow::Result<String> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  Ok(tokio::task::spawn_blocking(move || store.status_task_state(&session_id)).await??)
}

/// One Waiting on you item per holder session and host that awaits approval, for each enabled task on that host whose bound
/// session is open.
async fn derived_rows(features: &FeatureContext) -> anyhow::Result<Vec<OpenWaitingRow>> {
  let cfg = features.config.get()?;
  let snapshot = loader::read_snapshot(features, &cfg)?;
  let mut hosted = Vec::new();
  let enabled_tasks = snapshot.tasks.iter().filter(|task| task.enabled);
  for task in enabled_tasks {
    if let Some(alias) = task_host(task) {
      hosted.push((task, alias.to_string()));
    }
  }
  if hosted.is_empty() {
    return Ok(Vec::new());
  }
  let read_logins = features.hooks.host_logins_reader()?;
  let logins = read_logins(features)?;
  let read_rows = features.hooks.host_row_readers()?.rows;
  let catalog = read_rows(features)?;
  let mut seen = HashSet::new();
  let mut rows = Vec::new();
  for (task, alias) in hosted {
    let Some(bound) = task.session_id.as_deref() else {
      continue;
    };
    if status_state(features, bound).await? != "open" {
      continue;
    }
    let Some(login) =
      logins.iter().find(|login| login.alias == alias).filter(|login| login.awaits_approval)
    else {
      continue;
    };
    let holder_id = holder_of(features, bound).await?;
    if seen.insert((holder_id.clone(), alias.clone())) {
      rows.push(wait_row(holder_id, login, &catalog, &task.name)?);
    }
  }
  Ok(rows)
}

/// The session that holds a bound task's waits: the bound session's parent while that parent is open, else the bound
/// session itself. A session that cron auto-binds has no parent.
async fn holder_of(features: &FeatureContext, bound: &str) -> anyhow::Result<String> {
  let meta = features
    .store
    .load_meta(bound)
    .await?
    .with_context(|| format!("bound session {bound} does not exist"))?;
  if let Some(parent_id) = meta.task_parent_id.as_deref()
    && status_state(features, parent_id).await? == "open"
  {
    let parent = features
      .store
      .load_meta(parent_id)
      .await?
      .with_context(|| format!("task parent {parent_id} does not exist"))?;
    return Ok(parent.id);
  }
  Ok(meta.id)
}

/// The derived item of one host for the session that holds it, fired by the task `task`. Its context is the probe's
/// first line, and its start time is the moment the host's verdict last changed. Its link names the login row bound to
/// the host, so the item merges with that login's other waits; a host that no login renews links the page itself.
fn wait_row(
  holder_id: String,
  login: &HostLogin,
  catalog: &[HostLoginRow],
  task: &str,
) -> anyhow::Result<OpenWaitingRow> {
  let link = match catalog.iter().find(|row| row.alias.as_deref() == Some(login.alias.as_str())) {
    Some(row) => login_row_link(&row.name),
    None => PAGE_PATH.to_string(),
  };
  Ok(OpenWaitingRow {
    session_id: holder_id,
    text: format!("Approve the ssh login to {} on {PAGE_PATH}", login.alias),
    context: Some(login.detail.lines().next().unwrap_or_default().to_string()),
    link: Some(link),
    since: UtcDateTime::parse(&login.last_change_at)?,
    task: Some(task.to_string()),
  })
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_services::hooks::HostLogin;
  use charliebot_store::metadata::UtcDateTime;
  use serde_json::json;

  use super::{derived_waiting_rows, hold_reason};
  use crate::loader;
  use crate::test_support::{
    archive_task, child_manager, feature_context_with_login_hosts, manager, set_host_login,
    write_prompted_task,
  };

  const SINCE: &str = "2026-11-01T21:43:00-07:00";
  const DETAIL: &str = "Synthetic login check\nhttps://login.example.internal/check";

  fn verdict(alias: &str, status: &str, since: &str) -> HostLogin {
    HostLogin {
      alias: alias.to_string(),
      status: status.to_string(),
      detail: DETAIL.to_string(),
      last_change_at: since.to_string(),
      awaits_approval: matches!(
        status,
        "needs-interactive-auth" | "needs-okta" | "router-rejected"
      ),
    }
  }

  fn task(session_id: &str, host: &str, enabled: bool) -> serde_json::Value {
    json!({
      "cron": "0 3 * * *", "mode": "worker", "enabled": enabled,
      "timezone": "UTC", "session_id": session_id, "improve_host": host,
    })
  }

  #[tokio::test]
  async fn a_host_wait_derives_one_item_per_holder_and_host_and_clears_when_the_host_answers_ok() {
    let (_home, tasks) =
      feature_context_with_login_hosts(&["synthetic-login-host", "synthetic-other-host"]);
    let features = Arc::clone(&tasks.features);
    let home = features.config.get().unwrap().charliebot_home.clone();
    let root = manager(&features, "derive-root").await.unwrap();
    let node_a = child_manager(&features, &root.id, "derive-node-a").await.unwrap();
    let node_b = child_manager(&features, &root.id, "derive-node-b").await.unwrap();
    write_prompted_task(&home, "task-a", &task(&node_a.id, "synthetic-login-host", true));
    write_prompted_task(&home, "task-b", &task(&node_b.id, "synthetic-login-host", true));
    write_prompted_task(&home, "task-c", &task(&node_b.id, "synthetic-other-host", true));

    assert!(derived_waiting_rows(&features).await.unwrap().is_empty(), "no host has answered");
    set_host_login(&home, verdict("synthetic-login-host", "needs-interactive-auth", SINCE));
    let rows = derived_waiting_rows(&features).await.unwrap();
    assert_eq!(
      rows.len(),
      1,
      "two enabled tasks on one host under one parent share one item: {rows:?}"
    );
    let row = &rows[0];
    assert_eq!(row.session_id, root.id);
    assert_eq!(row.text, "Approve the ssh login to synthetic-login-host on /host-auth");
    assert_eq!(row.context.as_deref(), Some("Synthetic login check"));
    assert_eq!(row.link.as_deref(), Some("/host-auth#login:synthetic-login-host"));
    assert!(row.task.is_some(), "the derived item names the task that fires it: {row:?}");
    assert_eq!(row.since.to_str(), UtcDateTime::parse(SINCE).unwrap().to_str());

    set_host_login(&home, verdict("synthetic-other-host", "needs-okta", SINCE));
    let rows = derived_waiting_rows(&features).await.unwrap();
    assert_eq!(rows.len(), 2, "a second host waiting adds its own item: {rows:?}");
    assert!(rows.iter().all(|row| row.session_id == root.id));

    set_host_login(&home, verdict("synthetic-login-host", "ok", "2026-11-02T08:00:00+00:00"));
    let rows = derived_waiting_rows(&features).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].text, "Approve the ssh login to synthetic-other-host on /host-auth");

    write_prompted_task(&home, "task-c", &task(&node_b.id, "synthetic-other-host", false));
    assert!(
      derived_waiting_rows(&features).await.unwrap().is_empty(),
      "a disabled task holds no item"
    );
  }

  #[tokio::test]
  async fn a_bound_session_without_an_open_parent_holds_its_own_item() {
    let (_home, tasks) = feature_context_with_login_hosts(&["synthetic-login-host"]);
    let features = Arc::clone(&tasks.features);
    let home = features.config.get().unwrap().charliebot_home.clone();
    let root = manager(&features, "orphan-root").await.unwrap();
    let node = child_manager(&features, &root.id, "orphan-node").await.unwrap();
    write_prompted_task(&home, "orphan", &task(&node.id, "synthetic-login-host", true));
    set_host_login(&home, verdict("synthetic-login-host", "needs-interactive-auth", SINCE));

    let rows = derived_waiting_rows(&features).await.unwrap();
    assert_eq!(
      rows.iter().map(|row| row.session_id.as_str()).collect::<Vec<_>>(),
      [root.id.as_str()]
    );

    archive_task(&features, &root.id).await;
    let rows = derived_waiting_rows(&features).await.unwrap();
    assert_eq!(
      rows.iter().map(|row| row.session_id.as_str()).collect::<Vec<_>>(),
      [node.id.as_str()],
      "{rows:?}"
    );
  }

  #[tokio::test]
  async fn an_open_parent_without_its_session_record_still_errors() {
    let (_home, tasks) = feature_context_with_login_hosts(&["synthetic-login-host"]);
    let features = Arc::clone(&tasks.features);
    let home = features.config.get().unwrap().charliebot_home.clone();
    let root = manager(&features, "missing-parent-record-root").await.unwrap();
    let node = child_manager(&features, &root.id, "missing-parent-record-node").await.unwrap();
    write_prompted_task(
      &home,
      "missing-parent-record",
      &task(&node.id, "synthetic-login-host", true),
    );
    set_host_login(&home, verdict("synthetic-login-host", "needs-interactive-auth", SINCE));

    std::fs::remove_file(features.store.metadata_path(&root.id))
      .expect("the parent session record is removed");
    features.store.invalidate_cache(&root.id);

    let error = derived_waiting_rows(&features).await.unwrap_err();
    assert!(
      format!("{error:#}").contains(&format!("task parent {} does not exist", root.id)),
      "{error:#}"
    );
  }

  #[tokio::test]
  async fn a_router_rejected_host_holds_every_fire_until_it_answers_ok() {
    let (_home, tasks) = feature_context_with_login_hosts(&["synthetic-login-host"]);
    let features = Arc::clone(&tasks.features);
    let home = features.config.get().unwrap().charliebot_home.clone();
    let root = manager(&features, "router-root").await.unwrap();
    let node = child_manager(&features, &root.id, "router-node").await.unwrap();
    write_prompted_task(&home, "router-task", &task(&node.id, "synthetic-login-host", true));
    let cfg = features.config.get().unwrap();
    let snapshot = loader::read_snapshot(&features, &cfg).unwrap();
    let scheduled = snapshot
      .tasks
      .iter()
      .find(|task| task.improve_host.as_deref() == Some("synthetic-login-host"))
      .expect("the prompted task names the host");

    set_host_login(&home, verdict("synthetic-login-host", "router-rejected", SINCE));
    assert!(
      hold_reason(&features, scheduled).await.unwrap().is_some(),
      "a router rejection holds the fire"
    );
    assert!(
      hold_reason(&features, scheduled).await.unwrap().is_some(),
      "and so does each later fire"
    );

    set_host_login(&home, verdict("synthetic-login-host", "ok", "2026-11-19T10:00:00+00:00"));
    assert!(
      hold_reason(&features, scheduled).await.unwrap().is_none(),
      "an ok host releases the fire"
    );
  }

  #[tokio::test]
  async fn a_host_wait_over_archived_history_reads_no_full_fold() {
    let (_home, tasks) = feature_context_with_login_hosts(&["synthetic-login-host"]);
    let features = Arc::clone(&tasks.features);
    let home = features.config.get().unwrap().charliebot_home.clone();
    let root = manager(&features, "archived-root").await.unwrap();
    let node = child_manager(&features, &root.id, "archived-node").await.unwrap();
    for turn in 0..50 {
      let content = format!("{turn:03} archived turn");
      features
        .store
        .append_chat_event(&node.id, json!({"type": "user", "content": content}))
        .await
        .unwrap();
    }
    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    features.store.archive_events_before(&node.id, far_future).await.unwrap().unwrap();
    features
      .store
      .append_chat_event(&node.id, json!({"type": "user", "content": "live turn"}))
      .await
      .unwrap();
    features.store.invalidate_cache(&node.id);
    features.store.clear_chat_events_cache(&node.id);
    write_prompted_task(&home, "archived-task", &task(&node.id, "synthetic-login-host", true));
    set_host_login(&home, verdict("synthetic-login-host", "needs-interactive-auth", SINCE));

    let before = features.store.history_work();
    let rows = derived_waiting_rows(&features).await.unwrap();
    let after = features.store.history_work();
    assert_eq!(rows.len(), 1, "the host wait still derives its item: {rows:?}");
    assert_eq!(
      after.node_state_full_folds, before.node_state_full_folds,
      "the host gate read the bound session's state through a full fold of its archived history"
    );
    assert_eq!(after.full_folds, before.full_folds, "the host gate folded the archived history");
    assert_eq!(
      features.store.status_task_state(&node.id).unwrap(),
      features.store.task_state(&node.id).unwrap(),
      "the checkpoint-backed state answers what the full fold answers"
    );
  }
}
