//! The switch prewarm's reads of the first session list: each listed row's probe (trigger files, contribution flags,
//! task-tree activity), then what each row renders from, as the list route reads them. The rows are the list route's:
//! a closed session keeps `active` as its stored status, and the task tree's archive leaves it out.
//!
//! The sequence controllers' row fields are left out: a controller reads the server's task objects, which the
//! prewarm's process does not build. They come from the controllers' own few config files.

use std::collections::HashMap;
use std::sync::Arc;

use charliebot_core::parallel_walk;
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::SessionStatus;
use charliebot_store::{Store, StoreResult, layout, trigger_files};

use super::PAGE_PROJECTION;
use super::page_rows::row_inputs;
use crate::sidebar::{self, SidebarFields};
use crate::sidebar_probe;

/// Read what the first session list reads. Each row is probed alone first, so a row that fails is named in a warn line
/// and the other rows are still read; the list itself fails on such a row.
///
/// One unreadable history fails the task-tree index build, so the list cannot be selected. Every stored-active row is
/// then probed, closed ones too, so that each file that cannot be read is named, and the error is returned.
pub fn read_first_list(store: &Arc<Store>, registry: &Arc<RuntimeHooks>) -> StoreResult<()> {
  let listed = store.list_session_rows(Some(SessionStatus::Active), None, Some(false));
  let rows = match &listed {
    Ok(rows) => rows.clone(),
    Err(_) => {
      let (stored, _) = store.load_session_metas_snapshot_versioned(Some(SessionStatus::Active))?;
      stored.as_ref().clone()
    }
  };
  parallel_walk::map(&rows, |meta| {
    if let Err(error) = sidebar_probe::probe(store, registry, &meta.id) {
      tracing::warn!(session_id = %meta.id, error = %error, "first_list_prewarm_failed");
    }
    // The probe counts an unreadable trigger file as absent and says so at debug level only. This read, from the page
    // cache the probe filled, names it.
    let triggers_dir = layout::triggers_dir(&store.session_dir(&meta.id));
    if let Err(error) = trigger_files::read_trigger_files(&triggers_dir) {
      tracing::warn!(session_id = %meta.id, error = %format!("{error:#}"), "first_list_prewarm_failed");
    }
  });
  let listed = listed?;
  store.subtree_roots_shared()?;
  let fields = SidebarFields { running: true, trigger: true, plan: true, waiting: true };
  let derived = sidebar::resolve_sidebar_state(store, registry, &listed, fields, false)?;
  row_inputs(store, &listed, &derived, &HashMap::new(), PAGE_PROJECTION)?;
  Ok(())
}
