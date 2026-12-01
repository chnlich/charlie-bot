//! The boot pass's lifecycle verdicts, carried across boots in the startup-only boot proof.
//!
//! A node's lifecycle verdict is the newest lifecycle fact of its history, and a walk for it reads the history back to
//! that fact: the live log from its end, then every archive. A node with no lifecycle fact is open, and its walk reads
//! the whole history. A boot pass serves such a verdict from its proof row while the history keeps the fingerprint the
//! row recorded: the live log's size and mtime and, for each archive, its name, size and mtime. An append, a rewrite, a
//! truncation or a replacement that changes any of these moves the fingerprint, and that node walks in full again. The
//! identity is the size and mtime that the skip proof keys on too, so a copy of a home keeps its verdicts.
//!
//! A walk's verdict is recorded only when every file in its fingerprint was last modified at least
//! [`RACY_MTIME_SLACK_NS`] before the walk. A change in the same coarse clock tick as the recorded mtime would otherwise
//! keep the recorded size and mtime, so such a history walks again until its files settle.
//!
//! The verdicts apply only inside a pass, between [`Store::begin_boot_lifecycle_pass`] and
//! [`Store::end_boot_lifecycle_pass`]. Outside a pass a lookup walks the history as it always has and records nothing.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_core::text_repr::sha256_hex;
use charliebot_core::timefmt;

use crate::boot_proof::{BootLifecyclePass, LifecycleProofRow};
use crate::event_types::FileIdentity;
use crate::lock::lock;
use crate::task_tree_state::TaskState;
use crate::{Store, StoreResult};

/// A history file modified this recently before a walk is not recorded (2 s, past the coarse clock's tick).
const RACY_MTIME_SLACK_NS: i128 = 2_000_000_000;

/// A history's fingerprint, and whether each of its files is settled enough to record.
struct LifecycleKey {
  fingerprint: String,
  settled: bool,
}

impl Store {
  /// Open a boot pass seeded with the proof's lifecycle rows.
  pub fn begin_boot_lifecycle_pass(&self, seeded: &[LifecycleProofRow]) {
    let seeded = seeded.iter().map(|row| (row.session_id.clone(), row.clone())).collect();
    *lock(&self.boot_lifecycle, "boot lifecycle pass mutex") =
      Some(BootLifecyclePass { seeded, carried: BTreeMap::new() });
  }

  /// Close the boot pass and return the rows it carries: one per node it served or walked with settled files.
  pub fn end_boot_lifecycle_pass(&self) -> Vec<LifecycleProofRow> {
    let pass = lock(&self.boot_lifecycle, "boot lifecycle pass mutex").take();
    let pass = pass.expect("a boot lifecycle pass is begun before it ends");
    pass.carried.into_values().collect()
  }

