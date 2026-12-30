//! The start-up repair of a listener move that a server death cut after its copies reached the disk.
//!
//! The copies have the originals' event ids, and the listener file changes last. So a pending input of a chat place in
//! session B is the copy of a cut move when the place's listener file names another session A and A's history holds the
//! same id. The repair finishes that move from A to B with the move's own steps: the `listener_moved` record in A for
//! the ids that A still has pending, the listener file, and B's arrival record. A may be open, closed or refused; a B
//! that can run no turn leaves the place with A.
//!
//! The repair runs before anything at a start that can claim an input: the sequence controllers' takeovers, the node
//! passes' re-attaches and the launches.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use charliebot_core::event_types;
use charliebot_services::StartupStop;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::boot_proof::{BootProof, SkipProofSource};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::listener_moved::{self, Departure};
use charliebot_store::{ScannedLiveFacts, Store};
use serde_json::Value;

use super::shared::{blocking_batch, scan_node};
use crate::execution::TaskExecutionAdapter;
use crate::listener_inputs::waiting_inputs_of_place;

/// The scans the repair made, by session, which the walk's fact scans take over.
pub(super) type RepairScans = HashMap<String, ScannedLiveFacts>;

/// The copies that one session holds of one place's cut move.
struct CutMove {
  /// The file as the move left it, naming the session it was moving from.
  file: ListenerFile,
  scope: &'static str,
  inputs: Vec<Value>,
}

/// Finishes every cut move. A failure for one session is logged and the other sessions are still repaired.
pub(super) async fn repair_unfinished_moves(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_dirs: Vec<PathBuf>,
  proof: Arc<BootProof>,
  stop: &StartupStop,
) -> anyhow::Result<RepairScans> {
  let scan_features = Arc::clone(features);
  let (session_dirs, scans) =
    blocking_batch("recovery_move_scan", session_dirs, None, stop, move |session_dir| {
      scan_open_node(&scan_features.store, session_dir, &proof)
    })
    .await?;
  let mut kept = RepairScans::new();
  let Some(scans) = scans else {
    return Ok(kept);
  };
  for (session_dir, scan) in session_dirs.iter().zip(scans) {
    // A session with no cut move awaits nothing here. Without this yield, a runtime with one worker would
    // not run the signal task until the loop ends.
    tokio::task::yield_now().await;
    if stop.is_cancelled() {
      break;
    }
    let session_id = session_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let repaired = async {
      let Some(scan) = scan? else {
        return Ok(());
      };
      if let Some(scan) = scan {
        features.store.seal_scanned_facts(&session_id, &scan)?;
        kept.insert(session_id.clone(), scan);
      }
      finish_moves_into(features, adapter, &session_id).await
    }
    .await;
    if let Err(error) = repaired {
      tracing::error!(
        target: "charliebot_tasks",
        session_id = %session_id,
        error = %format!("{error:#}"),
        "task_recovery_move_repair_failed"
      );
    }
  }
  Ok(kept)
}

/// The fact scan of an open task node, the only kind of session that takes a place over. `None` for any other session;
/// `Some(None)` for a node with no scan to hand on. A session that the skip proof still covers is idle, so none of its
/// history is read.
fn scan_open_node(
  store: &Store,
  session_dir: &Path,
  proof: &BootProof,
) -> anyhow::Result<Option<Option<ScannedLiveFacts>>> {
  let Some(meta_identity) = SkipProofSource::metadata_file(session_dir) else {
    return Ok(None);
  };
  let session_id = session_dir
    .file_name()
    .and_then(|name| name.to_str())
    .with_context(|| format!("session directory name is not UTF-8: {}", session_dir.display()))?;
  if let Some(source) = SkipProofSource::read(session_dir, meta_identity)?
    && proof.served(session_id, &source).is_some()
  {
    return Ok(None);
  }
  let Some(meta) = store.get_session_cached_or_read_sync(session_id)? else {
    return Ok(None);
  };
  if store.task_state_fast(session_id)? != "open" || store.has_no_task_node(&meta)? {
    return Ok(None);
  }
  Ok(Some(scan_node(store, session_id)?))
}

async fn finish_moves_into(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  to: &str,
) -> anyhow::Result<()> {
  let store = &features.store;
  let cut_moves = cut_moves_into(features, adapter, to)?;
  if cut_moves.is_empty() || store.closed_ancestor_blocker(to)?.is_some() {
    return Ok(());
  }
  for ((platform, key), mut cut) in cut_moves {
    let _place = store.place_locks([(platform, key.as_str())]).await;
    // Copies are individual appends. A crash can leave only a prefix in the destination.
    let waiting =
      waiting_inputs_of_place(features, &adapter.dispatch, &cut.file.session_id, platform, &key)?;
    let unrecorded: Vec<_> = waiting
      .iter()
      .map(|input| input["id"].as_str().context("waiting message has no id").map(str::to_owned))
      .collect::<anyhow::Result<_>>()?;
    let missing: Vec<_> = waiting
      .into_iter()
      .filter(|input| !cut.inputs.iter().any(|copy| copy["id"] == input["id"]))
      .collect();
    if !missing.is_empty() {
      let guard = store.control_lock_with_facts(&[to]).await?;
      listener_moved::copy_waiting_inputs(store, &guard, to, &missing)?;
      guard.release().await?;
      cut.inputs.extend(missing);
    }
    let departure = Departure {
      platform: platform.to_string(),
      label: cut.file.label.clone(),
      scope: cut.scope.to_string(),
      kind: event_types::LISTENER_MOVED_AWAY,
      to: Some((to.to_string(), store.session_name(to).await?)),
      inputs: store.hold_inputs(&cut.inputs)?,
      key,
      file: cut.file,
    };
    if !unrecorded.is_empty() {
      let guard = store.control_lock_with_facts(&[to]).await?;
      departure.record(store, &guard, &unrecorded)?;
      guard.release().await?;
    }
    listener_moved::repoint(store, &[&departure]).await?;
    tracing::info!(
      target: "charliebot_tasks",
      session_id = to,
      from = %departure.file.session_id,
      platform,
      place = %departure.key,
      messages = departure.inputs.ids.len(),
      "task_recovery_unfinished_move_repaired"
    );
  }
  Ok(())
}

/// The cut moves into `to`, by platform and place, from its pending inputs. Every moved input names its place in its
/// platform block, so only such an input reads a listener file.
fn cut_moves_into(
  features: &FeatureContext,
  adapter: &TaskExecutionAdapter,
  to: &str,
) -> anyhow::Result<BTreeMap<(&'static str, String), CutMove>> {
  let store = &features.store;
  let mut cut_moves = BTreeMap::new();
  for input in adapter.dispatch.all_pending_inputs(to)? {
    let input = input.to_value();
    let Some(id) = input["id"].as_str() else {
      continue;
    };
    for (platform, hook) in features.hooks.listener_platforms() {
      let Some(key) = input[platform][event_types::LISTENER_PLACE].as_str() else {
        continue;
      };
      let home = &store.config().charliebot_home;
      let Some(file) = listener_files::read_listener(home, platform, key)? else {
        continue;
      };
      if file.session_id == to || !store.stored_event_present_sync(&file.session_id, id)? {
        continue;
      }
      cut_moves
        .entry((platform, key.to_string()))
        .or_insert_with(|| CutMove { file, scope: hook.scope_of_key(key), inputs: Vec::new() })
        .inputs
        .push(input.clone());
    }
  }
  Ok(cut_moves)
}
