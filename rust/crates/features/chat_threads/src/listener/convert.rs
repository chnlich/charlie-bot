//! The one-time conversion of thread sessions to listener files.
//!
//! Before listener files, a thread session kept its read point in a watermark field of its metadata. The conversion moves
//! each such session onto a listener file. It is a one-time migration, removed with the watermark fields in W8: a start
//! converts the sessions that still carry a watermark, and a converted session carries none, so later starts skip it.
//!
//! The order is fixed. ① Write each session's listener file from the session's current watermark. Then record the old
//! follow triggers the sessions hold and the three old watermark values in the backup file. ② Cancel those triggers.
//! ③ Clear the watermark values last. A crash before ③ leaves the sessions marked, and the next start repeats ①② from
//! the watermarks as they then stand, since an older release may advance a watermark until the new release starts.
//! The conversion makes no platform call, so a platform outage cannot hold the start; the start fails only when the
//! conversion cannot write its own files, or when the stored records break a rule the plan checks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::fsutil::atomic_write_text;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_registry::FeatureContext;
use charliebot_registry::Registry;
use charliebot_registry::listener::ListenerPlatform;
use charliebot_store::Store;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime, read_session_metadata};
use charliebot_store::trigger_files::TriggerStatus;
use charliebot_triggers::triggers::TriggerManager;

use crate::listener::arrival::listener_label;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The backup file under the profile home: the three old watermark values and the cancelled trigger labels per session.
pub const BACKUP_FILE: &str = "listeners/conversion-backup.json";

/// The points of a conversion a caller can stop at, as a crash would (the tests inject the stop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checkpoint {
  ListenersWritten,
  BackupWritten,
  TriggersCancelled,
}

/// The backup file: per converted session, its old watermark values and the labels of the triggers its conversion cancels.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ConversionBackup {
  pub sessions: BTreeMap<String, BackupEntry>,
}

/// One session's entry in the backup file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupEntry {
  /// Each registered platform's watermark field and its value before the conversion.
  pub watermarks: BTreeMap<String, Value>,
  /// The labels of the old follow triggers the conversion cancelled for the session.
  pub cancelled_triggers: Vec<String>,
}

/// One session the conversion converts: the listener file it writes and the watermark fields it clears.
#[derive(Debug, Clone)]
pub struct Conversion {
  pub session_id: String,
  pub platform: &'static str,
  pub key: String,
  pub thread: String,
  pub label: String,
  pub watermark: String,
  pub wake_prefix: &'static str,
  pub watermarks: BTreeMap<String, Value>,
  /// The (owner, field) of each watermark the session holds, cleared last.
  pub cleared: Vec<(&'static str, &'static str)>,
}

/// The registered platforms as the conversion reads them: each name with its listener hook.
pub fn platform_list(registry: &Registry) -> Vec<(&'static str, Arc<dyn ListenerPlatform>)> {
  registry.listener_platforms().collect()
}