  /// The lifecycle state of the history at `identity`: the pass's row when its fingerprint still matches, else a walk.
  /// Outside a pass this is the walk.
  pub(crate) fn lifecycle_state_for_boot(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> StoreResult<TaskState> {
    if lock(&self.boot_lifecycle, "boot lifecycle pass mutex").is_none() {
      return self.lifecycle_state_at(session_id, identity);
    }
    let key = self.lifecycle_key(session_id, identity)?;
    let seeded = lock(&self.boot_lifecycle, "boot lifecycle pass mutex")
      .as_ref()
      .and_then(|pass| pass.seeded.get(session_id))
      .cloned();
    let reason = match &seeded {
      Some(row) if row.fingerprint == key.fingerprint => {
        self.carry_boot_lifecycle(row.clone());
        return Ok(row.state.clone());
      }
      _ if !key.settled => "racy",
      Some(_) => "changed",
      None => "missing",
    };
    tracing::info!(target: "charliebot_store", session_id, reason, "boot_lifecycle_walk");
    let state = self.lifecycle_state_at(session_id, identity)?;
    // A state with a separator cannot be a proof row, so such a verdict walks again at each boot.
    if key.settled && !state.contains(['\t', '\n']) {
      self.carry_boot_lifecycle(LifecycleProofRow {
        session_id: session_id.to_string(),
        fingerprint: key.fingerprint,
        state: state.clone(),
      });
    }
    Ok(state)
  }

  /// Keep a verdict for the pass's end. A pass that ended meanwhile keeps nothing, as no boot will read it.
  fn carry_boot_lifecycle(&self, row: LifecycleProofRow) {
    if let Some(pass) = lock(&self.boot_lifecycle, "boot lifecycle pass mutex").as_mut() {
      pass.carried.insert(row.session_id.clone(), row);
    }
  }

  /// The fingerprint of a history: the live log's identity, then each archive's name and identity in archive order.
  fn lifecycle_key(&self, session_id: &str, identity: Option<FileIdentity>) -> StoreResult<LifecycleKey> {
    let mut text = match identity {
      Some(live) => format!("live {} {}\n", live.size, live.mtime_ns),
      None => "live absent\n".to_string(),
    };
    let mut newest = identity.map(|live| live.mtime_ns);
    for archive in self.archive_paths(session_id)?.iter() {
      // An archive that vanished since the listing holds no fact the walk can read.
      let Some(file) = FileIdentity::read(archive)? else { continue };
      let name = archive.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
      text.push_str(&format!("archive {name} {} {}\n", file.size, file.mtime_ns));
      newest = newest.max(Some(file.mtime_ns));
    }
    let settled = newest.is_none_or(|mtime| mtime < now_ns() - RACY_MTIME_SLACK_NS);
    Ok(LifecycleKey { fingerprint: sha256_hex(&text), settled })
  }
}

/// The current time in the file-time nanoseconds that the identities carry.
fn now_ns() -> i128 {
  let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).expect("the system clock is after the Unix epoch");
  timefmt::file_time_ns(since_epoch.as_secs() as i64, i64::from(since_epoch.subsec_nanos()))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::Write;
  use std::path::Path;
  use std::time::Duration;

  use charliebot_core::home::boot_skip_proof_path;

  use super::*;
  use crate::boot_proof;
  use crate::layout;
  use crate::task_tree::tests::make_store;

  const OPEN_TASK: &str = "{\"id\": \"e1\", \"type\": \"task_created\"}\n";
  const CLOSE_FACT: &str = "{\"id\": \"e2\", \"type\": \"task_closed\", \"outcome\": \"completed\"}\n";
  const ABANDON_FACT: &str = "{\"id\": \"e2\", \"type\": \"task_closed\", \"outcome\": \"abandoned\"}\n";

  /// Set a file's mtime to `seconds_ago` before now, so a later boot sees it settled and of its own identity.
  fn settle(path: &Path, seconds_ago: u64) {
    let when = SystemTime::now() - Duration::from_secs(seconds_ago);
    fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(when).unwrap();
  }

  /// Write one session's live history, with an hour-old mtime so its verdict is recorded.
  fn write_history(home: &Path, session_id: &str, lines: &str) -> std::path::PathBuf {
    let events = make_store(home).chat_events_path(session_id);
    fs::create_dir_all(events.parent().unwrap()).unwrap();
    fs::write(&events, lines).unwrap();
    settle(&events, 3600);
    events
  }

  /// One boot over the home: the store begins a pass seeded by the proof file, reads the node's verdict, and writes the
  /// proof the pass carries. Returns the verdict and the number of history walks the read made.
  fn boot_read(home: &Path, session_id: &str) -> (TaskState, u64) {
    let store = make_store(home);
    let proof = boot_proof::BootProof::read(home);
    store.begin_boot_lifecycle_pass(proof.lifecycle_rows());
    let walks_before = store.history_fact_walk_count();
    let state = store.task_state_fast(session_id).unwrap();
    let walks = store.history_fact_walk_count() - walks_before;
    boot_proof::BootProof::write(home, &[], &store.end_boot_lifecycle_pass()).unwrap();
    (state, walks)
  }

  fn append(path: &Path, line: &str) {
    fs::OpenOptions::new().append(true).open(path).unwrap().write_all(line.as_bytes()).unwrap();
  }

