//! The pending triggers of every session under a sessions directory, read strictly. A trigger file that cannot be read
//! or decoded fails the whole read, so a caller that keeps paths because a trigger names them never works from a
//! partial list.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_store::is_staging_name;
use charliebot_store::layout;
use charliebot_store::pending_trigger_sessions;
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};

#[cfg(test)]
thread_local! {
  /// The session directory a test removes after the sessions are listed and before its trigger directory is read.
  static VANISH_BEFORE_READ: std::cell::RefCell<Option<PathBuf>> =
    const { std::cell::RefCell::new(None) };
}

/// Removes the session directory at `session_dir` when a test armed it, and disarms it with the removal.
#[cfg(test)]
fn vanish_if_armed(session_dir: &Path) {
  VANISH_BEFORE_READ.with(|armed| {
    let armed_here = armed.borrow().as_deref() == Some(session_dir);
    if armed_here {
      armed.borrow_mut().take();
      fs::remove_dir_all(session_dir).expect("removing the armed session directory");
    }
  });
}

/// The pending triggers of every session under `sessions_root`, for a reader that runs often. The first call walks
/// every session ([`pending_in_sessions`]). A later call opens only the sessions that walk or a later trigger write
/// named ([`pending_trigger_sessions`]).
pub fn pending_in_listed_sessions(sessions_root: &Path) -> Result<Vec<PendingTrigger>> {
  let Some(session_dirs) = pending_trigger_sessions::sessions(sessions_root) else {
    let found = pending_in_sessions(sessions_root)?;
    // A trigger file is `<session directory>/<trigger directory>/<name>`.
    let dirs = found.iter().filter_map(|(path, _)| path.parent()?.parent().map(Path::to_path_buf));
    pending_trigger_sessions::add_walk(sessions_root, dirs);
    return Ok(found.into_iter().map(|(_, trigger)| trigger).collect());
  };
  let mut pending = Vec::new();
  for session_dir in session_dirs {
    let triggers = trigger_files::read_top_trigger_files(layout::triggers_dir(&session_dir))?;
    pending.extend(triggers.into_iter().filter(|trigger| trigger.status == TriggerStatus::Pending));
  }
  Ok(pending)
}

/// Every pending trigger under `sessions_root` with the path of its file, one session directory at a time in name order.
/// A session without a trigger directory has none. A sessions directory that cannot be listed, a session that vanishes
/// after the listing, or a trigger file that does not read as a trigger record, is an error. Each listed directory
/// whose name `is_staging_name` accepts is skipped: a create's staging directory holds no trigger, and the rename that
/// publishes the session can land between the listing and the read. This scan reads each listed file directly: the
/// shared trigger-directory memo skips a file that vanishes between listing and stat, but a guard must fail on that
/// partial read.
pub fn pending_in_sessions(sessions_root: &Path) -> Result<Vec<(PathBuf, PendingTrigger)>> {
  let listing = || format!("reading sessions directory {}", sessions_root.display());
  let mut session_dirs = Vec::new();
  for entry in fs::read_dir(sessions_root).with_context(listing)? {
    let entry = entry.with_context(listing)?;
    let file_type = entry.file_type().with_context(listing)?;
    if file_type.is_dir() {
      session_dirs.push(entry.path());
    }
  }
  session_dirs.sort();
  let mut pending = Vec::new();
  for session_dir in session_dirs {
    let dir = layout::triggers_dir(&session_dir);
    #[cfg(test)]
    vanish_if_armed(&session_dir);
    if session_dir.file_name().is_some_and(|name| is_staging_name(&name.to_string_lossy())) {
      continue;
    }
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        require_listed_session(&session_dir)?;
        continue;
      }
      Err(error) => {
        return Err(error).with_context(|| format!("reading trigger directory {}", dir.display()));
      }
    };
    let mut paths = Vec::new();
    for entry in entries {
      let entry = entry.with_context(|| format!("reading trigger directory {}", dir.display()))?;
      if entry.file_name().to_string_lossy().ends_with(".json") {
        paths.push(entry.path());
      }
    }
    paths.sort();
    for path in paths {
      let trigger = trigger_files::read_trigger(&path)?;
      if trigger.status == TriggerStatus::Pending {
        pending.push((path, trigger));
      }
    }
  }
  Ok(pending)
}