/// The sessions to convert, from their metadata records. A session carrying a watermark must hold exactly one thread
/// origin and its own watermark, and its origin must name a place; any other shape is an error, not a skip. Two sessions
/// on one place are an error too.
pub fn plan(
  metas: &[SessionMetadata],
  platforms: &[(&'static str, Arc<dyn ListenerPlatform>)],
) -> Result<Vec<Conversion>> {
  let mut plans = Vec::new();
  let mut places: BTreeMap<(&'static str, String), String> = BTreeMap::new();
  for meta in metas {
    let watermarks: BTreeMap<String, Value> = platforms
      .iter()
      .map(|(_, listener)| {
        let field = listener.watermark_field();
        (field.to_string(), meta.extra(field).cloned().unwrap_or(Value::Null))
      })
      .collect();
    if watermarks.values().all(Value::is_null) {
      continue;
    }
    let owners: Vec<(&'static str, Arc<dyn ListenerPlatform>)> = platforms
      .iter()
      .filter(|(_, listener)| meta.extra(listener.origin_field()).is_some_and(|origin| !origin.is_null()))
      .cloned()
      .collect();
    let [(platform, listener)] = owners.as_slice() else {
      bail!("session {} carries a watermark with {} thread origins; expected one", meta.id, owners.len());
    };
    let field = listener.watermark_field();
    let watermark = match watermarks.get(field) {
      Some(Value::String(value)) => value.clone(),
      _ => bail!("session {} carries no {platform} watermark", meta.id),
    };
    if let Some((other, _)) = watermarks.iter().find(|(name, value)| name.as_str() != field && !value.is_null()) {
      bail!("session {} carries the watermark {other} outside its {platform} origin", meta.id);
    }
    let origin = meta.extra(listener.origin_field()).cloned().unwrap_or(Value::Null);
    let place = listener.place();
    let key =
      (place.key_of)(&origin).with_context(|| format!("session {} origin names no {platform} place", meta.id))?;
    let thread =
      (place.thread_of)(&origin).with_context(|| format!("session {} origin names no {platform} thread", meta.id))?;
    if let Some(holder) = places.insert((platform, key.clone()), meta.id.clone()) {
      bail!("sessions {holder} and {} listen to the same {platform} place {key}", meta.id);
    }
    let cleared = platforms
      .iter()
      .filter(|(_, listener)| !watermarks[listener.watermark_field()].is_null())
      .map(|(owner, listener)| (*owner, listener.watermark_field()))
      .collect();
    plans.push(Conversion {
      session_id: meta.id.clone(),
      platform,
      key,
      thread,
      label: listener_label(meta),
      watermark,
      wake_prefix: listener.wake_prefix(),
      watermarks,
      cleared,
    });
  }
  Ok(plans)
}

/// Convert the sessions that still carry a watermark, in the order the module comment fixes. `checkpoint` runs at each
/// `Checkpoint`; a caller that returns an error there stops the conversion as a crash would. Returns the count converted.
pub async fn convert(features: &FeatureContext, mut checkpoint: impl FnMut(Checkpoint) -> Result<()>) -> Result<usize> {
  let platforms = platform_list(&features.registry);
  let metas = features.store.load_session_metas(None)?;
  let plans = plan(&metas, &platforms)?;
  if plans.is_empty() {
    return Ok(0);
  }
  let home = features.config.get()?.charliebot_home.clone();
  for conversion in &plans {
    if let Some(file) = listener_files::read_listener(&home, conversion.platform, &conversion.key)?
      && file.session_id != conversion.session_id
    {
      bail!("the {} place {} already listens in session {}", conversion.platform, conversion.key, file.session_id);
    }
  }

  {
    let guard = features.store.control_lock().await;
    for conversion in &plans {
      let file = ListenerFile {
        session_id: conversion.session_id.clone(),
        label: conversion.label.clone(),
        read_points: BTreeMap::from([(conversion.thread.clone(), conversion.watermark.clone())]),
      };
      listener_files::write_listener(&home, conversion.platform, &conversion.key, &file, &guard)?;
    }
  }
  checkpoint(Checkpoint::ListenersWritten)?;

  let triggers = features.startup.require::<Arc<TriggerManager>>().map_err(|error| anyhow::anyhow!("{error}"))?;
  let mut pending = Vec::new();
  for conversion in &plans {
    for trigger in triggers.list_triggers(&conversion.session_id).await? {
      if trigger.status == TriggerStatus::Pending && trigger.message.starts_with(conversion.wake_prefix) {
        pending.push((conversion.session_id.clone(), trigger.id, trigger.message));
      }
    }
  }
  record_backup(&home.join(BACKUP_FILE), &plans, &pending)?;
  checkpoint(Checkpoint::BackupWritten)?;

  for (session_id, trigger_id, _) in &pending {
    triggers.cancel_trigger(session_id, trigger_id).await?;
  }
  checkpoint(Checkpoint::TriggersCancelled)?;

  for conversion in &plans {
    for (owner, field) in &conversion.cleared {
      let values = Map::from_iter([((*field).to_string(), Value::Null)]);
      features.store.update_slot_fields_at(&conversion.session_id, owner, values, UtcDateTime::now()).await?;
    }
  }
  tracing::info!(event = "thread_listener_converted", sessions = plans.len());
  Ok(plans.len())
}

/// The startup step (`thread_listener_conversion`), registered after the archive policy's reconcile. The trigger manager
/// is in startup state from the earlier `trigger_manager` step, so the conversion finds it before recovery starts.
pub fn convert_step(features: Arc<FeatureContext>) -> BoxFuture<'static, Result<()>> {
  Box::pin(async move { convert(&features, |_| Ok(())).await.map(|_| ()) })
}

/// Merge this run's sessions and cancelled labels into the backup file and write it. A session already in the file keeps
/// the values it had before the first run, so a rerun after a crash keeps the originals.
fn record_backup(path: &Path, plans: &[Conversion], pending: &[(String, String, String)]) -> Result<()> {
  let mut backup = read_backup(path)?;
  for conversion in plans {
    let entry = backup
      .sessions
      .entry(conversion.session_id.clone())
      .or_insert_with(|| BackupEntry { watermarks: conversion.watermarks.clone(), cancelled_triggers: Vec::new() });
    let session_pending = pending.iter().filter(|(session_id, _, _)| session_id == &conversion.session_id);
    for (_, _, label) in session_pending {
      if !entry.cancelled_triggers.contains(label) {
        entry.cancelled_triggers.push(label.clone());
      }
    }
  }
  let text = serde_json::to_string_pretty(&backup)?;
  atomic_write_text(path, &format!("{text}\n"))
    .with_context(|| format!("write the conversion backup {}", path.display()))?;
  Ok(())
}

/// The backup file's content, or an empty backup when the file does not exist yet.
fn read_backup(path: &Path) -> Result<ConversionBackup> {
  if !path.exists() {
    return Ok(ConversionBackup::default());
  }
  let text = std::fs::read_to_string(path).with_context(|| format!("read the conversion backup {}", path.display()))?;
  serde_json::from_str(&text).with_context(|| format!("parse the conversion backup {}", path.display()))
}

/// Put the backed-up watermark values back on their sessions, through the store's slot update
/// (`charliebot listeners restore-conversion`). Run it with the server stopped. Returns the count of sessions restored.
pub async fn restore(
  store: &Store,
  platforms: &[(&'static str, Arc<dyn ListenerPlatform>)],
  backup_path: &Path,
) -> Result<usize> {
  if !backup_path.is_file() {
    bail!("no conversion backup at {}", backup_path.display());
  }
  let backup = read_backup(backup_path)?;
  for (session_id, entry) in &backup.sessions {
    let non_null_watermarks = entry.watermarks.iter().filter(|(_, value)| !value.is_null());
    for (field, value) in non_null_watermarks {
      let Some((owner, _)) = platforms.iter().find(|(_, listener)| listener.watermark_field() == field) else {
        bail!("the backup names the watermark {field}, which no listener platform owns");
      };
      let values = Map::from_iter([(field.clone(), value.clone())]);
      store.update_slot_fields_at(session_id, owner, values, UtcDateTime::now()).await?;
    }
  }
  Ok(backup.sessions.len())
}

/// The metadata records under a sessions directory, read from their files through the store's own reader. Nothing is
/// written.
pub fn read_session_metas(sessions_dir: &Path) -> Result<Vec<SessionMetadata>> {
  let mut metas = Vec::new();
  for entry in std::fs::read_dir(sessions_dir).with_context(|| format!("read {}", sessions_dir.display()))? {
    let path: PathBuf = entry?.path().join(METADATA_FILE_NAME);
    if !path.is_file() {
      continue;
    }
    let meta = read_session_metadata(&path)
      .with_context(|| format!("read {}", path.display()))?
      .with_context(|| format!("the record {} holds no metadata object", path.display()))?;
    metas.push(meta);
  }
  Ok(metas)
}

/// The number of sessions a conversion would convert against a profile home, counted from the home's metadata files.
/// Nothing is written (`charliebot listeners count-conversion`).
pub fn count_in_home(home: &Path, platforms: &[(&'static str, Arc<dyn ListenerPlatform>)]) -> Result<usize> {
  let metas = read_session_metas(&sessions_dir_in(home))?;
  Ok(plan(&metas, platforms)?.len())
}