  #[test]
  fn an_unchanged_history_is_served_from_the_proof_without_a_walk() {
    let home = tempfile::tempdir().unwrap();
    write_history(home.path(), "closed", &format!("{OPEN_TASK}{CLOSE_FACT}"));

    assert_eq!(boot_read(home.path(), "closed"), ("completed".to_string(), 1), "the first boot walks the history");
    assert_eq!(boot_read(home.path(), "closed"), ("completed".to_string(), 0), "the next boot reads no history");
    assert_eq!(boot_read(home.path(), "closed"), ("completed".to_string(), 0), "a served verdict carries forward");
  }

  #[test]
  fn an_appended_history_is_walked_again_and_gives_the_full_read_verdict() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "grown", OPEN_TASK);
    assert_eq!(boot_read(home.path(), "grown"), ("open".to_string(), 1));

    append(&events, CLOSE_FACT);
    settle(&events, 1800);
    let (state, walks) = boot_read(home.path(), "grown");

    assert_eq!(walks, 1, "an appended history is read again");
    assert_eq!(state, "completed");
    assert_eq!(
      state,
      make_store(home.path()).task_state_fast("grown").unwrap(),
      "the full read gives the same verdict"
    );
  }

  #[test]
  fn a_rewritten_history_is_walked_again_and_gives_the_new_verdict() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "rewritten", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "rewritten"), ("completed".to_string(), 1));

    // Same length as the recorded fact, published by a rename as the store publishes a rewrite.
    let staged = events.with_extension("staged");
    fs::write(&staged, format!("{OPEN_TASK}{ABANDON_FACT}")).unwrap();
    settle(&staged, 7200);
    fs::rename(&staged, &events).unwrap();

    assert_eq!(boot_read(home.path(), "rewritten"), ("abandoned".to_string(), 1), "a rewrite is detected");
  }

  #[test]
  fn a_truncated_history_is_walked_again_and_gives_the_new_verdict() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "truncated", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "truncated"), ("completed".to_string(), 1));

    fs::write(&events, OPEN_TASK).unwrap();
    settle(&events, 7200);

    assert_eq!(boot_read(home.path(), "truncated"), ("open".to_string(), 1), "a truncation is detected");
  }

  #[test]
  fn an_archive_change_is_walked_again_while_the_live_log_keeps_its_identity() {
    let home = tempfile::tempdir().unwrap();
    write_history(home.path(), "archived", OPEN_TASK);
    let archive_dir = layout::archives_dir(&make_store(home.path()).session_dir("archived"));
    fs::create_dir_all(&archive_dir).unwrap();
    let archive = archive_dir.join("chat_events.2026-W48.jsonl");
    fs::write(&archive, OPEN_TASK).unwrap();
    settle(&archive, 3600);
    assert_eq!(boot_read(home.path(), "archived"), ("open".to_string(), 1));

    // The live log keeps its size and mtime: the walk of the archive is the only thing that changed.
    append(&archive, CLOSE_FACT);
    settle(&archive, 1800);

    assert_eq!(boot_read(home.path(), "archived"), ("completed".to_string(), 1), "an archive append is detected");
  }

  #[test]
  fn a_history_changed_within_the_racy_slack_is_walked_at_each_boot() {
    let home = tempfile::tempdir().unwrap();
    let events = make_store(home.path()).chat_events_path("fresh");
    fs::create_dir_all(events.parent().unwrap()).unwrap();
    fs::write(&events, format!("{OPEN_TASK}{CLOSE_FACT}")).unwrap();

    assert_eq!(boot_read(home.path(), "fresh"), ("completed".to_string(), 1));
    assert_eq!(boot_read(home.path(), "fresh"), ("completed".to_string(), 1), "an unsettled verdict is not carried");
  }

  #[test]
  fn a_corrupt_proof_falls_back_to_the_full_read() {
    let home = tempfile::tempdir().unwrap();
    write_history(home.path(), "corrupt", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "corrupt"), ("completed".to_string(), 1));

    fs::write(boot_skip_proof_path(home.path()), b"not a proof header\ncorrupt\tfp\tcompleted\n").unwrap();

    assert_eq!(boot_read(home.path(), "corrupt"), ("completed".to_string(), 1), "a corrupt proof serves nothing");
  }
}
