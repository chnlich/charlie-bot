//! Which listed sessions run now: the one rule that the concurrency badge counts and the home page lists.

use std::sync::Arc;

use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{HAS_RUNNING_TASKS, SessionMetadata, SessionStatus};
use charliebot_store::request_probe::Lap;
use charliebot_store::{SharedSubtreeRoots, Store, StoreResult};
use serde_json::Value;

use crate::sidebar::{self, SidebarFields};

/// The sessions the Workspace page lists, and those of them that run now: a live run or a busy turn.
#[allow(clippy::type_complexity)]
pub(crate) fn running_rows(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  roots: &SharedSubtreeRoots,
) -> StoreResult<(Vec<Arc<SessionMetadata>>, Vec<Arc<SessionMetadata>>)> {
  let listing = Lap::start(|p| &mut p.row_list);
  let mut listed = store.list_session_rows(Some(SessionStatus::Active), None, Some(false))?;
  listed.retain(|row| listed_in_a_tab(roots, &row.id));
  drop(listing);
  let running = filter_running(store, registry, &listed)?;
  Ok((listed, running))
}

fn filter_running(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  listed: &[Arc<SessionMetadata>],
) -> StoreResult<Vec<Arc<SessionMetadata>>> {
  let derived = sidebar::resolve_sidebar_state(
    store,
    registry,
    listed,
    SidebarFields { running: true, trigger: false, plan: false, waiting: false },
    false,
  )?;
  Ok(
    listed
      .iter()
      .filter(|row| {
        let has_running_tasks = derived
          .get(&row.id)
          .and_then(|entry| entry.get(HAS_RUNNING_TASKS))
          .and_then(Value::as_bool)
          .unwrap_or(false);
        has_running_tasks || store.busy_since(&row.id).is_some()
      })
      .cloned()
      .collect(),
  )
}

/// Home includes running sessions outside the sidebar tabs, including scheduled work.
pub fn running_sessions(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
) -> StoreResult<Vec<Arc<SessionMetadata>>> {
  let active = store.list_session_rows(Some(SessionStatus::Active), None, None)?;
  filter_running(store, registry, &active)
}

/// Whether one active row appears in a sidebar tab. The Workspace tab lists the rows outside every owned subtree. A
/// view's tab (the Threads tab for chat threads) lists that view's rows and their descendants.
fn listed_in_a_tab(roots: &SharedSubtreeRoots, session_id: &str) -> bool {
  roots.views.values().any(|members| members.contains_key(session_id))
    || !roots.sequence.contains_key(session_id)
}