/// Fails the read when `session_dir`, a session the listing named, is gone now. A session without a trigger directory
/// has no triggers. One that vanished under the read may have had triggers that name paths, so it fails the read.
fn require_listed_session(session_dir: &Path) -> Result<()> {
  match fs::metadata(session_dir) {
    Ok(_) => Ok(()),
    Err(error) if error.kind() == ErrorKind::NotFound => {
      bail!("session directory {} vanished after the listing of sessions", session_dir.display())
    }
    Err(error) => Err(error).with_context(|| format!("inspecting {}", session_dir.display())),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::UtcDateTime;
  use charliebot_store::staging_dir_name;

  use super::*;

  fn pending_trigger(session_id: &str) -> PendingTrigger {
    PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: "synthetic-trigger".to_string(),
      session_id: session_id.to_string(),
      fire_at: UtcDateTime::now(),
      message: "synthetic wake".to_string(),
      created_at: UtcDateTime::now(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    }
  }

  #[test]
  fn test_a_session_that_vanishes_after_the_listing_fails_the_read() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session-a");
    fs::create_dir_all(layout::triggers_dir(&session)).unwrap();
    VANISH_BEFORE_READ.with(|armed| *armed.borrow_mut() = Some(session.clone()));
    let error = pending_in_sessions(root.path()).unwrap_err();
    assert!(format!("{error:#}").contains("vanished after the listing"), "{error:#}");
    assert!(!session.exists(), "the hook did not reach the session");
  }

  #[test]
  fn test_the_listed_read_finds_triggers_written_before_and_after_the_first_walk() {
    let root = tempfile::tempdir().unwrap();
    let write = |session: &str, status| {
      let mut trigger = pending_trigger(session);
      trigger.status = status;
      trigger_files::write_trigger(&root.path().join(session), &trigger).unwrap();
    };
    let listed = || {
      let pending = pending_in_listed_sessions(root.path()).unwrap();
      let mut ids = pending.into_iter().map(|trigger| trigger.session_id).collect::<Vec<_>>();
      ids.sort();
      ids
    };
    write("session-a", TriggerStatus::Pending);
    assert_eq!(listed(), ["session-a"]);
    write("session-b", TriggerStatus::Pending);
    assert_eq!(listed(), ["session-a", "session-b"]);
    write("session-a", TriggerStatus::Fired);
    assert_eq!(listed(), ["session-b"]);
  }

  #[test]
  fn test_a_session_without_a_trigger_directory_has_no_pending_triggers() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("session-a")).unwrap();
    assert!(pending_in_sessions(root.path()).unwrap().is_empty());
  }

  #[test]
  fn test_a_staging_directory_that_vanishes_after_the_listing_is_skipped() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join(staging_dir_name("synthetic"));
    fs::create_dir_all(layout::triggers_dir(&staging)).unwrap();
    let session = root.path().join("session-a");
    let trigger = pending_trigger("session-a");
    trigger_files::write_trigger(&session, &trigger).unwrap();
    VANISH_BEFORE_READ.with(|armed| *armed.borrow_mut() = Some(staging.clone()));
    let pending = pending_in_sessions(root.path()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, trigger_files::trigger_path(&session, &trigger.id));
    assert!(!staging.exists(), "the hook did not reach the staging directory");
  }

  #[test]
  fn test_a_staging_directory_gives_no_trigger_and_no_error() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join(staging_dir_name("synthetic"));
    let trigger = pending_trigger("session-a");
    trigger_files::write_trigger(&staging, &trigger).unwrap();
    assert!(pending_in_sessions(root.path()).unwrap().is_empty());
  }
}
