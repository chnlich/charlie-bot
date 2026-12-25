//! The startup walk over each session's trigger files, which collects the pending triggers and logs slow reads.

use std::fs::DirEntry;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_core::parallel_walk;
use charliebot_services::StartupStop;
use charliebot_store::layout;
use charliebot_store::trigger_files::{self, TriggerStatus};

use super::model::{SLOW_TRIGGER_RECOVERY_MS, SessionTriggers, TriggerWalk};
use crate::trigger_index::{TriggerFileIdentity, TriggerIndex, TriggerIndexRow};

/// The log line of one session's trigger read that took [`SLOW_TRIGGER_RECOVERY_MS`] or more, or none for a fast one.
/// One line per slow session: the time covers the session's trigger-file stat walk and trigger loads, the work a slow
/// boot's trigger phase waits in.
pub(super) fn log_slow_trigger_recovery(session_dir: &Path, recovered: u64, read_time: Duration) {
  let elapsed_ms = read_time.as_millis() as u64;
  if elapsed_ms < SLOW_TRIGGER_RECOVERY_MS {
    return;
  }
  let session = session_dir.file_name().and_then(|name| name.to_str()).unwrap_or("");
  tracing::info!(target: TRIGGERS_LOG_TARGET, session, triggers = recovered, elapsed_ms, "trigger_recovery_session_slow");
}

/// The trigger walk over every session's trigger files under `sessions_dir`: they are read in directory order, until a
/// stop request or an error. The sessions are read in parallel, and the walk keeps those before the first error in
/// directory order.
pub(super) fn read_session_triggers(
  sessions_dir: &Path,
  stop: &StartupStop,
  index: &TriggerIndex,
  store: &charliebot_store::Store,
) -> TriggerWalk {
  let none_read = |end| TriggerWalk { sessions: Vec::new(), index_rows: Vec::new(), end };
  let entries = match std::fs::read_dir(sessions_dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return none_read(Ok(())),
    Err(error) => {
      let end = Err(error).with_context(|| format!("read {}", sessions_dir.display()));
      return none_read(end);
    }
  };
  // The listing ends at its first error, and the sessions listed before it are read.
  let mut listed = Vec::new();
  let mut end = Ok(());
  for entry in entries {
    match entry {
      Ok(entry) => listed.push(entry),
      Err(error) => {
        end = Err(error.into());
        break;
      }
    }
  }
  let read_one = |entry: &DirEntry| read_one_session_triggers(entry, index, store);
  let Some(reads) = parallel_walk::map_until(&listed, &|| stop.is_cancelled(), read_one) else {
    return none_read(Ok(()));
  };
  let mut sessions: Vec<SessionTriggers> = Vec::new();
  let mut index_rows = Vec::new();
  for read in reads {
    match read {
      Ok(Some(mut session)) => {
        if let Some(error) = session.withheld.take() {
          end = Err(error);
        }
        index_rows.extend(session.index_rows.iter().cloned());
        sessions.push(session);
      }
      Ok(None) => {}
      // One session's unreadable file fails the walk without withholding the other sessions' triggers.
      Err(error) => end = Err(error),
    }
  }
  TriggerWalk { sessions, index_rows, end }
}

/// One session directory's trigger files, each with its load result. `None` names an entry that is not a directory
/// or holds no triggers directory.
pub(super) fn read_one_session_triggers(
  entry: &DirEntry,
  index: &TriggerIndex,
  store: &charliebot_store::Store,
) -> anyhow::Result<Option<SessionTriggers>> {
  if !entry.file_type()?.is_dir() {
    return Ok(None);
  }
  let started = Instant::now();
  let session_id = entry.file_name().to_string_lossy().into_owned();
  let directory = layout::triggers_dir(&entry.path());
  let mut files = match trigger_files::iter_trigger_file_stats(&directory) {
    Ok(files) => files,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("scan {}", directory.display())),
  };
  let idle = directory.join(trigger_files::IDLE_CHECK_FILE);
  match idle.metadata() {
    Ok(stat) => files.push((idle, stat)),
    Err(error) if error.kind() == ErrorKind::NotFound => {}
    Err(error) => return Err(error).with_context(|| format!("stat {}", idle.display())),
  }
  let mut triggers = Vec::with_capacity(files.len());
  let mut index_rows = Vec::new();
  for (path, stat) in files {
    let file_name =
      path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let identity = TriggerFileIdentity::of(&stat);
    // A row the file still matches proves it not pending: the status can change only by replacing the file.
    if index.serves(&session_id, &file_name, identity) {
      index_rows.push(TriggerIndexRow { session_id: session_id.clone(), file_name, identity });
      continue;
    }
    let loaded = trigger_files::read_trigger(&path);
    if let Ok(trigger) = &loaded
      && trigger.status != TriggerStatus::Pending
    {
      index_rows.push(TriggerIndexRow { session_id: session_id.clone(), file_name, identity });
    }
    triggers.push((path, loaded));
  }
  let has_pending = triggers.iter().any(|(_, loaded)| {
    loaded.as_ref().is_ok_and(|trigger| trigger.status == TriggerStatus::Pending)
  });
  let mut withheld = None;
  if has_pending || triggers.iter().any(|(_, loaded)| loaded.is_err()) {
    let held = store
      .list_run_records_sync(&session_id)
      .and_then(|runs| store.hold_foreign_session(&session_id, &runs));
    match held {
      Ok(true) => triggers.clear(),
      Ok(false) => {}
      // Whether the session is a copy is unknown, so no trigger starts. An unreadable file is still reported.
      Err(error) => {
        triggers.retain(|(_, loaded)| loaded.is_err());
        withheld = has_pending.then(|| error.into());
      }
    }
  }
  Ok(Some(SessionTriggers {
    dir: entry.path(),
    triggers,
    index_rows,
    read_time: started.elapsed(),
    withheld,
  }))
}
